use super::*;

#[test]
fn ctrl_c_closes_from_any_pane() {
    let ctrl = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(Key::from_key_event(ctrl), Key::Close);
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    for focus in Focus::ALL {
        panel.focus = focus;
        assert!(
            matches!(press(Key::Close, &mut panel, &mut hooks), Outcome::Close),
            "Ctrl+C must close from {focus:?}"
        );
    }
}

#[test]
fn tab_cycles_the_three_panes_and_shift_tab_reverses() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    assert_eq!(panel.focus, Focus::Input);
    for expected in [Focus::Chat, Focus::Side, Focus::Input] {
        press(Key::Next, &mut panel, &mut hooks);
        assert_eq!(panel.focus, expected);
    }
    for expected in [Focus::Side, Focus::Chat, Focus::Input] {
        press(Key::Previous, &mut panel, &mut hooks);
        assert_eq!(panel.focus, expected);
    }
}

#[test]
fn the_shift_tab_event_is_the_previous_key() {
    let back = KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT);
    assert_eq!(Key::from_key_event(back), Key::Previous);
    let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE);
    assert_eq!(Key::from_key_event(back_tab), Key::Previous);
}

#[test]
fn esc_returns_to_input_from_every_pane() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    for focus in [Focus::Chat, Focus::Side] {
        panel.focus = focus;
        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Input);
    }
}

#[test]
fn typing_in_input_edits_the_draft() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    type_str("héllo", &mut panel, &mut hooks);
    assert_eq!(panel.draft, "héllo");
    assert_eq!(panel.cursor, 5);
    press(Key::Left, &mut panel, &mut hooks);
    press(Key::Backspace, &mut panel, &mut hooks);
    assert_eq!(panel.draft, "hélo");
}

#[test]
fn the_first_message_starts_a_task_and_the_next_one_talks() {
    let mut hooks = FakeHooks::default();
    let mut panel = start(&mut hooks);
    type_str("write the docs", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(hooks.new_tasks, vec!["write the docs".to_string()]);
    assert!(hooks.submitted.is_empty(), "a cold timeline starts work");

    // The shell records the person's line in the dialogue the planner
    // reads, so the panel re-reads the snapshot instead of echoing it. A
    // fake shell that does not post it therefore leaves the timeline cold,
    // and the next draft is still a task — which is the honest behaviour:
    // the panel must not invent a conversation the shell does not have.
    type_str("and the README", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        hooks.new_tasks,
        vec!["write the docs".to_string(), "and the README".to_string()]
    );
    assert!(hooks.submitted.is_empty());
}

/// Once the shell has posted a line, the next draft is a reply rather than
/// a new task.
#[test]
fn a_warm_timeline_makes_the_next_draft_a_reply() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    type_str("and the README", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(hooks.submitted, vec!["and the README".to_string()]);
    assert!(hooks.new_tasks.is_empty(), "the board already has a task");
}

#[test]
fn an_empty_draft_does_not_reach_the_supervisor() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.submitted.is_empty());
    assert!(panel.draft.is_empty(), "the composer stays ready");

    type_str("  ", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.submitted.is_empty(), "whitespace is not a message");
}

#[test]
fn a_submitted_draft_consumes_the_composer_and_shows_the_reply() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    let before = panel.snapshot.timeline.len();
    type_str("rotate", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(hooks.submitted, vec!["rotate".to_string()]);
    assert!(panel.draft.is_empty());
    // The person's line belongs to the shell's dialogue, so the panel does
    // not add it: the fake shell posts nothing, and the timeline is
    // unchanged. The reply is the panel's own, so it is the hint.
    assert_eq!(panel.snapshot.timeline.len(), before);
    assert_eq!(panel.hint.as_deref(), Some("✓ 收到 rotate"));
}

/// A refused line is not sent, so the composer keeps it: the person can
/// press Enter again once the planner round ends instead of retyping the
/// message from memory.
#[test]
fn a_refused_draft_stays_in_the_composer() {
    let mut hooks = busy();
    hooks.refuse = Some("请等待当前回合完成");
    let mut panel = start(&mut hooks);
    type_str("rotate", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.submitted.is_empty(), "a refusal is not a send");
    assert_eq!(panel.draft, "rotate", "the draft survives the refusal");
    assert_eq!(panel.cursor, 6, "the cursor survives with it");
    // The refusal is the explanation, not a success line.
    assert_eq!(panel.hint.as_deref(), Some("请等待当前回合完成"));
}

