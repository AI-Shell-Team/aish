use super::*;

#[test]
fn the_hub_opens_on_the_selected_side_row() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    panel.side_sel = Some("s2".to_string());
    press(Key::OpenHub, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the hub is open");
    assert_eq!(hub.selected.as_deref(), Some("s2"));
    assert_eq!(hub.screen, crate::hub::HubScreen::Roster);
}

#[test]
fn the_hub_opens_on_the_first_agent_without_a_side_selection() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().and_then(|hub| hub.selected.clone()),
        Some("s1".to_string())
    );
}

/// A listening worker rides the fast tick, so an omp dialog keeps up.
///
/// An ACP worker is resident between turns: its transcript grows while the
/// person reads it, with no state change to announce the new lines.
#[test]
fn a_listening_session_is_live_for_the_transcript_tick() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("open");
    let id = hub.output_id.clone().expect("a transcript is anchored");
    {
        let hub_mut = panel.hub.as_mut().unwrap();
        hub_mut.selected = Some(id.clone());
    }
    // Force the row to `Listening` and confirm the tick gate admits it.
    for row in &mut panel.snapshot.sessions {
        if row.id == id {
            row.state = SessionState::Listening;
        }
    }
    assert!(
        hub_live(&panel),
        "a listening worker must refresh between snapshots"
    );
    for row in &mut panel.snapshot.sessions {
        if row.id == id {
            row.state = SessionState::Idle;
        }
    }
    assert!(!hub_live(&panel), "an idle session does not");
}

#[test]
fn the_hub_roster_moves_and_clamps() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
    press(Key::Char('j'), &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s3"));
    press(Key::Down, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().selected.as_deref(),
        Some("s3"),
        "the last row is the floor"
    );
    press(Key::Home, &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s1"));
}

#[test]
fn enter_opens_the_detail_and_esc_returns_with_the_selection() {
    let mut hooks = roster();
    hooks.output = vec!["line one".to_string(), "line two".to_string()];
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    {
        let hub = panel.hub.as_ref().expect("still open");
        assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
        assert_eq!(hub.output, vec!["line one", "line two"]);
        assert_eq!(hub.output_id.as_deref(), Some("s2"));
    }
    press(Key::Cancel, &mut panel, &mut hooks);
    {
        let hub = panel.hub.as_ref().expect("back on the roster");
        assert_eq!(hub.screen, crate::hub::HubScreen::Roster);
        assert_eq!(
            hub.selected.as_deref(),
            Some("s2"),
            "Esc keeps the selection"
        );
    }
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.hub.is_none(), "the second Esc closes the hub");
}

#[test]
fn the_hub_swallows_keys_meant_for_the_console() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Approve, &mut panel, &mut hooks);
    press(Key::NextCard, &mut panel, &mut hooks);
    assert!(hooks.decided.is_empty(), "y must not decide a card");
    assert!(panel.draft.is_empty(), "and must not type either");
    assert!(panel.hub.is_some());
}

#[test]
fn revive_and_stop_follow_the_lifecycle() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);

    // s1 is running: `r` is refused locally, `x` arms a stop.
    press(Key::Char('r'), &mut panel, &mut hooks);
    assert!(hooks.revived.is_empty(), "a running turn is not revived");
    assert!(panel
        .hint
        .as_deref()
        .is_some_and(|h| h.contains("正在运行")));
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().confirm_stop.as_deref(),
        Some("s1")
    );
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(hooks.stopped, vec!["s1".to_string()]);

    // s2 is done: `r` revives it; `x` is refused.
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
    press(Key::Char('r'), &mut panel, &mut hooks);
    assert_eq!(hooks.revived, vec!["s2".to_string()]);

    // s3 is idle: `r` revives it, `x` is refused.
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
    press(Key::Char('r'), &mut panel, &mut hooks);
    assert_eq!(hooks.revived.len(), 2, "an idle session revives");
}

#[test]
fn stop_needs_two_presses() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Stop, &mut panel, &mut hooks);
    assert!(hooks.stopped.is_empty(), "the first press only arms");
    assert_eq!(
        panel.hub.as_ref().unwrap().confirm_stop.as_deref(),
        Some("s1")
    );
    press(Key::Stop, &mut panel, &mut hooks);
    assert_eq!(hooks.stopped, vec!["s1".to_string()]);
    assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
}

