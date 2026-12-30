use super::inspector::{output_rows, RESULT_KEEP, TOOL_KEEP, USER_LABEL};
use aish_core::{BlockKind, OutputBlock};
use aish_md_render::{MdSpan, MdStyle};
/// A live dialog's hint names the reply key; a finished one does not.
///
/// Naming `i` on a session that cannot take a message would be a key that
/// does nothing, and the only feedback would be "the worker is gone".
#[test]
fn a_live_dialog_names_the_reply_key_and_a_finished_one_does_not() {
    let live = dialog_hints(SessionState::Listening);
    assert!(
        live.contains('i'),
        "a listening agent can take a reply: {live}"
    );
    let done = dialog_hints(SessionState::Idle);
    assert_ne!(live, done, "the two hints say different things");
    assert!(
        !done.contains(" i "),
        "a finished agent cannot, so the key is not named: {done}"
    );
}

use super::*;
use crate::state::{SessionRow, Snapshot, ToolCallRow};

fn row(id: &str, state: SessionState, tools: usize) -> SessionRow {
    SessionRow {
        id: id.to_string(),
        backend: "aish".to_string(),
        task: format!("task {id}"),
        state,
        ctx_percent: 0.25,
        tools: (0..tools)
            .map(|index| ToolCallRow {
                name: format!("tool{index}"),
                ok: Some(true),
                at: "14:05".to_string(),
            })
            .collect(),
        tool: String::new(),
        idle: String::new(),
    }
}

#[test]
fn the_inspector_shows_the_result_card_acceptance_and_artifacts() {
    let r = row("s1", SessionState::Done, 0);
    let result = crate::state::SessionResult {
        body: "result: check-ok\nopen: remaining".to_string(),
        acceptance: vec!["result contains check-ok".to_string()],
        artifacts: vec!["report.md".to_string()],
    };
    let rows = inspector(Some(&r), &[], &[], 80, &[], Some(&result));
    let text = rows
        .iter()
        .map(|row| row.text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("result contains check-ok"), "{text}");
    assert!(text.contains("report.md"), "{text}");
    assert!(text.contains("result: check-ok"), "{text}");
    assert!(text.contains("open: remaining"), "{text}");
}

fn snapshot(rows: Vec<SessionRow>) -> Snapshot {
    Snapshot {
        sessions: rows,
        ..Snapshot::default()
    }
}