/// A refused first message is still a task, not a reply: the cold timeline
/// must not be warmed by a line that never reached the supervisor.
#[test]
fn a_refused_first_message_stays_a_task() {
    let mut hooks = FakeHooks {
        refuse: Some("请等待当前回合完成"),
        ..FakeHooks::default()
    };
    let mut panel = start(&mut hooks);
    type_str("write the docs", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.new_tasks.is_empty());
    assert_eq!(panel.draft, "write the docs");
}

/// A refusal with no explanation of its own (the shell already said it in
/// CHAT) leaves the hint alone instead of painting an empty success line.
#[test]
fn a_silent_refusal_shows_no_hint() {
    let mut hooks = busy();
    hooks.refuse = Some("");
    let mut panel = start(&mut hooks);
    type_str("rotate", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(panel.draft, "rotate");
    assert!(panel.hint.is_none(), "no line was added: {:?}", panel.hint);
}

#[test]
fn entering_chat_selects_the_oldest_pending_card() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d1"));
    panel.card_sel = None;
    press(Key::Next, &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Chat);
    assert_eq!(panel.card_sel.as_deref(), Some("d1"));
    assert!(!panel.free_scroll);
}

#[test]
fn brackets_cycle_the_pending_cards() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d1"));
    press(Key::NextCard, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d2"));
    press(Key::NextCard, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d1"), "wraps");
    press(Key::PrevCard, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d2"), "wraps backwards");
}

#[test]
fn y_and_n_answer_the_selected_card() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    assert_eq!(hooks.decided, vec![("d1".to_string(), true)]);
    // The decision is adopted locally, so the card leaves the pending set
    // and the selection moves to the next card that still needs an answer.
    assert_eq!(panel.card_sel.as_deref(), Some("d2"));
    press(Key::Deny, &mut panel, &mut hooks);
    assert_eq!(
        hooks.decided,
        vec![("d1".to_string(), true), ("d2".to_string(), false)],
        "the second press must answer the next card, not d1 again"
    );
}

/// A second `y`/`n` on the same card inside the slow tick must not reach
/// the shell twice.
///
/// The card stays pending in `snapshot` until the next slow tick, so before
/// the local adoption `reanchor_cards` found it still pending, kept the
/// selection on it, and the second press decided the same card again — the
/// later answer silently overriding the earlier one.
#[test]
fn a_card_cannot_be_decided_twice_before_the_snapshot_arrives() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    press(Key::Deny, &mut panel, &mut hooks);
    assert_eq!(
        hooks.decided.iter().filter(|(id, _)| id == "d1").count(),
        1,
        "d1 was decided once: {:?}",
        hooks.decided
    );
    assert_eq!(
        panel
            .snapshot
            .card("d1")
            .map(|card| card.state)
            .expect("d1 is still on the board"),
        CardState::Submitted,
        "the panel adopts the decision before the shell reports it"
    );
}

#[test]
fn answering_without_a_selected_card_only_explains_itself() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.snapshot.timeline = vec![card("d1", CardState::Approved)];
    panel.reanchor();
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    assert!(hooks.decided.is_empty(), "nothing may be decided blind");
    let hint = panel.hint.as_deref().expect("a hint");
    assert!(hint.contains("没有选中的待审批卡"), "{hint:?}");
}

#[test]
fn action_keys_on_the_wrong_pane_never_become_text() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);

    // CHAT: `x` is SIDE's key, so it must not be typed.
    panel.focus_chat();
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(panel.draft.is_empty(), "CHAT's x is not text");
    assert_eq!(panel.focus, Focus::Chat);
    assert!(hooks.stopped.is_empty());

    // SIDE: `y`, `n` and `[` are CHAT's meanings; `y`/`n` must not be
    // typed and must not decide anything.
    panel.focus = Focus::Side;
    press(Key::Approve, &mut panel, &mut hooks);
    press(Key::Deny, &mut panel, &mut hooks);
    assert!(panel.draft.is_empty(), "SIDE's y/n are not text");
    assert!(hooks.decided.is_empty());

    // `[` in SIDE is text: the keyboard follows it to INPUT.
    press(Key::PrevCard, &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Input);
    assert_eq!(panel.draft, "[");
}

#[test]
fn a_printable_key_in_chat_pulls_the_keyboard_to_input() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Char('a'), &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Input);
    assert_eq!(panel.draft, "a");
}