#[test]
fn the_filter_narrows_the_roster_and_esc_clears_it() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('/'), &mut panel, &mut hooks);
    assert!(panel.hub.as_ref().unwrap().filtering);
    type_str("rot", &mut panel, &mut hooks);
    {
        let hub = panel.hub.as_ref().unwrap();
        assert_eq!(hub.filter, "rot");
        assert_eq!(hub.selected.as_deref(), Some("s2"));
    }
    // Enter leaves filter mode but keeps the filter.
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(!panel.hub.as_ref().unwrap().filtering);
    assert_eq!(panel.hub.as_ref().unwrap().filter, "rot");
    // Esc clears the filter before closing the hub.
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.hub.as_ref().unwrap().filter.is_empty());
    assert!(panel.hub.is_some());
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.hub.is_none());
}

#[test]
fn a_vanished_agent_hands_the_cursor_to_its_neighbour() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));

    // s2 finishes and leaves the roster: the cursor takes the row that
    // slid into its slot, not the top of the list.
    let mut fresh = hooks.snapshot();
    fresh.sessions.retain(|row| row.id != "s2");
    panel.apply_snapshot(fresh);
    assert_eq!(
        panel.hub.as_ref().unwrap().selected.as_deref(),
        Some("s3"),
        "the cursor follows its slot"
    );
}

#[test]
fn an_empty_roster_falls_back_to_the_roster_screen() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Detail
    );
    let mut fresh = hooks.snapshot();
    fresh.sessions.clear();
    panel.apply_snapshot(fresh);
    let hub = panel.hub.as_ref().unwrap();
    assert!(hub.selected.is_none());
    assert_eq!(
        hub.screen,
        crate::hub::HubScreen::Roster,
        "a detail for a vanished agent has nothing to show"
    );
}

/// `⏎` on a SESSIONS row opens the hub's full-screen detail, not the small
/// overlay: the overlay cannot show a worker's live output.
#[test]
fn enter_on_a_side_session_opens_the_hub_detail() {
    let mut hooks = roster();
    hooks.output = vec!["live line".to_string()];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("s2".to_string());
    press(Key::Submit, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the hub opened");
    assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
    assert_eq!(hub.selected.as_deref(), Some("s2"));
    assert_eq!(hub.output, vec!["live line".to_string()]);
    assert_eq!(hub.output_id.as_deref(), Some("s2"));
    assert!(panel.detail.is_none(), "not the small overlay");
}

#[test]
fn opening_the_detail_pulls_the_structured_blocks_too() {
    let mut hooks = roster();
    hooks.blocks = vec![aish_core::OutputBlock {
        kind: aish_core::BlockKind::Thinking,
        text: "weighing the risk".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the detail opened");
    assert_eq!(hub.blocks.len(), 1, "the block ring is read at open");
    assert_eq!(hub.blocks[0].text, "weighing the risk");
}

/// The split view shows a transcript without a trip through the detail.
///
/// `output_id` used to be set only by `⏎`, and the inspector paints a
/// transcript only for the agent it names — so browsing the roster left the
/// right-hand column reading `Output —`, which is the one thing the split
/// view exists to show.
#[test]
fn the_inspector_follows_the_cursor_without_opening_the_detail() {
    let mut hooks = roster();
    hooks.blocks = vec![aish_core::OutputBlock {
        kind: aish_core::BlockKind::User,
        text: "rotate the token".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the hub opened");
    assert_eq!(
        hub.screen,
        crate::hub::HubScreen::Roster,
        "still on the roster"
    );
    assert_eq!(
        hub.output_id.as_deref(),
        Some("s1"),
        "the transcript belongs to the cursor's agent"
    );
    assert_eq!(
        hub.blocks.len(),
        1,
        "the inspector has a transcript to paint"
    );

    // Moving the cursor hands the column to the new agent.
    press(Key::Down, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().unwrap();
    assert_eq!(hub.selected.as_deref(), Some("s2"));
    assert_eq!(
        hub.output_id.as_deref(),
        Some("s2"),
        "the transcript follows the cursor"
    );
}

/// Re-entering the detail keeps the scroll position the person left.
///
/// The `⏎` arm used to refetch and rewind, so looking away and back lost
/// the place in a long transcript.
#[test]
fn re_entering_the_detail_keeps_the_scroll_position() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Detail
    );
    press(Key::Cancel, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Roster
    );
    panel.hub.as_mut().unwrap().scroll = 7;
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().scroll,
        7,
        "the place in the transcript survives the round trip"
    );
}

/// An empty roster has no agent to read a transcript from.
#[test]
fn an_empty_roster_clears_the_transcript_buffers() {
    let mut hooks = roster();
    hooks.blocks = vec![aish_core::OutputBlock {
        kind: aish_core::BlockKind::Text,
        text: "stale".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().blocks.len(), 1);
    let mut fresh = hooks.snapshot();
    fresh.sessions.clear();
    panel.apply_snapshot(fresh);
    press(Key::Down, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().unwrap();
    assert!(hub.output_id.is_none());
    assert!(
        hub.blocks.is_empty(),
        "a vanished agent must not keep painting its transcript: {:?}",
        hub.blocks
    );
}

/// The dialog is one key from the roster and one step past the detail.
#[test]
fn the_dialog_is_reached_by_t_from_the_roster() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the hub is open");
    assert_eq!(hub.screen, crate::hub::HubScreen::Dialog);
    assert_eq!(hub.selected.as_deref(), Some("s1"));
}

/// From the detail, `⏎` goes one step further in rather than doing nothing.
#[test]
fn enter_on_the_detail_opens_the_dialog() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Detail
    );
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Dialog
    );
}

/// `Esc` undoes one step: dialog → detail → roster → closed.
///
/// The dialog must not fall straight back to the roster, or the key means
/// two different jumps depending on which screen it was pressed on.
#[test]
fn escape_walks_back_from_the_dialog_one_screen_at_a_time() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Dialog
    );

    press(Key::Cancel, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Detail,
        "the dialog returns to the detail it was opened from"
    );

    press(Key::Cancel, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().screen,
        crate::hub::HubScreen::Roster
    );

    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.hub.is_none(), "then the hub closes");
}