/// A turn shaped like the live ones: thirteen shell calls, each with a
/// 120-character command, whose results arrive the way the producer sends
/// them — framing and locale noise already stripped.
fn a_thirteen_call_turn() -> Vec<OutputBlock> {
    let command = "ssh -o BatchMode=yes -o ConnectTimeout=10 root@10.10.17.130 'systemctl list-unit-files | grep -iE \"^httpd|^apache2\"' 2>&1";
    let raw = "<stdout>\nbash: warning: setlocale: LC_ALL: cannot change locale\nunit.service\ndisabled\n</stdout>\n<return_code>0</return_code>";
    let mut blocks = vec![OutputBlock {
        kind: BlockKind::Status,
        text: "[worker] dispatch: aish-exec (runs in its own aish --exec process)".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    for n in 0..13 {
        blocks.push(OutputBlock {
            kind: BlockKind::ToolCall,
            text: aish_core::one_line(
                &command.replace("httpd", &format!("unit{n}")),
                aish_core::TOOL_TARGET_CHARS,
            ),
            tool: "bash".to_string(),
            ok: None,
            at: n,

            ..Default::default()
        });
        blocks.push(OutputBlock {
            kind: BlockKind::ToolResult,
            text: aish_core::clean_tool_output(
                &raw.replace("unit.service", &format!("unit{n}.service")),
                aish_core::TOOL_RESULT_LINES,
            ),
            tool: "bash".to_string(),
            ok: Some(true),
            at: n,

            ..Default::default()
        });
    }
    blocks
}

/// How many terminal lines this turn costs in the panel.
fn painted_lines(blocks: &[OutputBlock], width: u16) -> usize {
    lay_out(&output_rows(blocks, width, &[]), width).len()
}

/// The reason the OUTPUT section is readable: a turn's cost is bounded by
/// the window, not by how many tools the worker called.
///
/// Live, this turn painted 79 rows at 97 columns — a page and a half for a
/// panel a person watches while the worker runs. The three costs were the
/// `<stdout>` tag taking a result line, every command wrapping to two or
/// three rows, and every step being kept however old.
#[test]
fn a_thirteen_call_turn_costs_a_panel_not_a_page() {
    let blocks = a_thirteen_call_turn();
    assert!(
        painted_lines(&blocks, 97) <= 30,
        "{} rows at width 97",
        painted_lines(&blocks, 97)
    );
    assert!(
        painted_lines(&blocks, 60) <= 38,
        "{} rows at width 60",
        painted_lines(&blocks, 60)
    );
}

/// Live, a finished session's inspector said `Tools —` directly above an
/// Output section listing twelve calls: the row came back from the store
/// with no live tool ring, so the section denied what the one below showed.
#[test]
fn a_restored_session_names_its_tools_from_the_transcript() {
    let mut session = row("s1", SessionState::Idle, 0);
    session.tools.clear();
    let blocks = vec![
        OutputBlock {
            kind: BlockKind::ToolCall,
            text: "ls -la".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 0,

            ..Default::default()
        },
        OutputBlock {
            kind: BlockKind::ToolResult,
            text: "total 8".to_string(),
            tool: "bash".to_string(),
            ok: Some(true),
            at: 0,

            ..Default::default()
        },
    ];
    let rows = inspector(Some(&session), &blocks, &[], 80, &[], None);
    let painted: Vec<String> = rows
        .iter()
        .flat_map(|row| row.spans.iter().map(|span| span.text.clone()))
        .collect();
    assert!(
        painted.iter().any(|line| line.starts_with("• bash")),
        "{painted:?}"
    );
    assert!(!painted.iter().any(|line| line == "—"), "{painted:?}");
}

/// Collapsing is visible: the skipped steps are counted and named by tool.
#[test]
fn the_collapsed_steps_are_counted_and_named() {
    let blocks = a_thirteen_call_turn();
    let rows = output_rows(&blocks, 97, &[]);
    let summary = rows
        .iter()
        .find(|row| row.kind == RowKind::Dim && row.spans.iter().any(|s| s.text.contains('×')))
        .expect("a counted row for the steps that were collapsed");
    let text: String = summary
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    // Locale-independent: the rendered line is the template with both
    // arguments filled, so a locale switch cannot silently drop the count.
    // Derived from `TOOL_KEEP` rather than a literal: the count of hidden
    // steps is 13 minus whatever the window keeps, and a hardcoded 5 would
    // pin the window instead of the behaviour.
    let hidden = 13 - TOOL_KEEP;
    let mut args = std::collections::HashMap::new();
    args.insert("n".to_string(), hidden.to_string());
    args.insert("tools".to_string(), format!("bash ×{hidden}"));
    assert_eq!(
        text,
        aish_i18n::t_with_args("shell.board.output_steps_hidden", &args)
    );
}

/// Every card head carries its clock, and the clock is de-emphasised.
///
/// The gutter is fixed, so a card without a time still aligns its content
/// on the same column as one with.
#[test]
fn a_card_head_carries_its_clock_in_a_fixed_gutter() {
    let blocks = vec![
        OutputBlock {
            kind: BlockKind::ToolCall,
            text: "ls".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 1_700_000_000,

            ..Default::default()
        },
        OutputBlock {
            kind: BlockKind::ToolCall,
            text: "pwd".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 0,

            ..Default::default()
        },
    ];
    let rows = output_rows(&blocks, 60, &[]);
    let heads: Vec<&InspectorRow> = rows
        .iter()
        .filter(|row| row.kind == RowKind::Tool)
        .collect();
    assert_eq!(heads.len(), 2, "{rows:?}");
    let clock = crate::view::clock_at_secs(1_700_000_000);
    assert!(
        heads[0].spans.iter().any(|span| span.text.contains(&clock)),
        "the timed card shows its clock: {:?}",
        heads[0].spans
    );
    assert!(
        heads[0].spans.iter().any(|span| span.style == MdStyle::Dim),
        "the clock is dim, not the row's accent: {:?}",
        heads[0].spans
    );
    // An unknown time draws nothing rather than `00:00`, and the head text
    // still starts on the same column the timed card's does.
    assert!(
        !heads[1].spans.iter().any(|span| span.text.contains(':')),
        "at == 0 is unknown, not midnight: {:?}",
        heads[1].spans
    );
    let column = |row: &InspectorRow| -> usize {
        row.spans
            .iter()
            .find(|span| span.style == MdStyle::Plain)
            .map(|span| {
                row.spans
                    .iter()
                    .take_while(|s| !std::ptr::eq(*s, span))
                    .map(|s| display_width(&s.text))
                    .sum()
            })
            .unwrap_or(0)
    };
    assert_eq!(
        column(heads[0]),
        column(heads[1]),
        "the gutter is fixed, so both heads start on one column"
    );
}

/// A card's result lines sit under its head, not beside it.
///
/// The clock gutter indents the results to the head's content column: a
/// result flush with the gutter would look like a new step rather than the
/// output of the one above.
#[test]
fn a_result_indents_to_its_head_and_a_card_gets_air() {
    let blocks = vec![
        OutputBlock {
            kind: BlockKind::ToolCall,
            text: "ls".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 1_700_000_000,

            ..Default::default()
        },
        OutputBlock {
            kind: BlockKind::ToolResult,
            text: "a.txt\nb.txt".to_string(),
            tool: "bash".to_string(),
            ok: Some(true),
            at: 1_700_000_000,

            ..Default::default()
        },
        OutputBlock {
            kind: BlockKind::ToolCall,
            text: "pwd".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 1_700_000_000,

            ..Default::default()
        },
    ];
    let rows = output_rows(&blocks, 60, &[]);
    let head = rows.iter().find(|row| row.kind == RowKind::Tool).unwrap();
    let result = rows
        .iter()
        .find(|row| matches!(row.kind, RowKind::ToolResult { .. }))
        .unwrap();
    assert!(
        result.indent > head.indent,
        "a result sits inside its card: head {} result {}",
        head.indent,
        result.indent
    );
    // Two calls in a row are separated by the first card's close row, not
    // by a blank: the rail's `╰─` is what tells one step from the next, so
    // a blank row on top of it would be a second separator saying the same
    // thing and costing a row of a short panel.
    let second_head = rows
        .iter()
        .filter(|row| row.kind == RowKind::Tool)
        .nth(1)
        .unwrap();
    let position = rows
        .iter()
        .position(|row| std::ptr::eq(row, second_head))
        .unwrap();
    assert!(
        position > 0 && rows[position - 1].kind == RowKind::ToolEnd { ok: Some(true) },
        "the close row separates the cards: {:?}",
        rows.iter().map(|row| row.kind).collect::<Vec<_>>()
    );
}

/// The agent's prose is the answer, and an answer is never collapsed.
#[test]
fn the_answer_before_the_window_still_renders() {
    let mut blocks = a_thirteen_call_turn();
    blocks.insert(
        3,
        OutputBlock {
            kind: BlockKind::Text,
            text: "the httpd unit is disabled".to_string(),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        },
    );
    let painted: String = lay_out(&output_rows(&blocks, 97, &[]), 97)
        .iter()
        .flat_map(|row| row.spans.iter().map(|span| span.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(painted.contains("the httpd unit is disabled"), "{painted}");
}

/// A status line is a note: one row, however long the note is.
#[test]
fn a_status_line_stays_one_row() {
    let blocks = vec![OutputBlock {
        kind: BlockKind::Status,
        text: format!("[worker] {}", "detail ".repeat(60)),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = output_rows(&blocks, 97, &[]);
    let text: String = rows[0]
        .spans
        .iter()
        .map(|span| span.text.as_str())
        .collect();
    assert!(text.ends_with('…'), "{text}");
    assert!(text.chars().count() <= 96, "{} chars", text.chars().count());
}

#[test]
fn the_filter_matches_id_backend_and_task() {
    let mut row = row("s1", SessionState::Running, 0);
    row.backend = "claude".to_string();
    row.task = "rotate the token".to_string();
    assert!(matches(&row, ""));
    assert!(matches(&row, "S1"), "case-insensitive id");
    assert!(matches(&row, "clau"), "backend");
    assert!(matches(&row, "token"), "task");
    assert!(!matches(&row, "verify"));
}

#[test]
fn the_window_keeps_the_selection_visible() {
    let needs = vec![1u16; 20];
    let pick = window(&needs, 5, Some(10));
    assert!(pick.start <= 10 && 10 < pick.start + pick.shown);
    assert!(pick.shown + usize::from(pick.before > 0) + usize::from(pick.after > 0) <= 5);
}

#[test]
fn the_window_counts_markers_against_the_budget() {
    // Ten two-row entries in a five-row budget: the markers themselves
    // must fit, so at most one entry plus two markers is possible.
    let needs = vec![2u16; 10];
    let pick = window(&needs, 5, Some(5));
    let used: usize = needs[pick.start..pick.start + pick.shown]
        .iter()
        .map(|rows| usize::from(*rows))
        .sum();
    let markers = usize::from(pick.before > 0) + usize::from(pick.after > 0);
    assert!(used + markers <= 5, "{pick:?}");
    assert!(pick.start <= 5 && 5 < pick.start + pick.shown);
}

#[test]
fn the_window_never_splits_an_entry() {
    let needs = vec![2u16, 2, 2, 2];
    let pick = window(&needs, 3, Some(0));
    assert_eq!(pick.shown, 1, "one two-row entry and its marker: {pick:?}");
}

#[test]
fn an_empty_roster_has_no_window() {
    let pick = window(&[], 5, None);
    assert_eq!(pick.shown, 0);
    assert_eq!(pick.after, 0);
}

#[test]
fn the_cursor_takes_the_slot_of_a_vanished_row() {
    let mut hub = Hub::open(
        &snapshot(vec![
            row("s1", SessionState::Running, 0),
            row("s2", SessionState::Done, 0),
            row("s3", SessionState::Idle, 0),
        ]),
        None,
    );
    hub.step(&snapshot(vec![]), 0); // no-op, keeps the API honest
    hub.selected = Some("s2".to_string());
    hub.reanchor(&snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Done, 0),
        row("s3", SessionState::Idle, 0),
    ]));
    assert_eq!(hub.selected.as_deref(), Some("s2"));
    hub.reanchor(&snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s3", SessionState::Idle, 0),
    ]));
    assert_eq!(
        hub.selected.as_deref(),
        Some("s3"),
        "the row that took the slot"
    );
}

#[test]
fn the_cursor_falls_to_the_last_row_when_the_tail_vanishes() {
    let mut hub = Hub::open(
        &snapshot(vec![
            row("s1", SessionState::Running, 0),
            row("s2", SessionState::Done, 0),
        ]),
        Some("s2"),
    );
    hub.reanchor(&snapshot(vec![row("s1", SessionState::Running, 0)]));
    assert_eq!(hub.selected.as_deref(), Some("s1"));
}

#[test]
fn an_empty_roster_clears_the_cursor_and_the_screen() {
    let mut hub = Hub::open(&snapshot(vec![row("s1", SessionState::Running, 0)]), None);
    hub.screen = HubScreen::Detail;
    hub.reanchor(&snapshot(Vec::new()));
    assert!(hub.selected.is_none());
    assert_eq!(hub.screen, HubScreen::Roster);
}

#[test]
fn the_lifecycle_rules_match_the_supervisor() {
    assert!(can_revive(SessionState::Idle));
    assert!(can_revive(SessionState::Done));
    assert!(can_revive(SessionState::Failed));
    assert!(!can_revive(SessionState::Running));
    assert!(!can_revive(SessionState::Waiting));
    assert!(!can_revive(SessionState::Answer));
    assert!(
        !can_revive(SessionState::Review),
        "reviving a finished session would throw its result card away"
    );

    for live in [
        SessionState::Running,
        SessionState::Waiting,
        SessionState::Answer,
        SessionState::Review,
    ] {
        assert!(can_stop(live), "{live:?} can be stopped");
    }
    assert!(!can_stop(SessionState::Idle));
    // Every state a person has to act on explains what reviving would cost,
    // so the hub's refusal line is never empty where `r` is refused.
    for state in [
        SessionState::Running,
        SessionState::Waiting,
        SessionState::Answer,
        SessionState::Review,
    ] {
        assert!(!revive_refusal(state).is_empty(), "{state:?}");
    }
    // And each refusal names its own reason: a person who is told "it is
    // waiting for an answer" about finished work will type at the wrong row.
    let reasons = [
        revive_refusal(SessionState::Running),
        revive_refusal(SessionState::Waiting),
        revive_refusal(SessionState::Answer),
        revive_refusal(SessionState::Review),
    ];
    for (index, left) in reasons.iter().enumerate() {
        for right in &reasons[index + 1..] {
            assert_ne!(left, right, "two refusals share one reason");
        }
    }
}

#[test]
fn the_inspector_says_usage_dash_without_a_reading() {
    let mut row = row("s1", SessionState::Idle, 0);
    row.ctx_percent = 0.0;
    let rows = inspector(Some(&row), &[], &[], 40, &[], None);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter().any(|line| line.contains("usage —")),
        "no invented percentage: {text:?}"
    );
    assert!(
        text.iter()
            .any(|line| line.contains(&aish_i18n::t("shell.board.sec_output"))),
        "the output section is always named: {text:?}"
    );
    assert!(
        text.iter().any(|line| line.contains("—")),
        "an empty output says so: {text:?}"
    );
}