#[test]
fn stopping_a_session_needs_two_presses() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(hooks.stopped.is_empty(), "the first press only arms");
    assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(hooks.stopped, vec!["s1".to_string()]);
    assert!(panel.confirm_stop.is_none());
}

/// A scheduled task is removed by `x` too, and only after a second press:
/// a timer fires on its own, so an accidental key must not delete one.
#[test]
fn cancelling_a_scheduled_task_needs_two_presses() {
    let mut hooks = busy();
    hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
        id: "tm-1".to_string(),
        task: "check the CI".to_string(),
        kind: ScheduleKind::Goal,
        period: "30m".to_string(),
        due_in: 90,
        session: "s1".to_string(),

        once: false,
    })];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("tm-1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(
        hooks.unscheduled.is_empty(),
        "the first press only arms the confirmation"
    );
    assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(hooks.unscheduled, vec!["tm-1".to_string()]);
    assert!(panel.confirm_unschedule.is_none());
}

/// The two confirmations never cross: arming one never arms the other, so a
/// session stop can never delete a timer and a timer cancel can never stop
/// a session.
#[test]
fn the_two_confirmations_are_separate() {
    let mut hooks = busy();
    hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
        id: "tm-1".to_string(),
        task: "check".to_string(),
        kind: ScheduleKind::Goal,
        period: "1h".to_string(),
        due_in: 10,
        session: "s1".to_string(),

        once: false,
    })];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;

    // A session row arms `confirm_stop` only.
    panel.side_sel = Some("s1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
    assert!(panel.confirm_unschedule.is_none());

    // A schedule row arms `confirm_unschedule` only. The first Esc disarms
    // the session stop without leaving the pane.
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.confirm_stop.is_none());
    panel.side_sel = Some("tm-1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
    assert!(panel.confirm_stop.is_none());
    assert!(hooks.stopped.is_empty(), "no session was stopped");
}

/// Enter on a scheduled task opens its detail: the row is one truncated
/// line, so the overlay is the only place its full text is readable.
#[test]
fn enter_opens_a_scheduled_task_detail() {
    let mut hooks = busy();
    hooks.snapshot.auto = vec![
        AutoRow::Heading(AutoHeading::Schedule),
        AutoRow::Schedule(ScheduleRow {
            id: "tm-1".to_string(),
            task: "check the CI on every push".to_string(),
            kind: ScheduleKind::Goal,
            period: "30m".to_string(),
            due_in: 90,
            session: "s1".to_string(),

            once: false,
        }),
    ];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("tm-1".to_string());
    press(Key::Submit, &mut panel, &mut hooks);
    let detail = panel.detail.as_ref().expect("a detail block");
    assert_eq!(detail.title, "定时任务");
    let keys: Vec<&str> = detail.lines.iter().map(|line| line.key.as_str()).collect();
    let join = keys.join(",");
    for field in ["任务", "周期", "下次", "会话"] {
        assert!(join.contains(field), "missing {field}: {join:?}");
    }
    let task = detail
        .lines
        .iter()
        .find(|line| line.key == "任务")
        .expect("the task line");
    assert_eq!(
        task.value, "check the CI on every push",
        "the untruncated task"
    );
    let due = detail
        .lines
        .iter()
        .find(|line| line.key == "下次")
        .expect("the due line");
    assert_eq!(due.value, "1m", "the countdown as the row prints it");
}

#[test]
fn esc_disarms_a_pending_stop_before_leaving_the_pane() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.confirm_stop.is_none());
    assert_eq!(panel.focus, Focus::Side, "the first Esc only disarms");
    press(Key::Cancel, &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Input);
}

#[test]
fn changing_focus_disarms_a_pending_stop() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    assert!(panel.confirm_stop.is_none());
}

#[test]
fn an_idle_session_has_nothing_to_stop() {
    let mut hooks = busy();
    hooks.snapshot.sessions[0].state = SessionState::Idle;
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(panel.confirm_stop.is_none());
    assert!(hooks.stopped.is_empty());
}

