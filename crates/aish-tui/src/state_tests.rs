use super::*;
use crate::view::{ChatAnchor, ChatWindow};

fn card(id: &str, state: CardState) -> TimelineItem {
    TimelineItem::Card(DecisionCard {
        id: id.to_string(),
        kind: CardKind::DangerousTool,
        ticket: "s1".to_string(),
        risk: "HIGH".to_string(),
        what: format!("action {id}"),
        why: "because".to_string(),
        state,
        at: "12:00".to_string(),
        proactive_signal: None,
    })
}

fn snapshot(cards: Vec<TimelineItem>) -> Snapshot {
    Snapshot {
        timeline: cards,
        ..Snapshot::default()
    }
}

fn items(rows: &[(Section, &str)]) -> Vec<SideItem> {
    rows.iter()
        .map(|(section, id)| SideItem {
            section: *section,
            id: (*id).to_string(),
        })
        .collect()
}

#[test]
fn tab_cycles_input_chat_side_and_back() {
    assert_eq!(Focus::Input.next(), Focus::Chat);
    assert_eq!(Focus::Chat.next(), Focus::Side);
    assert_eq!(Focus::Side.next(), Focus::Input);
    assert_eq!(Focus::Input.previous(), Focus::Side);
    assert_eq!(Focus::Side.previous(), Focus::Chat);
    assert_eq!(Focus::Chat.previous(), Focus::Input);
    assert_eq!(Focus::default(), Focus::Input);
}

#[test]
fn a_decided_card_reanchors_to_the_oldest_pending_one() {
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot(vec![
        card("a", CardState::Pending),
        card("b", CardState::Pending),
    ]));
    assert_eq!(panel.card_sel.as_deref(), Some("a"));

    // `a` is decided: the anchor must fall to `b`, not to nothing.
    panel.apply_snapshot(snapshot(vec![
        card("a", CardState::Approved),
        card("b", CardState::Pending),
    ]));
    assert_eq!(panel.card_sel.as_deref(), Some("b"));

    // No pending cards left: no selection at all (§2.2).
    panel.apply_snapshot(snapshot(vec![
        card("a", CardState::Approved),
        card("b", CardState::Denied),
    ]));
    assert_eq!(panel.card_sel, None);
}