/// A review row in the inspector must name the work it is waiting on, the
/// same way the SESSIONS column does: one label helper, two painters.
#[test]
fn the_inspector_names_the_work_a_review_row_is_waiting_on() {
    let mut row = row("s5", SessionState::Review, 0);
    row.task = "deploy staging".to_string();
    let rows = inspector(Some(&row), &[], &[], 40, &[], None);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter()
            .any(|line| line.contains("◆ 待验收 · deploy staging")),
        "the inspector names the work: {text:?}"
    );
}

#[test]
fn the_inspector_lists_the_output_and_the_actions() {
    let row = row("s1", SessionState::Done, 1);
    let rows = inspector(Some(&row), &[], &["hello".to_string()], 40, &[], None);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(text.iter().any(|line| line.contains("hello")), "{text:?}");
    assert!(
        text.iter()
            .any(|line| line.contains(&aish_i18n::t("shell.board.act_revive"))),
        "{text:?}"
    );
    assert!(
        text.iter()
            .any(|line| line.contains(&aish_i18n::t("shell.board.act_delete"))),
        "a delete is always offered: {text:?}"
    );
}

#[test]
fn a_missing_agent_says_so_instead_of_drawing_nothing() {
    let rows = inspector(None, &[], &[], 40, &[], None);
    assert_eq!(
        rows[0].spans,
        vec![MdSpan::plain(aish_i18n::t("shell.board.no_agent_selected"))]
    );
}