/// A hard delete takes two presses and says what it costs. The first press
/// must reach nothing: a mistaken `d` on a session that cannot be resumed
/// is the one key in this panel with no way back.
#[test]
fn deleting_a_session_needs_two_presses_and_says_it_is_permanent() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());

    press(Key::Remove, &mut panel, &mut hooks);
    assert!(hooks.deleted.is_empty(), "the first press only arms");
    assert_eq!(panel.confirm_delete.as_deref(), Some("s1"));
    assert!(panel.confirm_stop.is_none(), "a delete is not a stop");
    // The armed line is the confirmation: it names the key that completes
    // it and that the session will not come back.
    let hint = panel.hint.as_deref().expect("a hint");
    assert!(hint.contains("s1"), "{hint:?}");
    assert!(hint.contains('d'), "{hint:?}");

    press(Key::Remove, &mut panel, &mut hooks);
    assert_eq!(hooks.deleted, vec!["s1".to_string()]);
    assert!(panel.confirm_delete.is_none());
    assert!(hooks.stopped.is_empty(), "no stop was issued");
}

/// A delete can be taken by the wrong key or the wrong row, and each case
/// has to leave nothing armed: `x` must never confirm a `d`.
#[test]
fn a_second_key_disarms_a_pending_delete() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Remove, &mut panel, &mut hooks);
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(panel.confirm_delete.is_none(), "x disarms d");
    assert!(hooks.deleted.is_empty() && hooks.stopped.is_empty());
    // `x` then arms a stop of its own, on the row it is looking at; that is
    // the separate confirmation doing its job, not `d` leaking through.
    assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.confirm_stop.is_none());

    press(Key::Remove, &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.confirm_delete.is_none(), "Esc disarms");
    assert_eq!(panel.focus, Focus::Side, "the first Esc only disarms");
    assert!(hooks.deleted.is_empty());
}

/// `d` is a session command: an AGENDA row names a ticket, a schedule row a
/// timer and a verdict already happened, so none of them may arm a delete.
#[test]
fn d_refuses_rows_that_are_not_sessions() {
    let mut hooks = busy();
    hooks.snapshot.agenda = vec![crate::state::AgendaItem {
        id: "g1".to_string(),
        n: "①".to_string(),
        title: "backup".to_string(),
        session: "s1".to_string(),
        state: crate::state::AgendaState::Run,
        dep: String::new(),
        dep_met: false,
        progress: None,
        priority: 0,
    }];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("g1".to_string());
    press(Key::Remove, &mut panel, &mut hooks);
    assert!(panel.confirm_delete.is_none());
    assert!(hooks.deleted.is_empty());
    let hint = panel.hint.as_deref().expect("a hint");
    assert_eq!(hint, &crate::text::delete_only_sessions());
}

/// Leaving SIDE disarms the delete, exactly like the stop: an armed
/// destructive key must not survive a walk to another pane.
#[test]
fn changing_focus_disarms_a_pending_delete() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s1".to_string());
    press(Key::Remove, &mut panel, &mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    assert!(panel.confirm_delete.is_none());
}

/// Stop and delete share one window: a stray second press minutes later
/// must not confirm a destructive key the person has long forgotten.
#[test]
fn stop_and_delete_expire_on_the_shared_window() {
    let armed = Instant::now();
    for case in 0..2 {
        let mut panel = Panel::default();
        match case {
            0 => panel.confirm_stop = Some("s1".to_string()),
            _ => panel.confirm_delete = Some("s1".to_string()),
        }
        let mut window = ConfirmWindow::default();
        window.observe(&panel, armed);
        // A later key does not buy the confirmation a fresh window.
        window.observe(&panel, armed + CONFIRM_TTL / 2);
        assert!(
            !window.expire(&mut panel, armed + CONFIRM_TTL),
            "case {case} is still inside the window"
        );
        assert!(
            confirm_armed(&panel),
            "case {case} must stay armed inside the window"
        );
        assert!(
            window.expire(&mut panel, armed + CONFIRM_TTL + Duration::from_millis(1)),
            "case {case} must expire past the window"
        );
        assert!(!confirm_armed(&panel), "case {case} left something armed");
    }
}