#[test]
fn a_snapshot_keeps_the_side_selection_and_rederiving_the_list_moves_it() {
    let mut panel = Panel::default();
    panel.set_side_items(items(&[
        (Section::Auto, "a1"),
        (Section::Sessions, "s1"),
        (Section::Sessions, "s2"),
    ]));
    panel.side_sel = Some("s2".to_string());
    panel.side_anchor = Some(Section::Sessions);

    // A snapshot alone must not move the cursor: the row list still
    // describes the previous frame.
    panel.apply_snapshot(Snapshot::default());
    assert_eq!(panel.side_sel.as_deref(), Some("s2"));

    // Re-deriving the list is what re-anchors it: s2 is gone, SESSIONS
    // still has a row, so the cursor lands there.
    panel.set_side_items(items(&[(Section::Watch, "w1"), (Section::Sessions, "s1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("s1"));

    panel.set_side_items(items(&[(Section::Watch, "w1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("w1"), "its section emptied");
}

#[test]
fn proactive_card_strings_follow_the_locale() {
    aish_i18n::set_locale("en-US");
    let proactive = DecisionCard {
        id: "d1".to_string(),
        kind: CardKind::Proactive,
        ticket: String::new(),
        risk: String::new(),
        what: "restart nginx".to_string(),
        why: String::new(),
        state: CardState::Pending,
        at: "14:05".to_string(),
        proactive_signal: Some("sig-1".to_string()),
    };
    let keys = proactive.keys();
    for expected in ["approve", "ignore", "useful", "later", "mute", "detail"] {
        assert!(
            keys.contains(expected),
            "keys {keys:?} missing {expected:?}"
        );
    }
    assert!(
        !keys.contains('批') && !keys.contains('详'),
        "proactive card keys leaked Chinese in en-US: {keys:?}"
    );
    let headline = proactive.headline();
    assert!(headline.contains("proactive"), "{headline:?}");
    assert!(
        !headline.contains('主'),
        "proactive card headline leaked Chinese in en-US: {headline:?}"
    );
    assert_eq!(CardState::Approved.verdict(CardKind::Proactive), "Approved");
    assert_eq!(CardState::Denied.verdict(CardKind::Proactive), "Ignored");
    assert_eq!(
        CardState::Approved.verdict(CardKind::ProposedWatch),
        "Enabled"
    );
    assert_eq!(
        CardState::Denied.verdict(CardKind::ProposedWatch),
        "Ignored"
    );
    aish_i18n::set_locale("en-US");
}

#[test]
fn card_stepping_cycles_only_pending_cards() {
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot(vec![
        card("a", CardState::Approved),
        card("b", CardState::Pending),
        card("c", CardState::Denied),
        card("d", CardState::Pending),
    ]));
    assert_eq!(panel.card_sel.as_deref(), Some("b"));
    panel.step_card(1);
    assert_eq!(panel.card_sel.as_deref(), Some("d"));
    panel.step_card(1);
    assert_eq!(panel.card_sel.as_deref(), Some("b"), "wraps to the oldest");
    panel.step_card(-1);
    assert_eq!(panel.card_sel.as_deref(), Some("d"), "wraps backwards");
}

#[test]
fn an_empty_side_list_clears_the_side_selection() {
    let mut panel = Panel::default();
    panel.set_side_items(items(&[(Section::Auto, "a1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("a1"));
    panel.set_side_items(Vec::new());
    assert_eq!(panel.side_sel, None);
    panel.step_side(1); // must not panic
    assert_eq!(panel.side_sel, None);
}

#[test]
fn a_vanished_side_row_moves_to_its_section_then_the_next_one() {
    let mut panel = Panel::default();
    panel.set_side_items(items(&[
        (Section::Auto, "a1"),
        (Section::Agenda, "g1"),
        (Section::Agenda, "g2"),
    ]));
    panel.side_sel = Some("g2".to_string());
    panel.side_anchor = Some(Section::Agenda);

    // g2 is gone but the section is not: land in AGENDA.
    panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Agenda, "g1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("g1"));

    // AGENDA empties: fall to the next non-empty section.
    panel.side_sel = Some("g1".to_string());
    panel.side_anchor = Some(Section::Agenda);
    panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Watch, "w1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("w1"));
}

#[test]
fn side_stepping_crosses_section_boundaries_and_pages_by_section() {
    let mut panel = Panel::default();
    panel.set_side_items(items(&[
        (Section::Auto, "a1"),
        (Section::Agenda, "g1"),
        (Section::Sessions, "s1"),
        (Section::Watch, "w1"),
    ]));
    assert_eq!(panel.side_sel.as_deref(), Some("a1"));
    panel.step_side(1);
    assert_eq!(panel.side_sel.as_deref(), Some("g1"));
    panel.step_side_section(1);
    assert_eq!(panel.side_sel.as_deref(), Some("s1"));
    panel.step_side_section(1);
    assert_eq!(panel.side_sel.as_deref(), Some("w1"));
    panel.step_side_section(1);
    assert_eq!(panel.side_sel.as_deref(), Some("w1"), "clamps at the end");
    panel.step_side_section(-1);
    assert_eq!(panel.side_sel.as_deref(), Some("s1"));
    panel.step_side_section(-1);
    assert_eq!(panel.side_sel.as_deref(), Some("g1"));
    panel.step_side_section(-1);
    assert_eq!(panel.side_sel.as_deref(), Some("a1"));
    panel.step_side_section(-1);
    assert_eq!(panel.side_sel.as_deref(), Some("a1"), "clamps at the start");
}

#[test]
fn an_empty_enter_keeps_the_composer_open_with_its_draft() {
    let mut panel = Panel::default();
    panel.insert_char(' ');
    assert_eq!(panel.take_draft(), None, "blank drafts are not submitted");
    assert!(panel.draft.is_empty());
    panel.insert_char('h');
    assert_eq!(panel.take_draft().as_deref(), Some("h"));
    assert!(panel.draft.is_empty(), "a submitted draft is consumed");
    assert_eq!(panel.cursor, 0);
}

#[test]
fn editing_operates_at_the_cursor() {
    let mut panel = Panel::default();
    for ch in "helo".chars() {
        panel.insert_char(ch);
    }
    panel.move_cursor(-1);
    panel.insert_char('l');
    assert_eq!(panel.draft, "hello");
    assert_eq!(panel.char_len(), 5);
    panel.jump_cursor(true);
    panel.delete_forward();
    assert_eq!(panel.draft, "hello", "forward delete at the end is a no-op");
    panel.jump_cursor(false);
    panel.delete_forward();
    assert_eq!(
        panel.draft, "ello",
        "forward delete at the start drops one char"
    );
    panel.backspace();
    assert_eq!(panel.draft, "ello", "backspace at the start is a no-op");
    panel.jump_cursor(true);
    panel.backspace();
    assert_eq!(panel.draft, "ell");
}

#[test]
fn kill_word_and_kill_to_start_match_readline() {
    let mut panel = Panel::default();
    for ch in "rotate the token".chars() {
        panel.insert_char(ch);
    }
    panel.kill_word();
    assert_eq!(panel.draft, "rotate the ");
    panel.kill_to_start();
    assert_eq!(panel.draft, "");
    assert_eq!(panel.cursor, 0);
}

#[test]
fn draft_at_cursor_splits_around_the_character() {
    let mut panel = Panel::default();
    for ch in "abc".chars() {
        panel.insert_char(ch);
    }
    panel.move_cursor(-1);
    let (before, at, after) = panel.draft_at_cursor();
    assert_eq!(before, "ab");
    assert_eq!(at, Some('c'));
    assert_eq!(after, "");
}

/// Every lifecycle state the hub can report must be representable, and the
/// live/settled split drives the header count and the frame cadence.
#[test]
fn every_hub_lifecycle_state_is_representable() {
    // The wire names from `aish_supervisor::hub::SessionLifecycle::as_str`.
    for (state, wire) in [
        (SessionState::Running, "running"),
        (SessionState::Waiting, "approval"),
        (SessionState::Answer, "answer"),
        (SessionState::Review, "review"),
        (SessionState::Idle, "idle"),
        (SessionState::Done, "done"),
        (SessionState::Failed, "failed"),
    ] {
        assert!(!state.label().is_empty(), "{wire} has no label");
    }
    // Only a session a worker is actually inside counts as live: a settled
    // row must not make the board look busy.
    assert!(SessionState::Running.active());
    for asking in [
        SessionState::Waiting,
        SessionState::Answer,
        SessionState::Review,
    ] {
        assert!(asking.active(), "{asking:?} is still the board asking");
    }
    for settled in [SessionState::Idle, SessionState::Done, SessionState::Failed] {
        assert!(!settled.active(), "{} is not live", settled.label());
    }
    assert!(SessionState::Done.settled());
    assert!(SessionState::Failed.settled());
    assert!(!SessionState::Idle.settled(), "idle is resumable, not over");
}

/// A wait and a review both need a person, but they are not the same
/// question: one is answered inside a turn, the other accepts finished
/// work. The board used to label both `◆ 等审批`, which told the person an
/// approval was owed for a `ready` report.
#[test]
fn a_review_is_not_an_approval_wait() {
    assert!(SessionState::Waiting.needs_person());
    assert!(SessionState::Answer.needs_person());
    assert!(SessionState::Review.needs_person());
    // Three different acts, three different words: a grant, an answer, an
    // acceptance. Any pair sharing a label is the defect this test exists for.
    let asking = [
        SessionState::Waiting.label(),
        SessionState::Answer.label(),
        SessionState::Review.label(),
    ];
    for (index, left) in asking.iter().enumerate() {
        for right in &asking[index + 1..] {
            assert_ne!(left, right, "two waiting states share a label");
        }
    }
    assert!(SessionState::Review.label().contains("验收"));
    for quiet in [
        SessionState::Running,
        SessionState::Idle,
        SessionState::Done,
        SessionState::Failed,
    ] {
        assert!(!quiet.needs_person(), "{} asks nobody", quiet.label());
    }
}

/// A review row must name the work waiting on the person, and still start
/// with the `◆` glyph the column scans for. The bare word said only that
/// somebody owed an acceptance.
#[test]
fn a_review_row_label_names_the_work_and_keeps_the_glyph() {
    let row = SessionRow {
        id: "s5".to_string(),
        backend: "aish".to_string(),
        task: "⑤ deploy".to_string(),
        state: SessionState::Review,
        ctx_percent: 0.5,
        tools: Vec::new(),
        tool: String::new(),
        idle: String::new(),
    };
    let label = row.state_label();
    assert!(label.starts_with('◆'), "the glyph leads: {label:?}");
    assert!(label.contains("待验收"), "{label:?}");
    assert!(label.contains("deploy"), "names the work: {label:?}");

    // Every other lifecycle keeps its bare word: only a wait owes an
    // explanation of *what* it waits on.
    let bare = SessionRow {
        state: SessionState::Running,
        ..row.clone()
    };
    assert_eq!(bare.state_label(), "running");
    let idle = SessionRow {
        state: SessionState::Idle,
        ..row
    };
    assert_eq!(idle.state_label(), "idle");
}

/// A label never ends in a bare separator: a wait with no tool name says
/// its state alone, and a review with no task title falls back to the row
/// id so it is still identifiable.
#[test]
fn a_wait_with_nothing_to_name_keeps_a_usable_label() {
    let row = SessionRow {
        id: "s1".to_string(),
        backend: "aish".to_string(),
        task: String::new(),
        state: SessionState::Review,
        ctx_percent: 0.0,
        tools: Vec::new(),
        tool: String::new(),
        idle: String::new(),
    };
    assert_eq!(row.state_label(), "◆ 待验收 · s1");
    let waiting = SessionRow {
        state: SessionState::Waiting,
        ..row
    };
    assert_eq!(waiting.state_label(), "◆ 等审批");
    let answered = SessionRow {
        state: SessionState::Answer,
        tool: "  ".to_string(),
        ..waiting
    };
    assert_eq!(answered.state_label(), "◆ 等回答");
}

/// A vanished row hands the cursor to the row that slid into its slot, not
/// to the oldest row of the section (§3: 同段相邻条目).
#[test]
fn a_vanished_side_row_hands_the_cursor_to_its_neighbour() {
    let mut panel = Panel::default();
    panel.set_side_items(items(&[
        (Section::Auto, "a1"),
        (Section::Auto, "a2"),
        (Section::Auto, "a3"),
        (Section::Sessions, "s1"),
    ]));
    panel.side_sel = Some("a2".to_string());
    panel.side_anchor = Some(Section::Auto);
    // `a2` disappears: `a3` now occupies its slot and takes the cursor.
    panel.set_side_items(items(&[
        (Section::Auto, "a1"),
        (Section::Auto, "a3"),
        (Section::Sessions, "s1"),
    ]));
    assert_eq!(panel.side_sel.as_deref(), Some("a3"));

    // The last row of a section vanishes: step up to the one above it.
    panel.side_sel = Some("a3".to_string());
    panel.side_anchor = Some(Section::Auto);
    panel.set_side_items(items(&[(Section::Auto, "a1"), (Section::Sessions, "s1")]));
    assert_eq!(panel.side_sel.as_deref(), Some("a1"), "no neighbour below");
}

/// A `ChatWindow` as the layout would report it.
fn window(total: usize, scrolled: u16, max_scroll: u16, card_hidden: bool) -> ChatWindow {
    ChatWindow {
        total,
        scrolled,
        max_scroll,
        card_hidden,
        anchor: None,
    }
}

/// A manual scroll starts from the row that is on screen, not from the
/// anchor: a pinned card offsets the window while `chat_scroll` is still
/// zero, so reading the anchor would jump the view by the pin offset.
#[test]
fn a_manual_scroll_starts_from_the_painted_row() {
    let mut panel = Panel::default();
    // The layout painted a window 7 rows up from the bottom.
    panel.sync_chat(&window(100, 7, 70, false));
    assert_eq!(panel.chat_scroll, 7, "the painted scroll is adopted");
    panel.scroll_chat(1);
    assert_eq!(
        panel.chat_scroll, 8,
        "one press moves one row from the view"
    );
    assert!(panel.free_scroll);
    panel.scroll_chat(-1);
    assert_eq!(panel.chat_scroll, 7);
}

/// The layout is the authority on where the window ended up: the state
/// adopts its scroll, bound and visibility wholesale, so the next key acts
/// on the frame that was painted rather than on a stale anchor.
#[test]
fn the_painted_window_is_adopted_wholesale() {
    let mut panel = Panel::default();
    panel.sync_chat(&window(100, 7, 70, true));
    assert_eq!(panel.chat_scroll, 7);
    assert_eq!(panel.chat_max, 70);
    assert!(panel.card_hidden);
    // A later frame that shrank the timeline and brought the card back into
    // view must be adopted too, including the smaller bound.
    panel.sync_chat(&window(40, 3, 10, false));
    assert_eq!(panel.chat_scroll, 3);
    assert_eq!(panel.chat_max, 10);
    assert!(!panel.card_hidden);
}

/// The anchor is only recorded while browsing: a window that follows the
/// end has no row to hold still, and pinning one would freeze it on the
/// next append.
#[test]
fn the_anchor_is_recorded_only_while_browsing() {
    let mut panel = Panel::default();
    let anchor = ChatAnchor {
        text: "line 7".to_string(),
        card_row: 0,
        index: 7,
    };
    let mut painted = window(100, 0, 70, false);
    painted.anchor = Some(anchor.clone());
    panel.sync_chat(&painted);
    assert!(
        panel.chat_anchor.is_none(),
        "following the end must not pin a row"
    );

    panel.chat_scroll = 7;
    panel.free_scroll = true;
    panel.sync_chat(&painted);
    assert_eq!(panel.chat_anchor.as_ref(), Some(&anchor));
}

/// `End`/`G` and a hand scroll both clear the card pin, so neither the
/// selected card nor a stale pin can move a window the person set.
#[test]
fn following_and_scrolling_clear_the_card_pin() {
    let mut panel = Panel {
        card_pin: true,
        ..Panel::default()
    };
    panel.follow_chat();
    assert!(!panel.card_pin);
    panel.card_pin = true;
    panel.scroll_chat(1);
    assert!(!panel.card_pin);
}

/// Entering CHAT and stepping the card are the two things that may bring a
/// card into view; a snapshot re-anchoring the selection is not.
#[test]
fn only_asking_for_a_card_pins_it() {
    let mut panel = Panel::default();
    panel.apply_snapshot(snapshot(vec![card("a", CardState::Pending)]));
    assert_eq!(panel.card_sel.as_deref(), Some("a"));
    assert!(!panel.card_pin, "a card arriving must not move the view");

    panel.focus_chat();
    assert!(panel.card_pin, "entering CHAT asks to see the card");

    panel.follow_chat();
    assert!(!panel.card_pin);
    panel.step_card(1);
    assert!(panel.card_pin, "stepping asks to see the next card");

    panel.apply_snapshot(snapshot(vec![card("b", CardState::Pending)]));
    assert_eq!(panel.card_sel.as_deref(), Some("b"));
    assert!(!panel.card_pin, "a replacement must not inherit the pin");
}

/// `y`/`n` must not decide a card the person cannot see: the visibility is
/// the frame's, written back after painting, not a guess from the anchor.
#[test]
fn the_card_visibility_follows_the_painted_frame() {
    let mut panel = Panel::default();
    panel.sync_chat(&window(100, 7, 70, true));
    assert!(panel.card_hidden, "an off-screen card is not answerable");
    panel.sync_chat(&window(100, 7, 70, false));
    assert!(!panel.card_hidden);
    // A hand scroll re-derives it from the next frame, so the stale flag
    // must not linger and block a card that is now on screen.
    panel.sync_chat(&window(100, 7, 70, true));
    panel.scroll_chat(1);
    assert!(!panel.card_hidden, "the next frame decides visibility");
}

fn proactive_row(id: &str) -> ProactiveDecision {
    ProactiveDecision {
        signal_id: id.to_string(),
        category: "watch".to_string(),
        verdict: "act".to_string(),
        silent: false,
        depth: "notify".to_string(),
        outcome: "logged".to_string(),
        suppressed_by: String::new(),
        why: String::new(),
        created_at: "12:00".to_string(),
    }
}

fn proactive_snapshot(ids: &[&str]) -> Snapshot {
    Snapshot {
        proactive: ProactiveView {
            mode: "active".to_string(),
            recent_log: ids.iter().map(|id| proactive_row(id)).collect(),
            ..ProactiveView::default()
        },
        ..Snapshot::default()
    }
}

#[test]
fn proactive_recent_is_bounded_to_the_last_ten() {
    let ids: Vec<String> = (0..15).map(|n| format!("sig-{n}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let snapshot = proactive_snapshot(&refs);
    let recent = snapshot.proactive.recent();
    assert_eq!(recent.len(), PROACTIVE_RECENT_LIMIT);
    assert_eq!(recent.first().unwrap().signal_id, "sig-5");
    assert_eq!(recent.last().unwrap().signal_id, "sig-14");
}

#[test]
fn proactive_selection_follows_the_newest_and_steps() {
    let mut panel = Panel::default();
    panel.apply_snapshot(proactive_snapshot(&["a", "b", "c"]));
    panel.open_proactive();
    assert!(panel.overlay_open());
    assert_eq!(
        panel.selected_proactive().map(|row| row.signal_id.as_str()),
        Some("c"),
        "opening selects the newest decision"
    );
    panel.step_proactive(-1);
    assert_eq!(
        panel.selected_proactive().map(|row| row.signal_id.as_str()),
        Some("b")
    );
    panel.step_proactive(-1);
    panel.step_proactive(-1);
    assert_eq!(
        panel.selected_proactive().map(|row| row.signal_id.as_str()),
        Some("a"),
        "stepping clamps at the oldest decision"
    );
    panel.step_proactive(1);
    panel.step_proactive(5);
    assert_eq!(
        panel.selected_proactive().map(|row| row.signal_id.as_str()),
        Some("c"),
        "stepping clamps at the newest decision"
    );

    // The selected row is gone from the next snapshot: the panel follows
    // the newest row instead of keeping a stale selection.
    panel.step_proactive(-1);
    panel.apply_snapshot(proactive_snapshot(&["d", "e"]));
    assert_eq!(
        panel.selected_proactive().map(|row| row.signal_id.as_str()),
        Some("e")
    );
}

#[test]
fn an_empty_proactive_log_selects_nothing() {
    let mut panel = Panel::default();
    panel.apply_snapshot(proactive_snapshot(&[]));
    panel.open_proactive();
    assert!(panel.selected_proactive().is_none());
    assert!(panel.selected_proactive_index().is_none());
    panel.step_proactive(1);
    assert!(panel.selected_proactive().is_none());
    panel.close_overlays();
    assert!(!panel.overlay_open());
    assert!(panel.proactive_panel.is_none());
}
