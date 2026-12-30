use super::*;

#[test]
fn ctrl_p_opens_the_proactive_panel_and_input_keeps_p_as_text() {
    let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert_eq!(Key::from_key_event(ctrl_p), Key::OpenProactive);

    let mut hooks = proactive_hooks(&["sig-1"]);
    let mut panel = start(&mut hooks);
    type_str("please", &mut panel, &mut hooks);
    assert_eq!(panel.draft, "please");
    assert!(
        panel.proactive_panel.is_none(),
        "typing p in INPUT must not open an overlay"
    );
    press(Key::OpenProactive, &mut panel, &mut hooks);
    assert!(panel.proactive_panel.is_some());
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.proactive_panel.is_none());

    // `p` opens it from SIDE too; the composer keeps its parked draft.
    panel.focus = Focus::Side;
    press(Key::Char('p'), &mut panel, &mut hooks);
    assert!(panel.proactive_panel.is_some());
    assert_eq!(panel.draft, "please");
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(!panel.overlay_open());
}

#[test]
fn proactive_feedback_keys_dispatch_the_selected_decision() {
    let mut hooks = proactive_hooks(&["sig-old", "sig-new"]);
    let mut panel = start(&mut hooks);
    press(Key::OpenProactive, &mut panel, &mut hooks);

    press(Key::Char('u'), &mut panel, &mut hooks);
    assert_eq!(
        hooks.proactive_feedback,
        vec![(
            "sig-new".to_string(),
            crate::state::ProactiveFeedbackKind::Useful
        )]
    );
    assert!(
        panel.hint.as_deref().is_some_and(|hint| hint
            == crate::text::proactive_feedback_ok(crate::state::ProactiveFeedbackKind::Useful)),
        "the confirmation is shown without a raw signal id: {:?}",
        panel.hint
    );

    // Move to the older decision; every action now targets it.
    press(Key::Up, &mut panel, &mut hooks);
    assert_eq!(
        Key::from_key_event(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
        Key::Deny,
        "the real `n` key arrives as Deny"
    );
    for (key, kind) in [
        (Key::Deny, crate::state::ProactiveFeedbackKind::NotUseful),
        (Key::Char('s'), crate::state::ProactiveFeedbackKind::NotNow),
        (
            Key::Char('m'),
            crate::state::ProactiveFeedbackKind::MuteCategory,
        ),
        (
            Key::Char('M'),
            crate::state::ProactiveFeedbackKind::UnmuteCategory,
        ),
    ] {
        press(key, &mut panel, &mut hooks);
        let (signal, got) = hooks.proactive_feedback.last().unwrap();
        assert_eq!(signal, "sig-old");
        assert_eq!(*got, kind);
    }
    assert_eq!(hooks.proactive_feedback.len(), 5);
}

#[test]
fn proactive_feedback_without_a_decision_never_reaches_the_shell() {
    let mut hooks = proactive_hooks(&[]);
    let mut panel = start(&mut hooks);
    press(Key::OpenProactive, &mut panel, &mut hooks);
    for key in [
        Key::Char('u'),
        Key::Deny,
        Key::Char('s'),
        Key::Char('m'),
        Key::Char('M'),
    ] {
        press(key, &mut panel, &mut hooks);
    }
    assert!(
        hooks.proactive_feedback.is_empty(),
        "no decision selected means no feedback call"
    );
    let expected = crate::text::proactive_no_decision_selected();
    assert_eq!(panel.hint.as_deref(), Some(expected.as_str()));
    assert!(
        panel.proactive_panel.is_some(),
        "the panel stays open to say why"
    );
}

/// Feedback keys outside the panel are ordinary keys, not silent actions.
#[test]
fn feedback_keys_do_not_fire_outside_the_proactive_panel() {
    let mut hooks = proactive_hooks(&["sig-1"]);
    let mut panel = start(&mut hooks);
    press(Key::Char('u'), &mut panel, &mut hooks);
    assert!(hooks.proactive_feedback.is_empty());
    assert_eq!(panel.draft, "u");
}

#[test]
fn proactive_card_inline_feedback_dispatches_the_selected_signal() {
    let mut hooks = busy();
    hooks.snapshot.timeline = vec![proactive_card("d-pro", Some("sig-7"))];
    let mut panel = start(&mut hooks);
    panel.focus_chat();

    for (key, kind) in [
        (Key::Char('u'), crate::state::ProactiveFeedbackKind::Useful),
        (
            Key::Char('N'),
            crate::state::ProactiveFeedbackKind::NotUseful,
        ),
        (Key::Char('s'), crate::state::ProactiveFeedbackKind::NotNow),
        (
            Key::Char('m'),
            crate::state::ProactiveFeedbackKind::MuteCategory,
        ),
        (
            Key::Char('M'),
            crate::state::ProactiveFeedbackKind::UnmuteCategory,
        ),
    ] {
        press(key, &mut panel, &mut hooks);
        assert_eq!(
            hooks.proactive_feedback.last(),
            Some(&("sig-7".to_string(), kind))
        );
        assert!(
            panel
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains(&crate::text::proactive_feedback_label(kind))),
            "the confirmation is shown: {:?}",
            panel.hint
        );
        assert!(panel.draft.is_empty(), "feedback keys must not become text");
    }
    assert_eq!(hooks.proactive_feedback.len(), 5);
    assert_eq!(panel.focus, Focus::Chat);
}

#[test]
fn proactive_card_keeps_deny_and_without_a_signal_falls_back_to_typing() {
    let mut hooks = busy();
    hooks.snapshot.timeline = vec![proactive_card("d-pro", None)];
    let mut panel = start(&mut hooks);
    panel.focus_chat();

    for ch in ['u', 'N', 's', 'm', 'M'] {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    assert!(hooks.proactive_feedback.is_empty());
    assert_eq!(panel.draft, "uNsmM");
    assert_eq!(panel.focus, Focus::Input);

    let mut hooks = busy();
    hooks.snapshot.timeline = vec![proactive_card("d-pro", Some("sig-7"))];
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    press(Key::Deny, &mut panel, &mut hooks);
    assert_eq!(hooks.decided, vec![("d-pro".to_string(), false)]);
    assert!(
        hooks.proactive_feedback.is_empty(),
        "`n` stays the card's deny key"
    );
}