#[test]
fn the_split_threshold_is_the_reference_value() {
    assert!(!split(SPLIT_MIN_WIDTH - 1));
    assert!(split(SPLIT_MIN_WIDTH));
    // The roster keeps its minimum and the inspector keeps its own.
    let width = SPLIT_MIN_WIDTH;
    assert!(roster_width(width) >= ROSTER_MIN_WIDTH);
    assert!(width - roster_width(width) >= DETAIL_MIN_WIDTH);
}

/// A listening worker can be stopped.
///
/// It has a process behind it and `x` is how a person ends a conversation
/// they no longer want. Without `Listening` in `active`, the hub refused
/// with "already ended" for a worker that was still running.
#[test]
fn a_listening_agent_can_be_stopped() {
    assert!(can_stop(SessionState::Listening));
    assert_eq!(
        stop_refusal(SessionState::Listening),
        "",
        "no refusal for a state that can be stopped"
    );
    // Not resumable: a worker is already there to talk to, so `r` would
    // start a second one beside it.
    assert!(!can_revive(SessionState::Listening));
}

#[test]
fn the_summary_counts_only_non_zero_states() {
    let snapshot = snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Running, 0),
        row("s3", SessionState::Idle, 0),
    ]);
    let hub = Hub::open(&snapshot, None);
    let summary = hub.summary(&snapshot);
    assert!(summary.contains("3 agents"), "{summary}");
    assert!(summary.contains("● 2 running"), "{summary}");
    assert!(!summary.contains("waiting"), "{summary}");
    assert!(!summary.contains("filter"), "{summary}");
}