/// An armed unschedule must expire like the other two, and the hint row
/// must name it while it is armed.
///
/// It used to sit outside the window *and* outside the hint row: nothing on
/// screen said an `x` was armed, so an armed timer was indistinguishable
/// from an unarmed one and a stray `x` minutes later silently cancelled the
/// job. `the_hint_row_names_the_armed_unschedule` covers the hint half.
#[test]
fn a_timer_cancellation_expires_on_the_shared_window() {
    let armed = Instant::now();
    let mut panel = Panel {
        confirm_unschedule: Some("tm-1".to_string()),
        ..Panel::default()
    };
    let mut window = ConfirmWindow::default();
    window.observe(&panel, armed);
    assert!(
        !window.expire(&mut panel, armed + CONFIRM_TTL),
        "the timer confirmation is still inside the window"
    );
    assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
    assert!(
        window.expire(&mut panel, armed + CONFIRM_TTL + Duration::from_millis(1)),
        "the timer confirmation must expire past the window"
    );
    assert_eq!(
        panel.confirm_unschedule, None,
        "a stale arm turns a stray `x` into an unschedule"
    );
    // A session confirmation armed beside it expires on the same clock.
    panel.confirm_stop = Some("s1".to_string());
    window.observe(&panel, armed + Duration::from_millis(1));
    assert!(window.expire(
        &mut panel,
        armed + CONFIRM_TTL * 10 + Duration::from_millis(1)
    ));
    assert!(panel.confirm_stop.is_none(), "the stop expired");
    assert!(
        !confirm_armed(&panel),
        "nothing may stay armed past the window"
    );
}

/// `d` on a scheduled task is not a delete: the row says which key cancels
/// it instead of the generic "sessions only".
#[test]
fn d_on_a_scheduled_task_points_at_x() {
    let mut hooks = busy();
    hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
        id: "tm-1".to_string(),
        task: "check the CI".to_string(),
        kind: ScheduleKind::Goal,
        period: "30m".to_string(),
        due_in: 90,
        session: String::new(),

        once: false,
    })];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("tm-1".to_string());
    press(Key::Remove, &mut panel, &mut hooks);
    assert!(panel.confirm_delete.is_none(), "nothing may be armed");
    let hint = panel.hint.as_deref().expect("a hint");
    assert!(hint.contains('x'), "the hint names the key: {hint:?}");
}

/// The hint row keeps offering `d` only while SIDE holds the keyboard, and
/// the text is the locale's, not a literal.
#[test]
fn the_side_hint_row_names_the_delete_key() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    assert!(
        crate::text::hint(Focus::Side).contains('d'),
        "{}",
        crate::text::hint(Focus::Side)
    );
    assert!(
        !crate::text::hint(Focus::Chat).contains("d d"),
        "{}",
        crate::text::hint(Focus::Chat)
    );
}

#[test]
fn enter_on_chat_opens_the_card_detail() {
    let mut hooks = busy();
    hooks.detail = Some(Detail::row("审批详情", &[("会话", "s2")]));
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(panel.detail.is_some());
    // Any key but the closing ones is swallowed while the overlay is up.
    press(Key::Char('z'), &mut panel, &mut hooks);
    assert_eq!(panel.draft, "", "an overlay swallows text");
    assert!(panel.detail.is_some());
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.detail.is_none());
}

#[test]
fn question_mark_is_help_when_the_draft_is_empty_and_text_when_it_is_not() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Help, &mut panel, &mut hooks);
    assert!(panel.help);
    press(Key::Cancel, &mut panel, &mut hooks);
    type_str("ok", &mut panel, &mut hooks);
    press(Key::Help, &mut panel, &mut hooks);
    assert!(!panel.help, "a draft means a literal question mark");
    assert_eq!(panel.draft, "ok?");
}

#[test]
fn help_opens_and_closes_without_leaking_keys() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Help, &mut panel, &mut hooks);
    assert!(panel.help);
    press(Key::Char('y'), &mut panel, &mut hooks);
    assert!(hooks.decided.is_empty(), "y is swallowed by the overlay");
    press(Key::Help, &mut panel, &mut hooks);
    assert!(!panel.help);
}

#[test]
fn scrolling_chat_enters_free_scroll() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    assert!(!panel.free_scroll);
    press(Key::Up, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 1);
    assert!(panel.free_scroll);
    press(Key::End, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 0);
    assert!(!panel.free_scroll);
}

#[test]
fn an_empty_draft_in_input_scrolls_chat_instead_of_moving_a_cursor() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    press(Key::Up, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 1);
    type_str("x", &mut panel, &mut hooks);
    press(Key::Up, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 1, "a draft keeps the arrows for editing");
}

#[test]
fn pgup_and_pgdn_page_by_ten_rows() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    press(Key::PageUp, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 10);
    press(Key::PageDown, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 0);
    press(Key::PageDown, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 0, "never negative");
}