/// The dialog keeps the selection, so `Esc` lands on the same agent.
#[test]
fn the_dialog_keeps_the_selection_across_the_walk_back() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
    press(Key::Cancel, &mut panel, &mut hooks);
    press(Key::Cancel, &mut panel, &mut hooks);
    assert_eq!(
        panel.hub.as_ref().unwrap().selected.as_deref(),
        Some("s2"),
        "the cursor did not move on the way back"
    );
}

/// The dialog scrolls, and its bound is its own.
///
/// The dialog drops the metadata sections, so its row count is lower than
/// the inspector's: a bound measured with the inspector's rows would let
/// `PgDn` bank rows the painter never draws.
#[test]
fn the_dialog_scrolls_within_its_own_bound() {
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
    for _ in 0..20 {
        press(Key::Down, &mut panel, &mut hooks);
    }
    let hub = panel.hub.as_ref().unwrap();
    let max = hub_scroll_max(hub, &panel.snapshot, crate::hub::dialog_text_width(120), 27);
    assert!(hub.scroll > 0, "the dialog scrolled");
    assert!(
        hub.scroll <= max,
        "scroll {} must stay within the dialog's bound {max}",
        hub.scroll
    );
}

/// `⏎` on the dialog is a no-op, so it must not rewind the reader's place.
///
/// `Esc` does reset the scroll — a screen that reopens at the top is the
/// expected behaviour — so the position that has to survive is the one
/// across a key that means nothing.
#[test]
fn pressing_enter_in_the_dialog_keeps_the_scroll_position() {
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
    for _ in 0..5 {
        press(Key::Down, &mut panel, &mut hooks);
    }
    let before = panel.hub.as_ref().unwrap().scroll;
    assert!(before > 0);
    press(Key::Submit, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().unwrap();
    assert_eq!(hub.screen, crate::hub::HubScreen::Dialog);
    assert_eq!(hub.scroll, before, "a no-op key must not rewind");
}

/// The dialog composer sends a follow-up to the agent it was opened on.
#[test]
fn the_dialog_composer_sends_a_follow_up_to_the_selected_agent() {
    let mut hooks = roster();
    hooks.can_converse = true;
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    // Move the cursor on the roster: in the dialog `j`/`k` scroll the
    // transcript instead, so the selection has to be made first.
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
    press(Key::Char('i'), &mut panel, &mut hooks);
    assert_eq!(panel.conversing.as_deref(), Some("s2"));
    for ch in "go on".chars() {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        hooks.conversed,
        vec![("s2".to_string(), "go on".to_string())],
        "the message reached the selected agent verbatim"
    );
    assert!(
        panel.conversing.is_none(),
        "a delivered message closes the composer"
    );
}

/// A worker that cannot take a follow-up gets the words back.
///
/// Reporting the message as sent when it was not reads as a worker that
/// ignored the person, and the only way they find out is by waiting for an
/// answer that never comes.
#[test]
fn an_undeliverable_follow_up_keeps_its_words_and_says_so() {
    let mut hooks = roster();
    hooks.can_converse = false;
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('i'), &mut panel, &mut hooks);
    for ch in "go on".chars() {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    press(Key::Submit, &mut panel, &mut hooks);
    assert_eq!(
        panel.conversing.as_deref(),
        Some("s1"),
        "the composer stays open"
    );
    assert_eq!(panel.draft, "go on", "the words come back");
    assert!(
        panel.cursor == panel.draft.chars().count(),
        "the cursor is at the end, ready to edit"
    );
}

/// The composer parks the conversation draft, so `Esc` loses nothing.
#[test]
fn abandoning_a_dialog_message_keeps_the_conversation_draft() {
    let mut hooks = roster();
    hooks.can_converse = true;
    let mut panel = start(&mut hooks);
    for ch in "half a line".chars() {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('i'), &mut panel, &mut hooks);
    assert_eq!(panel.draft, "", "the composer starts empty");
    for ch in "not this".chars() {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    press(Key::Cancel, &mut panel, &mut hooks);
    assert!(panel.conversing.is_none());
    assert_eq!(
        panel.draft, "half a line",
        "the conversation's words survived the round trip"
    );
}

/// An empty Enter must not reach the worker.
#[test]
fn an_empty_dialog_message_is_not_sent() {
    let mut hooks = roster();
    hooks.can_converse = true;
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('i'), &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(hooks.conversed.is_empty(), "nothing was sent");
    assert_eq!(panel.conversing.as_deref(), Some("s1"));
}

/// The composer owns the keyboard: hub keys must not act behind it.
#[test]
fn the_dialog_composer_owns_printable_keys() {
    let mut hooks = roster();
    hooks.can_converse = true;
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Char('t'), &mut panel, &mut hooks);
    press(Key::Char('i'), &mut panel, &mut hooks);
    // `x` would arm a stop and `d` a delete on the hub; inside the composer
    // they are just characters.
    for ch in "xd".chars() {
        press(Key::Char(ch), &mut panel, &mut hooks);
    }
    assert_eq!(panel.draft, "xd");
    let hub = panel.hub.as_ref().unwrap();
    assert!(hub.confirm_stop.is_none(), "`x` did not arm a stop");
    assert!(hub.confirm_delete.is_none(), "`d` did not arm a delete");
}

/// The fast tick re-reads the ring and reports a change; a ring that has
/// not moved reports nothing, so an idle worker does not repaint.
#[test]
fn the_fast_tick_follows_the_block_ring() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    press(Key::OpenHub, &mut panel, &mut hooks);
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(
        !refresh_hub_output(&mut panel, &hooks),
        "nothing changed yet"
    );

    hooks.blocks.push(aish_core::OutputBlock {
        kind: aish_core::BlockKind::ToolCall,
        text: "rotate --dry-run".to_string(),
        tool: "bash".to_string(),
        ok: None,
        at: 0,

        ..Default::default()
    });
    assert!(
        refresh_hub_output(&mut panel, &hooks),
        "a new block is a change"
    );
    assert_eq!(panel.hub.as_ref().unwrap().blocks.len(), 1);
    assert!(
        !refresh_hub_output(&mut panel, &hooks),
        "the same ring is not a change"
    );
}