/// An AGENDA row is named by its ticket id; the hub must land on the
/// agent working it, not on the first row.
#[test]
fn an_agenda_row_opens_the_agent_working_it() {
    let mut snapshot = snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Running, 0),
    ]);
    snapshot.agenda = vec![crate::state::AgendaItem {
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
    let hub = Hub::open(&snapshot, Some("tk-plan-abc"));
    assert_eq!(hub.selected.as_deref(), Some("s2"));
}

/// An unassigned agenda item has no agent: the hub opens on the first one
/// rather than inventing a row.
#[test]
fn an_unassigned_agenda_row_falls_back_to_the_first_agent() {
    let mut snapshot = snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Idle, 0),
    ]);
    snapshot.agenda = vec![crate::state::AgendaItem {
        id: "tk-plan-abc".to_string(),
        n: "③".to_string(),
        title: "verify".to_string(),
        session: String::new(),
        state: crate::state::AgendaState::Wait,
        dep: String::new(),
        dep_met: false,
        progress: None,
        priority: 0,
    }];
    let hub = Hub::open(&snapshot, Some("tk-plan-abc"));
    assert_eq!(hub.selected.as_deref(), Some("s1"));
}

#[test]
fn the_filter_narrows_the_summary_too() {
    let snapshot = snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Idle, 0),
    ]);
    let mut hub = Hub::open(&snapshot, None);
    hub.filter = "s2".to_string();
    let summary = hub.summary(&snapshot);
    assert!(summary.contains("1 agents"), "{summary}");
    assert!(summary.contains("filter: s2"), "{summary}");
}