#[test]
fn side_arrows_and_paging_walk_the_sections() {
    let mut hooks = busy();
    hooks.snapshot.agenda = vec![AgendaItem {
        id: "g1".to_string(),
        n: "①".to_string(),
        title: "backup".to_string(),
        session: "s1".to_string(),
        state: AgendaState::Run,
        dep: String::new(),
        dep_met: false,
        progress: None,
        priority: 0,
    }];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("g1".to_string());
    press(Key::PageDown, &mut panel, &mut hooks);
    assert_eq!(panel.side_sel.as_deref(), Some("s1"), "AGENDA → SESSIONS");
    press(Key::Down, &mut panel, &mut hooks);
    assert_eq!(panel.side_sel.as_deref(), Some("s1"), "only one session");
    press(Key::PageUp, &mut panel, &mut hooks);
    assert_eq!(panel.side_sel.as_deref(), Some("g1"), "SESSIONS → AGENDA");
    // `Home`/`End` are the draft cursor's keys: SIDE has no jump.
    press(Key::Home, &mut panel, &mut hooks);
    assert_eq!(panel.side_sel.as_deref(), Some("g1"));
}

#[test]
fn typing_while_in_side_moves_the_keyboard_to_input() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    press(Key::Char('h'), &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Input);
    assert_eq!(panel.draft, "h");
}

#[test]
fn ctrl_u_and_ctrl_w_kill_the_draft() {
    let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
    let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
    assert_eq!(Key::from_key_event(ctrl_u), Key::KillToStart);
    assert_eq!(Key::from_key_event(ctrl_w), Key::KillWord);
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    type_str("rotate the token", &mut panel, &mut hooks);
    press(Key::KillWord, &mut panel, &mut hooks);
    assert_eq!(panel.draft, "rotate the ");
    press(Key::KillToStart, &mut panel, &mut hooks);
    assert!(panel.draft.is_empty());
}

#[test]
fn a_snapshot_that_drops_the_selected_card_reanchors() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("d1"));

    hooks.snapshot.timeline = vec![
        card("d1", CardState::Approved),
        card("d2", CardState::Pending),
    ];
    panel.apply_snapshot(hooks.snapshot());
    assert_eq!(
        panel.card_sel.as_deref(),
        Some("d2"),
        "a decided card must hand the cursor to the next pending one"
    );
}

#[test]
fn the_question_mark_maps_to_help_not_to_text() {
    let event = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE);
    assert_eq!(Key::from_key_event(event), Key::Help);
}

#[test]
fn j_and_k_type_in_input_but_move_in_the_other_panes() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    type_str("jk", &mut panel, &mut hooks);
    assert_eq!(panel.draft, "jk", "INPUT types j and k");

    panel.snapshot.timeline.push(TimelineItem::Message {
        who: Who::Sup,
        text: "x".repeat(400),
        at: "14:05".to_string(),
    });
    panel.focus_chat();
    panel.draft.clear();
    press(Key::Char('k'), &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 1, "CHAT scrolls on k");
    assert!(panel.draft.is_empty());

    panel.focus = Focus::Side;
    press(Key::Char('j'), &mut panel, &mut hooks);
    assert_eq!(panel.focus, Focus::Side, "SIDE keeps the keyboard on j");
    assert!(panel.draft.is_empty());
}

#[test]
fn typed_char_rejects_modified_keys() {
    let ctrl = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(Key::typed_char(&ctrl), None);
    let plain = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(Key::typed_char(&plain), Some('a'));
}

/// A panel hint is not a timeline entry: the 500 ms refresh replaces the
/// timeline wholesale, so a hint that lived there was re-appended on every
/// frame — an old hint drifted below newer lines, and the same hint could
/// appear twice. It is a single transient row instead.
#[test]
fn a_panel_hint_never_enters_the_timeline() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    say(&mut panel, "✓ 记住我");

    // The shell hands over a snapshot with no knowledge of the panel's hint.
    panel.apply_snapshot(hooks.snapshot());
    let texts: Vec<&str> = panel
        .snapshot
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !texts.contains(&"✓ 记住我"),
        "the hint leaked into the timeline: {texts:?}"
    );
    assert_eq!(panel.hint.as_deref(), Some("✓ 记住我"), "the hint was lost");
}