/// Only an open inspector on a running agent is polled fast: a settled row
/// produces no new transcript, and no inspector produces nothing at all.
#[test]
fn only_a_running_agent_with_an_open_inspector_is_live() {
    let mut hooks = roster();
    let mut panel = start(&mut hooks);
    assert!(!hub_live(&panel), "no hub, nothing live");

    press(Key::OpenHub, &mut panel, &mut hooks);
    // The split view reads a transcript as soon as it opens, so an agent
    // that is running is already live — the fast tick has to follow it.
    assert!(
        hub_live(&panel),
        "an open hub on a running agent is live from the first frame"
    );
    press(Key::Down, &mut panel, &mut hooks);
    press(Key::Submit, &mut panel, &mut hooks);
    let id = panel.hub.as_ref().unwrap().selected.clone().unwrap();
    let running = panel
        .snapshot
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .state
        == SessionState::Running;
    assert_eq!(hub_live(&panel), running);

    // A settled row stops the fast tick even with the inspector open.
    let Some(target) = panel.hub.as_ref().unwrap().selected.clone() else {
        return;
    };
    let mut fresh = hooks.snapshot();
    for row in &mut fresh.sessions {
        if row.id == target {
            row.state = SessionState::Done;
        }
    }
    panel.apply_snapshot(fresh);
    assert!(!hub_live(&panel), "a done agent produces nothing new");
}