/// The request is drawn as a speaker turn, not as assistant prose.
#[test]
fn a_request_is_drawn_under_a_speaker_label() {
    let blocks = vec![OutputBlock {
        kind: BlockKind::User,
        text: "rotate the staging token".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = output_rows(&blocks, 60, &[]);
    assert_eq!(rows.len(), 2, "a label row and the request: {rows:?}");
    assert_eq!(rows[0].kind, RowKind::User);
    assert_eq!(rows[0].text(), format!("{USER_LABEL} "));
    assert_eq!(rows[1].kind, RowKind::User);
    assert_eq!(rows[1].text(), "rotate the staging token");
}

/// A multi-line request keeps its line breaks.
#[test]
fn a_multi_line_request_keeps_its_breaks() {
    let blocks = vec![OutputBlock {
        kind: BlockKind::User,
        text: "first\nsecond\nthird".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = output_rows(&blocks, 60, &[]);
    let texts: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert_eq!(
        texts,
        vec![
            format!("{USER_LABEL} "),
            "first".to_string(),
            "second".to_string(),
            "third".to_string()
        ],
        "{texts:?}"
    );
}

/// A request is not typeset as markdown.
#[test]
fn a_request_is_not_rendered_as_markdown() {
    let blocks = vec![OutputBlock {
        kind: BlockKind::User,
        text: "*not emphasis* and `not code`".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = output_rows(&blocks, 60, &[]);
    let body = rows.last().expect("the request row");
    assert_eq!(body.text(), "*not emphasis* and `not code`");
    assert!(
        body.spans.iter().all(|span| span.style == MdStyle::Plain),
        "no span carries markdown emphasis: {:?}",
        body.spans
    );
}

/// A request and the answer to it read as opposite sides of a turn.
///
/// The reasoning is folded by default, so this unfolds it: the point is
/// that the two sides are told apart by kind, and a folded reasoning is
/// not the row this test is about.
#[test]
fn a_request_is_not_drawn_like_the_reasoning() {
    let thinking = OutputBlock {
        kind: BlockKind::Thinking,
        text: "because".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    };
    let blocks = vec![
        OutputBlock {
            kind: BlockKind::User,
            text: "why".to_string(),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        },
        thinking.clone(),
    ];
    let rows = output_rows(&blocks, 60, &[Hub::card_key(&thinking)]);
    let user = rows
        .iter()
        .find(|row| row.text().contains("why"))
        .expect("the request");
    let reasoning = rows
        .iter()
        .find(|row| row.text().contains("because"))
        .expect("the reasoning");
    assert_eq!(user.kind, RowKind::User);
    assert_eq!(reasoning.kind, RowKind::Thinking);
    assert_ne!(user.kind, reasoning.kind);
}

/// Reasoning folds to one named line that says how much it hides.
///
/// It used to keep the last six *source* lines. A model's reasoning is a
/// paragraph with almost no newlines, so six source lines cost nothing and
/// the whole paragraph was painted — wrapped to three or four screen rows
/// each, which is the transcript a reader scrolls past to reach the answer.
#[test]
fn reasoning_folds_to_one_named_line() {
    let thinking = OutputBlock {
        kind: BlockKind::Thinking,
        text: "a long paragraph of reasoning with no newlines in it at all".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    };
    let rows = output_rows(std::slice::from_ref(&thinking), 60, &[]);
    assert_eq!(rows.len(), 1, "one row, not one per source line: {rows:?}");
    let text = rows[0].text();
    assert!(
        text.contains(&aish_i18n::t("shell.board.output_thinking")),
        "{text}"
    );
    assert!(text.contains('1'), "the hidden size is counted: {text}");
    assert_eq!(
        rows[0].kind,
        RowKind::Dim,
        "a folded region is a label, not prose"
    );

    // Unfolded, the reasoning itself is back.
    let open = output_rows(
        std::slice::from_ref(&thinking),
        60,
        &[Hub::card_key(&thinking)],
    );
    assert!(
        open.iter().any(|row| row.text().contains("long paragraph")),
        "{open:?}"
    );
}

/// A folded reasoning region costs one screen row however long it is.
///
/// The defect this replaces: six source lines of a paragraph wrapped to
/// eighteen screen rows in a narrow dialog.
#[test]
fn a_folded_reasoning_region_costs_one_screen_row() {
    let long = "Now create file. Also need 2-3 subcommand names -- --help head -20 didn't show commands. Let me check the COMMANDS section separately?";
    let blocks: Vec<OutputBlock> = (0..6)
        .map(|n| OutputBlock {
            kind: BlockKind::Thinking,
            text: long.to_string(),
            tool: String::new(),
            ok: None,
            at: n,

            ..Default::default()
        })
        .collect();
    let rows = output_rows(&blocks, 60, &[]);
    let laid = lay_out(&rows, 60);
    assert_eq!(
        laid.len(),
        1,
        "six long source lines fold to one row, not eighteen: {laid:?}"
    );
}

/// Consecutive thinking blocks fold as one region.
///
/// The model's reasoning is one train of thought; unfolding half of it
/// would show a paragraph with no beginning.
#[test]
fn a_reasoning_region_folds_as_a_unit() {
    let blocks: Vec<OutputBlock> = (0..3)
        .map(|n| OutputBlock {
            kind: BlockKind::Thinking,
            text: format!("step {n}"),
            tool: String::new(),
            ok: None,
            at: n,

            ..Default::default()
        })
        .collect();
    let rows = output_rows(&blocks, 60, &[]);
    assert_eq!(rows.len(), 1, "one label for the whole region: {rows:?}");

    // Unfolding only the first block leaves the region folded: the label
    // says the region is hidden, and half a train of thought is not it.
    let half = output_rows(&blocks, 60, &[Hub::card_key(&blocks[0])]);
    assert_eq!(
        half.len(),
        1,
        "a partly unfolded region stays folded: {half:?}"
    );
}

/// A folded card shows two lines and counts the rest; `e` unfolds it.
#[test]
fn a_folded_tool_result_counts_its_hidden_lines_and_expands() {
    let long = (0..10).map(|n| format!("line {n}")).collect::<Vec<_>>();
    let block = OutputBlock {
        kind: BlockKind::ToolResult,
        text: long.join("\n"),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 7,

        ..Default::default()
    };
    let blocks = vec![block.clone()];
    // A result line is now `│   line 0` — the rail the PTY card draws, so
    // the fold test counts rail rows rather than bare ones.
    let rail = |line: &str| line.strip_prefix("│   ").is_some();
    let folded = output_rows(&blocks, 60, &[]);
    let folded_text: Vec<String> = folded.iter().map(InspectorRow::text).collect();
    assert_eq!(
        folded_text
            .iter()
            .filter(|line| rail(line) && line.contains("line "))
            .count(),
        RESULT_KEEP,
        "a folded card shows what the PTY card shows: {folded_text:?}"
    );
    assert_eq!(RESULT_KEEP, 2, "the PTY card collapses to two lines");
    // Ten stored lines, of which the card shows `RESULT_KEEP`.
    let hidden = 10 - RESULT_KEEP;
    assert!(
        folded_text
            .iter()
            .any(|line| line.contains(&hidden.to_string())
                && line.contains(&aish_i18n::t("shell.board.output_expand_hint"))),
        "the hidden lines are counted and the key is named: {folded_text:?}"
    );
    // The fold line is the PTY card's: rail, count, `───`, then the key.
    assert!(
        folded_text
            .iter()
            .any(|line| line.starts_with("│   ") && line.contains("───")),
        "the fold line carries the rule before the key: {folded_text:?}"
    );
    // Every card closes with the PTY card's completion row.
    assert!(
        folded_text
            .iter()
            .any(|line| line.starts_with("╰─ ") && line.contains("bash")),
        "the card closes with its status: {folded_text:?}"
    );
    let key = Hub::card_key(&block);
    let open = output_rows(&blocks, 60, &[key]);
    let open_text: Vec<String> = open.iter().map(InspectorRow::text).collect();
    assert_eq!(
        open_text
            .iter()
            .filter(|line| rail(line) && line.contains("line "))
            .count(),
        10,
        "an unfolded card shows every stored line: {open_text:?}"
    );
}

/// A one-line result cut by the 512-byte preview folds, and its expanded
/// note names the file that holds the complete output.
#[test]
fn a_truncated_one_line_result_folds_and_names_the_full_output() {
    let long = "x".repeat(120);
    let block = OutputBlock {
        kind: BlockKind::ToolResult,
        text: long.clone(),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 3,
        truncated: true,
        total_lines: Some(1),
        offload_paths: vec!["/tmp/out.txt".to_string()],
        ..Default::default()
    };
    let blocks = vec![block.clone()];
    let folded = output_rows(&blocks, 60, &[]);
    let folded_text: Vec<String> = folded.iter().map(InspectorRow::text).collect();
    assert!(
        folded_text.iter().any(|line| {
            line.contains(&aish_i18n::t("shell.board.output_truncated"))
                && line.contains(&aish_i18n::t("shell.board.output_expand_hint"))
        }),
        "the cut line folds instead of vanishing: {folded_text:?}"
    );

    let open = output_rows(&blocks, 60, &[Hub::card_key(&block)]);
    let open_text: String = open.iter().map(InspectorRow::text).collect();
    assert!(
        open_text.contains(&aish_i18n::t("shell.board.output_truncated")),
        "the expanded card says the result is cut: {open_text:?}"
    );
    assert!(
        open_text.contains("/tmp/out.txt"),
        "the complete output is reachable: {open_text:?}"
    );
    assert!(
        open_text.matches('x').count() >= long.len(),
        "the stored head is wrapped, not clipped: {open_text:?}"
    );
}

/// A short result keeps its stored line count even when the producer's
/// raw total includes wrapper lines.
#[test]
fn a_short_result_does_not_fold_on_an_inflated_raw_total() {
    let block = OutputBlock {
        kind: BlockKind::ToolResult,
        text: "SHORT_OK".to_string(),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 5,
        truncated: false,
        total_lines: Some(5),
        offload_paths: Vec::new(),
        ..Default::default()
    };
    let folded = output_rows(&[block], 60, &[]);
    let folded_text: Vec<String> = folded.iter().map(InspectorRow::text).collect();
    assert!(
        !folded_text.iter().any(|line| {
            line.contains(&aish_i18n::t("shell.board.output_hidden_lines"))
                || line.contains(&aish_i18n::t("shell.board.output_truncated"))
        }),
        "a one-line result must not claim hidden lines: {folded_text:?}"
    );
    assert!(folded_text.iter().any(|line| line.contains("SHORT_OK")));
}

/// A preview-only head still reports how many raw lines the result had.
#[test]
fn a_truncated_multi_line_result_counts_the_raw_lines() {
    let text = (0..24)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let block = OutputBlock {
        kind: BlockKind::ToolResult,
        text,
        tool: "bash".to_string(),
        ok: Some(true),
        at: 4,
        truncated: true,
        total_lines: Some(100),
        offload_paths: Vec::new(),
        ..Default::default()
    };
    let folded = output_rows(&[block], 60, &[]);
    let folded_text: Vec<String> = folded.iter().map(InspectorRow::text).collect();
    assert!(
        folded_text.iter().any(|line| {
            line.contains(&aish_i18n::t("shell.board.output_truncated")) && line.contains("98")
        }),
        "the fold line counts the raw lines, not just the stored head: {folded_text:?}"
    );
}

/// Expansion survives the ring dropping its oldest block.
#[test]
fn expansion_survives_the_ring_dropping_its_oldest_block() {
    let first = OutputBlock {
        kind: BlockKind::ToolResult,
        text: "first".to_string(),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 1,

        ..Default::default()
    };
    let second = OutputBlock {
        kind: BlockKind::ToolResult,
        text: "second".to_string(),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 2,

        ..Default::default()
    };
    let mut hub = Hub::default();
    hub.toggle_expanded(&[first.clone(), second.clone()]);
    assert!(hub.is_expanded(&first) && hub.is_expanded(&second));
    let after = [second.clone()];
    assert!(
        hub.is_expanded(&after[0]),
        "the surviving card is still unfolded"
    );
}

/// `e` folds everything again once every card is open.
#[test]
fn toggling_twice_folds_the_cards_again() {
    let block = OutputBlock {
        kind: BlockKind::ToolResult,
        text: "output".to_string(),
        tool: "bash".to_string(),
        ok: Some(true),
        at: 0,

        ..Default::default()
    };
    let blocks = vec![block.clone()];
    let mut hub = Hub::default();
    hub.toggle_expanded(&blocks);
    assert!(hub.is_expanded(&block));
    hub.toggle_expanded(&blocks);
    assert!(!hub.is_expanded(&block), "the second press folds it");
}

/// A transcript with no tool result has nothing for `e` to do.
#[test]
fn toggling_with_no_tool_result_changes_nothing() {
    let mut hub = Hub::default();
    hub.toggle_expanded(&[OutputBlock {
        kind: BlockKind::Text,
        text: "prose".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }]);
    assert!(hub.expanded.is_empty());
}

/// The dialog is the transcript without the metadata sections.
#[test]
fn the_dialog_keeps_the_transcript_and_drops_the_sections() {
    let row = row("s1", SessionState::Running, 2);
    let blocks = vec![OutputBlock {
        kind: BlockKind::User,
        text: "rotate the token".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = dialog(Some(&row), &blocks, &[], 60, &[]);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter().any(|line| line.contains("rotate the token")),
        "{text:?}"
    );
    for heading in [
        aish_i18n::t("shell.board.sec_task"),
        aish_i18n::t("shell.board.sec_current"),
        aish_i18n::t("shell.board.sec_tools"),
        aish_i18n::t("shell.board.sec_actions"),
    ] {
        assert!(
            !text.iter().any(|line| line == &heading),
            "drops {heading:?}: {text:?}"
        );
    }
}

/// The dialog names the agent's *state*, which the frame title cannot.
///
/// The id moved to the title: repeating it in the body spent a row on what
/// the border already says. What the body must carry is the state and the
/// context depth, because those change while the id does not.
#[test]
fn the_dialog_names_the_state_the_title_cannot() {
    let row = row("s1", SessionState::Running, 0);
    let rows = dialog(Some(&row), &[], &[], 60, &[]);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter().any(|line| line.contains(&row.state_label())),
        "the state is in the body: {text:?}"
    );
    assert!(
        !text.iter().any(|line| line.contains("s1")),
        "the id is the title's job: {text:?}"
    );
}

/// An empty conversation says how to start one, not `—`.
///
/// A bare dash reads as a rendering failure; a person in a dialog wants to
/// know what to do next.
#[test]
fn an_empty_dialog_says_how_to_start_one() {
    let row = row("s1", SessionState::Running, 0);
    let rows = dialog(Some(&row), &[], &[], 60, &[]);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter()
            .any(|line| line == &aish_i18n::t("shell.board.dialog_empty")),
        "{text:?}"
    );
    assert!(
        !text.iter().any(|line| line == "—"),
        "no bare dash: {text:?}"
    );
}

/// A conversation with content is not replaced by the empty hint.
#[test]
fn a_dialog_with_content_shows_it() {
    let row = row("s1", SessionState::Running, 0);
    let blocks = vec![OutputBlock {
        kind: BlockKind::User,
        text: "rotate the token".to_string(),
        tool: String::new(),
        ok: None,
        at: 0,

        ..Default::default()
    }];
    let rows = dialog(Some(&row), &blocks, &[], 60, &[]);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(
        text.iter().any(|line| line.contains("rotate the token")),
        "{text:?}"
    );
    assert!(
        !text
            .iter()
            .any(|line| line == &aish_i18n::t("shell.board.dialog_empty")),
        "the hint is for an empty conversation: {text:?}"
    );
}

/// A dialog with no agent says so instead of drawing an empty frame.
#[test]
fn a_dialog_with_no_agent_says_so() {
    let rows = dialog(None, &[], &[], 60, &[]);
    assert_eq!(
        rows[0].text(),
        aish_i18n::t("shell.board.no_agent_selected")
    );
}

/// The dialog is wider than the split inspector's column.
#[test]
fn the_dialog_uses_the_whole_screen_width() {
    for width in [100u16, 120, 140] {
        assert!(split(width), "{width} columns is a split layout");
        assert!(
            dialog_text_width(width) > inspector_text_width(width),
            "{width}: dialog {} vs inspector {}",
            dialog_text_width(width),
            inspector_text_width(width)
        );
    }
    for width in [60u16, 80] {
        assert!(!split(width), "{width} columns is a single column");
        assert_eq!(dialog_text_width(width), inspector_text_width(width));
    }
}

/// A pre-block worker's plain lines reach the dialog too.
#[test]
fn the_dialog_falls_back_to_plain_output() {
    let row = row("s1", SessionState::Done, 0);
    let rows = dialog(Some(&row), &[], &["plain line".to_string()], 60, &[]);
    let text: Vec<String> = rows.iter().map(InspectorRow::text).collect();
    assert!(text.iter().any(|line| line == "plain line"), "{text:?}");
}

/// A summary that does not fit is shortened, never dropped.
#[test]
fn a_summary_that_does_not_fit_is_shortened_not_dropped() {
    let snapshot = snapshot(vec![
        row("s1", SessionState::Running, 0),
        row("s2", SessionState::Running, 0),
        row("s3", SessionState::Answer, 0),
    ]);
    let hub = Hub::open(&snapshot, None);
    let full = hub.summary(&snapshot);
    assert!(display_width(&full) > 10, "{full:?}");
    let tight = hub.summary_fitting(&snapshot, 10);
    assert!(!tight.is_empty(), "a narrow frame still gets a summary");
    assert!(display_width(&tight) <= 10, "{tight:?} must fit the budget");
    assert!(tight.contains('3'), "{tight:?}");
    assert!(tight.contains("●2"), "{tight:?}");
    assert!(tight.contains("◆1"), "{tight:?}");
}

/// A budget that fits the long form returns it unchanged.
#[test]
fn a_summary_that_fits_is_left_alone() {
    let snapshot = snapshot(vec![row("s1", SessionState::Running, 0)]);
    let hub = Hub::open(&snapshot, None);
    assert_eq!(hub.summary_fitting(&snapshot, 200), hub.summary(&snapshot));
}

/// A zero budget yields the terse form rather than panicking.
#[test]
fn a_zero_budget_yields_the_terse_form() {
    let snapshot = snapshot(vec![row("s1", SessionState::Running, 0)]);
    let hub = Hub::open(&snapshot, None);
    assert!(!hub.summary_fitting(&snapshot, 0).is_empty());
}
