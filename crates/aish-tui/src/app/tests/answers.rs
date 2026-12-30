use super::*;

/// `a` on a `◆ 等回答` row opens the answer composer; what is typed goes
/// to `answer_session` and not to the supervisor conversation.
#[test]
fn a_answers_a_session_waiting_on_a_question() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    assert_eq!(panel.answering.as_deref(), Some("s4"));
    assert!(hooks.answered.is_empty(), "the composer opens first");
    assert_eq!(panel.draft, "", "the answer starts empty");

    type_str("main branch", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        hooks.answered,
        vec![("s4".to_string(), "main branch".to_string())]
    );
    assert!(panel.answering.is_none(), "the composer closes on send");
    assert_eq!(panel.draft, "", "the draft is consumed by the answer");
}

/// Esc closes the answer composer without sending, and the ordinary
/// composer keeps its own draft untouched.
#[test]
fn esc_closes_the_answer_composer_without_sending() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    type_str("wrong window", &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.answering.is_none());
    assert!(hooks.answered.is_empty(), "Esc never sends");
    assert_eq!(panel.draft, "", "the aborted answer is dropped");
}

/// A half-typed conversation line survives a whole answer round trip.
///
/// The composer used to type into `panel.draft` itself, so answering
/// consumed the conversation's words and abandoning an answer lost them.
#[test]
fn the_conversation_draft_survives_an_answer_round_trip() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Input;
    type_str("half a message", &mut panel, &mut hooks);

    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());
    press(Key::Answer, &mut panel, &mut hooks);
    assert_eq!(panel.draft, "", "the answer composer starts empty");
    type_str("main branch", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);

    assert_eq!(
        hooks.answered,
        vec![("s4".to_string(), "main branch".to_string())],
        "only the answer reached the worker"
    );
    assert_eq!(
        panel.draft, "half a message",
        "the conversation draft is still there"
    );
}

/// `Tab` must not walk the focus away from an open answer composer.
///
/// It used to, and the half-typed answer then lived in a buffer the INPUT
/// pane owned: an `Esc` there cleared it, and coming back to SIDE and
/// pressing Enter sent whatever had been typed since as the answer.
#[test]
fn tab_does_not_leave_an_open_answer_composer() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    type_str("main branch", &mut panel, &mut hooks);
    press(Key::Next, &mut panel, &mut hooks);

    assert_eq!(panel.focus, Focus::Side, "the composer keeps the keyboard");
    assert_eq!(panel.answering.as_deref(), Some("s4"));
    assert_eq!(panel.draft, "main branch", "the answer is intact");
    let hint = panel.hint.as_deref().expect("Tab says why");
    assert!(hint.contains("Tab"), "{hint:?}");

    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        hooks.answered,
        vec![("s4".to_string(), "main branch".to_string())]
    );
}

/// Abandoning an answer must not cost a half-typed conversation line.
#[test]
fn abandoning_an_answer_keeps_the_conversation_draft() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Input;
    type_str("half a message", &mut panel, &mut hooks);

    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());
    press(Key::Answer, &mut panel, &mut hooks);
    type_str("wrong window", &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);

    assert!(panel.answering.is_none());
    assert!(hooks.answered.is_empty(), "Esc never sends");
    assert_eq!(
        panel.draft, "half a message",
        "the conversation draft is restored, not cleared"
    );
}

/// Enter on the answer composer with nothing typed says so instead of
/// sending an empty answer.
#[test]
fn an_empty_answer_is_not_sent() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s4".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.answered.is_empty());
    assert!(panel.answering.is_none(), "the composer closes either way");
}

/// `a` on a `◆ 待验收` row accepts the finished work in one press: the
/// review is a decision the person has already read.
#[test]
fn a_accepts_a_session_awaiting_review() {
    let mut hooks = waiters();
    hooks.criteria = Some(3);
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s5".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    assert_eq!(hooks.accepted, vec!["s5".to_string()]);
    assert!(panel.answering.is_none(), "accepting opens no composer");
    // The reply names the work and how many criteria it promised: the
    // ticket row said only `◆ 待验收`, which is what left the person
    // accepting a job they could not name.
    let hint = panel
        .hint
        .as_deref()
        .expect("the acceptance names the work");
    assert!(hint.contains("s5"), "the row id: {hint:?}");
    assert!(hint.contains("deploy"), "the work: {hint:?}");
    assert!(hint.contains('3'), "the criterion count: {hint:?}");
    assert!(hint.contains("验收标准"), "the contract: {hint:?}");
}

/// The count is the ticket's contract; when the host cannot report one the
/// line says so rather than printing a made-up zero.
#[test]
fn a_review_row_without_a_reported_count_says_so() {
    let mut hooks = waiters();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s5".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    assert_eq!(hooks.accepted, vec!["s5".to_string()]);
    let hint = panel.hint.as_deref().expect("a line");
    assert!(hint.contains("s5"), "{hint:?}");
    assert!(hint.contains("未上报"), "no invented count: {hint:?}");
}

/// `a` on a running or idle session has nothing to act on, and says so
/// instead of opening a composer that could only be refused later.
#[test]
fn a_on_a_running_session_says_so() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());

    press(Key::Answer, &mut panel, &mut hooks);
    assert!(hooks.answered.is_empty());
    assert!(hooks.accepted.is_empty());
    assert!(panel.answering.is_none());
    assert!(
        panel.hint.is_some(),
        "the refusal is said: {:?}",
        panel.hint
    );
}