/// A hint answers one key press, so it expires on its own instead of
/// sitting under the timeline forever.
#[test]
fn a_panel_hint_expires() {
    let mut panel = Panel::default();
    panel.say("已停止 s1");
    assert!(panel.hint.is_some());
    // Nothing has elapsed yet: the hint is still readable.
    assert!(!panel.expire_hint(HINT_TTL));
    assert!(panel.hint.is_some());
    // An empty line clears it at once.
    panel.say("");
    assert!(panel.hint.is_none());
    assert!(panel.hint_at.is_none());
}

/// Submitting re-reads the snapshot instead of echoing the person's line
/// itself: the shell records that line in the dialogue the planner reads, so
/// a second copy in the panel showed the same sentence twice as soon as the
/// next snapshot merged both.
#[test]
fn a_submitted_line_is_not_duplicated() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    type_str("rotate the staging token", &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    let texts: Vec<&str> = panel
        .snapshot
        .timeline
        .iter()
        .filter_map(|item| match item {
            TimelineItem::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts
            .iter()
            .filter(|text| **text == "rotate the staging token")
            .count(),
        0,
        "the panel echoed a line the shell owns: {texts:?}"
    );
    // The reply still lands, as the hint under the timeline.
    assert_eq!(
        panel.hint.as_deref(),
        Some("✓ 收到 rotate the staging token")
    );
}

#[test]
fn chat_scroll_stops_at_the_first_row_and_resumes_following() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    for _ in 0..500 {
        press(Key::Up, &mut panel, &mut hooks);
    }
    assert_eq!(
        panel.chat_scroll, panel.chat_max,
        "holding up must stop at the oldest row, not bank 500"
    );
    // Scrolling back to the newest row resumes following it.
    for _ in 0..500 {
        press(Key::Down, &mut panel, &mut hooks);
    }
    assert_eq!(panel.chat_scroll, 0);
    assert!(
        !panel.free_scroll,
        "back at the bottom follows the live end"
    );
}

#[test]
fn a_detail_overlay_scrolls_with_the_arrows() {
    let mut hooks = busy();
    hooks.detail = Some(Detail::row("审批详情", &[("动作", "x")]));
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(panel.detail.is_some());
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    assert_eq!(
        panel.detail_scroll, 2,
        "the overlay scrolls, it does not close"
    );
    press(Key::PageUp, &mut panel, &mut hooks);
    assert_eq!(panel.detail_scroll, 0);
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.detail.is_none());
    assert_eq!(panel.detail_scroll, 0, "closing resets the scroll");
}

#[test]
fn enter_without_a_detail_says_so_instead_of_doing_nothing() {
    let mut hooks = busy();
    let mut panel = start(&mut hooks);
    press(Key::Next, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(panel.detail.is_none());
    let hint = panel.hint.as_deref().expect("a hint");
    assert!(hint.contains("没有更多详情"), "{hint:?}");
}

/// `y`/`n` must never decide a card the person cannot see. A hand scroll
/// that pushed the selected card off screen leaves the selection pointing at
/// it; answering blind would approve rows that were never read. The first
/// press brings the card back and says so, the second decides.
#[test]
fn y_and_n_refuse_a_card_that_is_off_screen() {
    let mut hooks = long_chat();
    // A pending card at the very top, far above a window following the end.
    hooks
        .snapshot
        .timeline
        .insert(0, card("old", CardState::Pending));
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    // Follow the end, so the card at the top is off screen.
    panel.follow_chat();
    panel.card_sel = Some("old".to_string());
    refresh(&mut panel, W, H);
    assert!(panel.card_hidden, "the fixture must hide the card");

    press(Key::Approve, &mut panel, &mut hooks);
    assert!(
        hooks.decided.is_empty(),
        "an off-screen card must not be approved blind"
    );
    assert_eq!(
        panel.hint.as_deref(),
        Some(crate::text::card_out_of_view().as_str())
    );
    // The press pinned the card, so the next frame brings it into view.
    refresh(&mut panel, W, H);
    assert!(!panel.card_hidden, "the card was scrolled into view");

    press(Key::Approve, &mut panel, &mut hooks);
    assert_eq!(hooks.decided, vec![("old".to_string(), true)]);
}

#[test]
fn deciding_a_card_returns_to_the_newest_chat_row() {
    let mut hooks = long_chat();
    hooks
        .snapshot
        .timeline
        .insert(0, card("old", CardState::Pending));
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    panel.card_sel = Some("old".to_string());
    refresh(&mut panel, W, H);
    assert!(!panel.card_hidden);
    assert!(panel.card_pin);

    press(Key::Approve, &mut panel, &mut hooks);

    assert_eq!(hooks.decided, vec![("old".to_string(), true)]);
    assert!(!panel.card_pin);
    assert_eq!(panel.chat_scroll, 0);
    assert!(!panel.free_scroll);
    let chat = layout(&panel, W, H).chat;
    assert_eq!(chat.scrolled, 0);
    assert!(chat.newest_message.is_some());
}

/// A browsing window must not drift when the timeline appends: the row
/// being read stays at the same screen row. The refresh after an append
/// compensates by the growth.
#[test]
fn an_appended_line_does_not_move_the_row_being_read() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    press(Key::Up, &mut panel, &mut hooks);
    press(Key::Up, &mut panel, &mut hooks);
    press(Key::Up, &mut panel, &mut hooks);
    let top_before = layout(&panel, W, H).chat.start;
    assert!(panel.free_scroll, "the fixture must be browsing");

    // A line arrives and the loop refreshes, exactly as the incremental
    // event path does.
    panel.snapshot.timeline.push(TimelineItem::Message {
        who: Who::Sup,
        text: "appended".to_string(),
        at: "14:06".to_string(),
    });
    refresh(&mut panel, W, H);
    let top_after = layout(&panel, W, H).chat.start;
    assert_eq!(
        top_after, top_before,
        "the row being read must not move when a line is appended"
    );
}