/// An AGENDA row is a ticket id; `⏎` lands on the agent working it.
#[test]
fn enter_on_an_agenda_row_opens_the_agent_working_it() {
    let mut hooks = roster();
    hooks.snapshot.agenda = vec![crate::state::AgendaItem {
        id: "tk-plan-abc".to_string(),
        n: "②".to_string(),
        title: "rotate".to_string(),
        session: "s2".to_string(),
        state: crate::state::AgendaState::Run,
        dep: String::new(),
        dep_met: false,
        progress: None,
        priority: 0,
    }];
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("tk-plan-abc".to_string());
    press(Key::Submit, &mut panel, &mut hooks);
    let hub = panel.hub.as_ref().expect("the hub opened");
    assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
    assert_eq!(hub.selected.as_deref(), Some("s2"));
}

/// The other sections keep the overlay: only agent rows are the hub's.
#[test]
fn enter_on_a_watch_row_keeps_the_overlay() {
    let mut hooks = roster();
    hooks.snapshot.watch = vec![crate::state::WatchRow {
        id: "w1".to_string(),
        name: "disk /".to_string(),
        value: "71%".to_string(),
        history: Vec::new(),
        bad: false,
        note: String::new(),
        at: "14:05".to_string(),
    }];
    hooks.detail = Some(Detail::row("监视 · disk /", &[("当前", "71%")]));
    let mut panel = start(&mut hooks);
    panel.focus = Focus::Side;
    panel.side_sel = Some("w1".to_string());
    press(Key::Submit, &mut panel, &mut hooks);
    assert!(panel.hub.is_none(), "a watch row is not an agent");
    assert!(panel.detail.is_some());
}

#[test]
fn ctrl_s_and_alt_a_open_the_hub() {
    let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(Key::from_key_event(ctrl_s), Key::OpenHub);
    let alt_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT);
    assert_eq!(Key::from_key_event(alt_a), Key::OpenHub);
}

/// A narrow terminal (80 columns) is below `SPLIT_MIN_WIDTH`, so the hub
/// draws one column and `Tab` swaps the inspector in and out.
#[test]
fn tab_swaps_the_narrow_inspector() {
    const NARROW: u16 = 80;
    let mut hooks = roster();
    let mut panel = Panel::default();
    panel.apply_snapshot(hooks.snapshot());
    refresh(&mut panel, NARROW, H);
    let narrow = |key: Key, panel: &mut Panel, hooks: &mut FakeHooks| {
        apply_key(key, panel, hooks, NARROW, H)
    };
    narrow(Key::OpenHub, &mut panel, &mut hooks);
    assert!(!panel.hub.as_ref().unwrap().narrow_detail, "roster first");
    narrow(Key::Next, &mut panel, &mut hooks);
    assert!(panel.hub.as_ref().unwrap().narrow_detail, "Tab shows it");
    narrow(Key::Next, &mut panel, &mut hooks);
    assert!(!panel.hub.as_ref().unwrap().narrow_detail, "Tab hides it");
}