/// Following the end is not browsing: an appended line keeps the window at
/// the newest row rather than banking a scroll that freezes it.
#[test]
fn an_appended_line_keeps_following_the_end() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    assert_eq!(panel.chat_scroll, 0);
    panel.snapshot.timeline.push(TimelineItem::Message {
        who: Who::Sup,
        text: "appended".to_string(),
        at: "14:06".to_string(),
    });
    refresh(&mut panel, W, H);
    assert_eq!(panel.chat_scroll, 0, "the live end stays pinned");
    assert!(!panel.free_scroll);
}

/// A card arriving must not move a browsing window: only `[`/`]` and
/// entering CHAT pin it, and neither happens on an ordinary snapshot.
#[test]
fn a_card_arriving_does_not_move_a_browsing_window() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    press(Key::Up, &mut panel, &mut hooks);
    let top_before = layout(&panel, W, H).chat.start;
    assert!(panel.free_scroll);

    // A new pending card arrives; the snapshot re-anchors the selection
    // onto it, but nothing pins the view.
    panel
        .snapshot
        .timeline
        .push(card("new", CardState::Pending));
    panel.apply_snapshot(panel.snapshot.clone());
    refresh(&mut panel, W, H);
    assert_eq!(panel.card_sel.as_deref(), Some("new"));
    let top_after = layout(&panel, W, H).chat.start;
    assert_eq!(
        top_after, top_before,
        "a card arriving must not move the window the person is reading"
    );
}

/// `[`/`]` ask to see the card, so it is brought into view even when it is
/// above the fold — the one case a selection may move the window.
#[test]
fn stepping_the_card_scrolls_it_into_view() {
    let mut hooks = long_chat();
    hooks
        .snapshot
        .timeline
        .insert(0, card("old", CardState::Pending));
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    panel.follow_chat();
    panel.card_sel = None;
    refresh(&mut panel, W, H);
    assert!(layout(&panel, W, H).chat.card_hidden || panel.card_sel.is_none());

    press(Key::NextCard, &mut panel, &mut hooks);
    assert_eq!(panel.card_sel.as_deref(), Some("old"));
    let geom = layout(&panel, W, H).chat;
    assert!(geom.scrolled > 0, "the card must be scrolled into view");
    assert!(!geom.card_hidden, "and it must be fully on screen");
}

/// `End`/`G` return to the newest row from any scroll, so the live end is
/// always one key away.
#[test]
fn end_returns_to_the_newest_row() {
    let mut hooks = long_chat();
    let mut panel = start(&mut hooks);
    panel.focus_chat();
    press(Key::PageUp, &mut panel, &mut hooks);
    assert!(panel.chat_scroll > 0);
    press(Key::End, &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 0);
    assert!(!panel.free_scroll);
    press(Key::PageUp, &mut panel, &mut hooks);
    press(Key::Char('G'), &mut panel, &mut hooks);
    assert_eq!(panel.chat_scroll, 0, "G is End in CHAT");
}
