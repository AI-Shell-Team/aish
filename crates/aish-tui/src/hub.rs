//! The Agent Hub: a full-screen roster of agents, with an inspector and a
//! full-screen detail screen.
//!
//! `docs/agent-hub-reference.md` describes the surface this module implements:
//! one place that answers "who exists, what are they doing, and what did they
//! leave behind". The console's SIDE stack answers the same questions in a
//! fixed grid; the hub is the same data with room to read it, so every roster
//! row is derived from [`Snapshot`] and the shell is asked for nothing the
//! board does not already show.
//!
//! Three rules, each of which is a bug this module exists to prevent:
//!
//! 1. **The roster is a projection, never a second registry.** Entries are
//!    `Snapshot::sessions` in order; the hub owns only the cursor, the filter
//!    and the screen mode. A row the shell stops reporting disappears here on
//!    the next frame.
//! 2. **The cursor is an id, not an index.** A 500 ms refresh can reorder the
//!    roster (a session starts running, another finishes); an index would walk
//!    the cursor onto an unrelated agent. A vanished id falls to its old slot,
//!    then to the next row, exactly like SIDE's anchor.
//! 3. **Missing data is drawn as missing.** The reference's `usage —` rule: a
//!    session with no context reading says so instead of showing `0%`.
//!
//! The screens are `Roster` (the split view) and `Detail` (one agent, full
//! screen). `Esc` walks back one screen at a time and never loses the
//! selection: the cursor is the same field on both, so returning from the
//! detail lands on the agent it was opened from.
//!
//! Layout is a pure function of [`Hub`] + [`Snapshot`] + size, so the golden
//! tests assert cell rows without a terminal.

use crate::state::{SessionRow, SessionState, Snapshot, ToolCallRow};
use aish_core::{BlockKind, OutputBlock};
use aish_md_render::{MdLine, MdSpan, MdStyle};

/// Below this width the hub draws one column and `Tab` swaps the inspector in.
///
/// The reference's `SPLIT_MIN_WIDTH`: a 96-column terminal is the narrowest
/// one where a 34-column roster and a 30-column inspector both stay readable.
pub const SPLIT_MIN_WIDTH: u16 = 96;

/// Below this width or [`MIN_HEIGHT`] the hub only prints [`TOO_SMALL`].
pub const MIN_WIDTH: u16 = 40;
/// Below this height the hub only prints [`TOO_SMALL`].
pub const MIN_HEIGHT: u16 = 12;

/// The fallback line, shown when the terminal is below [`MIN_WIDTH`] ×
/// [`MIN_HEIGHT`].
pub const TOO_SMALL: &str = "aish agent hub needs 40×12";

/// Roster share of the body width, in percent.
const ROSTER_SHARE: u16 = 55;
/// Smallest width the roster column keeps in split mode.
const ROSTER_MIN_WIDTH: u16 = 34;
/// Smallest width the inspector column keeps in split mode.
const DETAIL_MIN_WIDTH: u16 = 30;
/// Rows one roster entry may own: identity, then its tool list.
const ENTRY_ROWS: u16 = 2;
/// `PgUp` / `PgDn` step, in entries.
const PAGE: usize = 10;
/// How many tool calls the inspector lists.
const TOOL_TAIL: usize = 8;
/// How many output lines the inspector keeps.
pub const OUTPUT_TAIL: usize = 40;

/// One roster entry, as the inspector sees it.
///
/// A borrowed view rather than a copy: the roster is rebuilt every frame from
/// the snapshot, and copying tool vectors per frame would allocate for rows
/// nobody is looking at.
pub type Entry<'a> = &'a SessionRow;

/// Which screen the hub is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HubScreen {
    /// The roster, with the inspector beside it on a wide terminal.
    #[default]
    Roster,
    /// One agent, full screen.
    Detail,
}

/// The Agent Hub's own state: the cursor, the filter and the screen mode.
/// Everything else is read from the snapshot.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hub {
    /// The selected agent's id (a session label), the only cursor anchor.
    pub selected: Option<String>,
    /// The slot the cursor occupied in the previous frame, so a vanished row
    /// can hand the cursor to the row that took its slot.
    pub lost: Option<usize>,
    /// Which screen is painted.
    pub screen: HubScreen,
    /// Narrow screens: the inspector is the visible column (`Tab` swaps).
    ///
    /// Ignored in split mode, where both columns are always drawn; the flag is
    /// kept so a resize does not lose the user's place.
    pub narrow_detail: bool,
    /// Case-insensitive substring filter over id, backend and task.
    pub filter: String,
    /// `/` was pressed: printable keys edit [`Hub::filter`] instead of acting.
    pub filtering: bool,
    /// Recent worker output for [`Hub::output_id`], newest last.
    pub output: Vec<String>,
    /// Structured transcript for [`Hub::output_id`], newest last.
    ///
    /// The rich twin of [`Hub::output`]: thinking, tool cards, markdown prose.
    /// Empty when the worker predates the block channel, in which case the
    /// inspector falls back to `output`.
    pub blocks: Vec<OutputBlock>,
    /// The agent [`Hub::output`] belongs to.
    pub output_id: Option<String>,
    /// An armed stop: `x` again cancels this agent's turn.
    pub confirm_stop: Option<String>,
    /// An armed hard delete: `d` again removes this agent for good.
    ///
    /// Kept apart from [`Hub::confirm_stop`] on purpose: `x` is answered by a
    /// resume, `d` is not, so one confirmation must never satisfy the other.
    pub confirm_delete: Option<String>,
    /// Inspector / detail scroll, in rows.
    pub scroll: u16,
}

impl Hub {
    /// Open the hub on `selected` (when the caller knows which row it came
    /// from) or on the first agent.
    ///
    /// SIDE's rows come in two id spaces: a SESSIONS row is named by its
    /// minted label (`s1`), an AGENDA row by its ticket id. Both must land on
    /// the agent that owns them, so an agenda id is resolved through the
    /// item's session column before the roster is searched — otherwise
    /// "select an agenda item, open the hub" would silently open the first
    /// agent instead.
    pub fn open(snapshot: &Snapshot, selected: Option<&str>) -> Self {
        let mut hub = Hub::default();
        let wanted = selected.map(|id| {
            snapshot
                .agenda
                .iter()
                .find(|item| item.id == id)
                .map(|item| item.session.as_str())
                .filter(|session| !session.is_empty())
                .unwrap_or(id)
        });
        hub.selected = wanted
            .filter(|id| snapshot.sessions.iter().any(|row| row.id == *id))
            .map(str::to_string);
        hub.reanchor(snapshot);
        hub
    }

    /// The agents the filter admits, in snapshot order.
    pub fn entries<'a>(&self, snapshot: &'a Snapshot) -> Vec<Entry<'a>> {
        snapshot
            .sessions
            .iter()
            .filter(|row| matches(row, &self.filter))
            .collect()
    }

    /// The selected agent, when it is still on the roster.
    pub fn selected<'a>(&self, snapshot: &'a Snapshot) -> Option<Entry<'a>> {
        let id = self.selected.as_ref()?;
        self.entries(snapshot).into_iter().find(|row| &row.id == id)
    }

    /// The cursor's index in the filtered roster.
    pub fn selected_index(&self, snapshot: &Snapshot) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.entries(snapshot).iter().position(|row| &row.id == id)
    }

    /// Re-anchor the cursor: a surviving id stays; a vanished one takes the row
    /// that slid into its slot, then the next row, then the last one.
    ///
    /// Called after every snapshot and every filter change, so a key always
    /// acts on a row that is actually on screen.
    pub fn reanchor(&mut self, snapshot: &Snapshot) {
        let entries = self.entries(snapshot);
        if entries.is_empty() {
            self.selected = None;
            self.lost = None;
            self.confirm_stop = None;
            self.confirm_delete = None;
            // A detail screen for an agent that no longer exists has nothing
            // to show: fall back to the roster rather than an empty screen.
            self.screen = HubScreen::Roster;
            return;
        }
        if let Some(index) = self
            .selected
            .as_ref()
            .and_then(|id| entries.iter().position(|row| &row.id == id))
        {
            // The id survived: remember the slot it occupies, so a *future*
            // frame that loses it can hand the cursor to the row that took
            // that slot instead of snapping to the top.
            self.lost = Some(index);
            return;
        }
        let at = self
            .lost
            .map(|index| index.min(entries.len() - 1))
            .unwrap_or(0);
        self.selected = Some(entries[at].id.clone());
        self.lost = None;
        // An armed action names a row: a different row must not inherit it.
        self.confirm_stop = None;
        self.confirm_delete = None;
        self.scroll = 0;
    }

    /// Move the cursor by `delta` entries, clamped to the roster.
    pub fn step(&mut self, snapshot: &Snapshot, delta: isize) {
        let entries = self.entries(snapshot);
        if entries.is_empty() {
            self.selected = None;
            return;
        }
        let current = self.selected_index(snapshot).unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, entries.len() as isize - 1) as usize;
        self.select(snapshot, next);
    }

    /// Jump to the first / last entry.
    pub fn jump(&mut self, snapshot: &Snapshot, end: bool) {
        let entries = self.entries(snapshot);
        if entries.is_empty() {
            return;
        }
        let at = if end { entries.len() - 1 } else { 0 };
        self.select(snapshot, at);
    }

    /// Select the entry at `index` in the filtered roster.
    fn select(&mut self, snapshot: &Snapshot, index: usize) {
        let entries = self.entries(snapshot);
        let Some(row) = entries.get(index) else {
            return;
        };
        if self.selected.as_deref() != Some(row.id.as_str()) {
            // A new row is a new action target: an armed `x` must not travel
            // with the cursor, and neither does the previous agent's output.
            self.confirm_stop = None;
            self.confirm_delete = None;
            self.output.clear();
            self.output_id = None;
            self.scroll = 0;
        }
        self.selected = Some(row.id.clone());
        self.lost = Some(index);
    }

    /// Append one typed character to the filter.
    pub fn filter_push(&mut self, ch: char, snapshot: &Snapshot) {
        self.filter.push(ch);
        self.reanchor(snapshot);
    }

    /// Drop the last character of the filter.
    pub fn filter_backspace(&mut self, snapshot: &Snapshot) {
        self.filter.pop();
        self.reanchor(snapshot);
    }

    /// Clear the filter and leave filter mode.
    pub fn filter_clear(&mut self, snapshot: &Snapshot) {
        self.filtering = false;
        if !self.filter.is_empty() {
            self.filter.clear();
            self.reanchor(snapshot);
        }
    }

    /// The header's summary: how many agents, and how many are working.
    pub fn summary(&self, snapshot: &Snapshot) -> String {
        let entries = self.entries(snapshot);
        let running = entries
            .iter()
            .filter(|row| row.state == SessionState::Running)
            .count();
        let waiting = entries
            .iter()
            .filter(|row| row.state.needs_person())
            .count();
        let mut parts = vec![format!("{} agents", entries.len())];
        if running > 0 {
            parts.push(format!("● {running} running"));
        }
        if waiting > 0 {
            parts.push(format!("◆ {waiting} waiting"));
        }
        if !self.filter.is_empty() {
            parts.push(format!("filter: {}", self.filter));
        }
        parts.join(" · ")
    }
}

/// Whether `row` passes the filter: case-insensitive substring over the three
/// columns a person can recognise an agent by.
fn matches(row: &SessionRow, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    [row.id.as_str(), row.backend.as_str(), row.task.as_str()]
        .iter()
        .any(|field| field.to_lowercase().contains(&needle))
}

/// One entry's row height: identity, plus a tool row when it has calls.
pub fn entry_rows(row: &SessionRow) -> u16 {
    if row.tools.is_empty() {
        1
    } else {
        ENTRY_ROWS
    }
}

/// A window over the roster, chosen by accumulated height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pick {
    /// First visible entry.
    pub start: usize,
    /// How many entries are visible.
    pub shown: usize,
    /// Entries hidden above the window.
    pub before: usize,
    /// Entries hidden below the window.
    pub after: usize,
}

/// Choose the visible slice around `selected`, never splitting an entry.
///
/// The window grows from the selection outwards (down first, so the cursor
/// keeps the rows after it), then shrinks until the slice plus its two `… N
/// more` markers fit the budget. The markers cost a row each, which is why
/// this cannot be a plain `skip`/`take`.
pub fn window(needs: &[u16], budget: usize, selected: Option<usize>) -> Pick {
    let total = needs.len();
    let height = |range: std::ops::Range<usize>| -> usize {
        range
            .filter_map(|index| needs.get(index))
            .map(|rows| usize::from(*rows))
            .sum()
    };
    if total == 0 || budget == 0 {
        return Pick {
            start: 0,
            shown: 0,
            before: 0,
            after: total,
        };
    }
    let selected = selected.unwrap_or(0).min(total - 1);
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = height(start..end);
    while end < total && used + usize::from(needs[end]) <= budget {
        used += usize::from(needs[end]);
        end += 1;
    }
    while start > 0 && used + usize::from(needs[start - 1]) <= budget {
        used += usize::from(needs[start - 1]);
        start -= 1;
    }
    loop {
        let before = start;
        let after = total - end;
        let used = height(start..end);
        let markers = usize::from(before > 0) + usize::from(after > 0);
        if used + markers <= budget {
            break;
        }
        if end > selected + 1 {
            end -= 1;
        } else if start < selected {
            start += 1;
        } else {
            break;
        }
    }
    Pick {
        start,
        shown: end - start,
        before: start,
        after: total - end,
    }
}

/// The lifecycle glyph for a roster row (§2.1: `✓ ▶ ○ ✗`).
pub fn state_glyph(state: SessionState) -> char {
    match state {
        SessionState::Running => '▶',
        // Every "a person is needed" state shares one glyph: the roster's left
        // column is about who to look at, and the label beside it says which
        // act each one wants.
        SessionState::Waiting | SessionState::Answer | SessionState::Review => '◆',
        SessionState::Idle => '○',
        SessionState::Done => '✓',
        SessionState::Failed => '✗',
    }
}

/// Whether `r` can revive this agent.
///
/// Mirrors `aish_supervisor::hub::SessionLifecycle::can_resume`: a running turn
/// is already happening and a waiting one is parked on a question that a silent
/// restart would throw away. The hub refuses locally so the reason is shown
/// without a round trip.
pub fn can_revive(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Idle | SessionState::Done | SessionState::Failed
    )
}

/// Whether `x` can stop this agent.
pub fn can_stop(state: SessionState) -> bool {
    state.active()
}

/// What a delete asks, in the words the confirmation row shows.
///
/// A stop's line and a resume can undo it; this one has to say the session is
/// gone for good, because that is the only difference the person is being asked
/// to weigh. Every lifecycle can be deleted — a running turn is cancelled
/// first — so there is no `can_delete` to check.
pub fn delete_question(id: &str) -> String {
    crate::text::confirm_delete(id)
}

/// Why `r` is refused, for the line the hub writes back.
pub fn revive_refusal(state: SessionState) -> &'static str {
    match state {
        SessionState::Running => "正在运行，无需恢复",
        SessionState::Waiting => "正等你审批，恢复会撤掉这次审批",
        SessionState::Answer => "正等你回答，恢复会丢掉这个问题",
        SessionState::Review => "已完成待验收，恢复会撤掉这张结果卡",
        _ => "",
    }
}

/// Why `x` is refused.
pub fn stop_refusal(state: SessionState) -> &'static str {
    if state.active() {
        ""
    } else {
        "已结束，无需停止"
    }
}

/// One inspector row: neutral styled spans, already classified for tone.
///
/// The spans are [`aish_md_render::MdSpan`], the same vocabulary the markdown
/// renderer emits, so a paragraph's inline emphasis survives into the panel
/// without a second style enum. Row-level tone stays in [`RowKind`]: a span
/// says *what it is* (`bold`, a code quote), the kind says *how the row is
/// coloured* (a tool call is accent, a failure is error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorRow {
    /// The styled runs to paint, wrapped to the column budget by [`lay_out`].
    pub spans: Vec<MdSpan>,
    /// How the row is emphasised.
    pub kind: RowKind,
    /// Left indent, in cells.
    pub indent: u16,
}

/// How one inspector row is emphasised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A section heading (`Task`, `Usage`, …).
    Heading,
    /// A body value.
    Body,
    /// A de-emphasised value (a timestamp, a missing reading).
    Dim,
    /// A blank separator row.
    Blank,
    /// The model's reasoning, drawn dim.
    Thinking,
    /// A tool call opener, drawn in the accent colour.
    Tool,
    /// A tool result; `Ok`/`Error` by the call's outcome, `Dim` when unknown.
    ToolResult { ok: Option<bool> },
    /// A code line from a fenced block, drawn coral.
    Code,
}

impl InspectorRow {
    fn heading(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Heading,
            indent: 0,
        }
    }

    fn body(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Body,
            indent: 2,
        }
    }

    fn dim(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Dim,
            indent: 2,
        }
    }

    fn blank() -> Self {
        Self {
            spans: Vec::new(),
            kind: RowKind::Blank,
            indent: 0,
        }
    }

    /// A row of already-styled spans.
    fn styled(spans: Vec<MdSpan>, kind: RowKind, indent: u16) -> Self {
        Self {
            spans,
            kind,
            indent,
        }
    }

    /// The row's visible text, indent excluded.
    ///
    /// The painter reads [`InspectorRow::spans`]; tests and anything that only
    /// cares what a row says read this.
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// The inspector's sections, top to bottom (§2.2).
///
/// `blocks` is the structured transcript for this agent (thinking, tool calls,
/// results, markdown prose, status lines), newest last; `output` is the plain
/// line ring that predates it. The two exist because a worker may predate the
/// block channel: when `blocks` is empty the section falls back to the old
/// every-line-dim rendering, so an old daemon's output reads exactly as it did
/// before. `text_width` is the column the OUTPUT section will be wrapped to, so
/// markdown prose can be rendered at the right measure instead of a fixed one.
///
/// Both come from the shell, not the snapshot, which is why they are
/// parameters.
pub fn inspector(
    row: Option<&SessionRow>,
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
) -> Vec<InspectorRow> {
    let Some(row) = row else {
        return vec![
            InspectorRow::heading(aish_i18n::t("shell.board.no_agent_selected")),
            InspectorRow::dim(aish_i18n::t("shell.board.pick_agent")),
        ];
    };
    let mut rows = vec![
        InspectorRow::heading(format!("{} · {}", row.id, label_backend(row))),
        // The row's own label, so the inspector names the same work the
        // SESSIONS column does — a `◆ 待验收` here would otherwise be the one
        // place the person cannot see what is waiting for them.
        InspectorRow::body(format!(
            "{} · {}{}",
            row.state_label(),
            ctx_text(row),
            idle_text(row)
        )),
    ];

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t("shell.board.sec_task")));
    rows.push(InspectorRow::body(if row.task.is_empty() {
        "—".to_string()
    } else {
        row.task.clone()
    }));

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_current",
    )));
    rows.push(InspectorRow::body(current_text(row)));

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t("shell.board.sec_tools")));
    // A session restored from the store has no live tool ring, but its
    // transcript still names every call: an empty `Tools` directly above a full
    // `Output` reads as a bug. The calls come from the same blocks the section
    // below paints, so the two can never disagree.
    let restored: Vec<&OutputBlock> = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::ToolCall)
        .collect();
    if row.tools.is_empty() && !restored.is_empty() {
        let start = restored.len().saturating_sub(TOOL_TAIL);
        for call in &restored[start..] {
            rows.push(InspectorRow::body(format!(
                "• {} {}",
                call.tool,
                crate::view::clock_at_secs(call.at)
            )));
        }
    } else if row.tools.is_empty() {
        rows.push(InspectorRow::dim("—"));
    } else {
        let recent: Vec<&ToolCallRow> = row.tools.iter().rev().take(TOOL_TAIL).rev().collect();
        for call in recent {
            rows.push(InspectorRow::body(tool_text(call)));
        }
    }

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_output",
    )));
    if blocks.is_empty() && output.is_empty() {
        rows.push(InspectorRow::dim("—"));
    } else if blocks.is_empty() {
        // Pre-block worker: the old rendering, one dim line each.
        for line in output {
            rows.push(InspectorRow::dim(line.clone()));
        }
    } else {
        rows.extend(output_rows(blocks, text_width));
    }

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_actions",
    )));
    rows.push(InspectorRow::dim(action_hints(row.state)));

    rows
}

/// A translated line with its `{n}` count substituted.
fn t_count(key: &str, value: usize) -> String {
    let mut args = std::collections::HashMap::new();
    args.insert("n".to_string(), value.to_string());
    aish_i18n::t_with_args(key, &args)
}

/// How many trailing thinking lines survive before the rest collapse into a
/// `… N earlier` marker.
const THINKING_KEEP: usize = 6;
/// How many result lines a tool card shows before its own `… N more lines`.
const RESULT_KEEP: usize = 3;
/// Most recent tool cards the transcript paints in full.
const TOOL_KEEP: usize = 8;
/// Wrapped rows a status line may take: it is a note, not a paragraph.
const STATUS_ROWS: usize = 1;
/// Indent of a tool card's result lines, and of rendered prose.
const OUTPUT_INDENT: u16 = 2;

/// The OUTPUT section's rows, one per structured block.
///
/// Consecutive thinking blocks are one region, not one block each: the model
/// streams reasoning in many small deltas, so the "last N lines" budget has to
/// span the whole run rather than be spent per delta.
fn output_rows(blocks: &[OutputBlock], text_width: u16) -> Vec<InspectorRow> {
    let mut rows = Vec::new();
    let width = usize::from(text_width.saturating_sub(OUTPUT_INDENT).max(4));
    let mut thinking: Vec<String> = Vec::new();
    let flush_thinking = |rows: &mut Vec<InspectorRow>, thinking: &mut Vec<String>| {
        if thinking.is_empty() {
            return;
        }
        let visible = thinking.len();
        let start = visible.saturating_sub(THINKING_KEEP);
        if start > 0 {
            rows.push(InspectorRow::styled(
                vec![MdSpan::plain(t_count("shell.board.output_earlier", start))],
                RowKind::Dim,
                OUTPUT_INDENT,
            ));
        }
        for line in thinking.drain(start..) {
            rows.push(InspectorRow::styled(
                vec![MdSpan::plain(line)],
                RowKind::Thinking,
                OUTPUT_INDENT,
            ));
        }
        thinking.clear();
    };

    // Older tool cards collapse into one counted row. A thirteen-call turn
    // costs about eighty rows painted, which is a page and a half for a panel
    // a person watches while the worker runs; what they read is the last few
    // steps. The count keeps the rest traceable, and the LOG page still holds
    // one line per event for the full history.
    let calls: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.kind == BlockKind::ToolCall)
        .map(|(index, _)| index)
        .collect();
    let collapsed_upto = if calls.len() > TOOL_KEEP {
        calls[calls.len() - TOOL_KEEP]
    } else {
        0
    };
    let mut summary: Option<InspectorRow> = None;
    if collapsed_upto > 0 {
        let mut names: Vec<(&str, usize)> = Vec::new();
        for block in blocks.iter().take(collapsed_upto) {
            if block.kind != BlockKind::ToolCall {
                continue;
            }
            match names.iter_mut().find(|(name, _)| *name == block.tool) {
                Some((_, count)) => *count += 1,
                None => names.push((block.tool.as_str(), 1)),
            }
        }
        let tools = names
            .iter()
            .map(|(name, count)| format!("{name} ×{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        let hidden: usize = names.iter().map(|(_, count)| count).sum();
        let mut args = std::collections::HashMap::new();
        args.insert("n".to_string(), hidden.to_string());
        args.insert("tools".to_string(), tools);
        summary = Some(InspectorRow::styled(
            vec![MdSpan::plain(aish_i18n::t_with_args(
                "shell.board.output_steps_hidden",
                &args,
            ))],
            RowKind::Dim,
            OUTPUT_INDENT,
        ));
    }
    let mut summarised = false;

    for (index, block) in blocks.iter().enumerate() {
        if index < collapsed_upto
            && matches!(block.kind, BlockKind::ToolCall | BlockKind::ToolResult)
        {
            if !summarised {
                if let Some(row) = summary.take() {
                    rows.push(row);
                }
                summarised = true;
            }
            continue;
        }
        if block.kind != BlockKind::Thinking {
            flush_thinking(&mut rows, &mut thinking);
        }
        match block.kind {
            BlockKind::Thinking => {
                for line in block.text.lines() {
                    thinking.push(line.to_string());
                }
            }
            BlockKind::ToolCall => {
                let head = if block.tool.is_empty() {
                    format!("→ {}", block.text)
                } else if block.text.is_empty() {
                    format!("→ {}", block.tool)
                } else {
                    format!("→ {} · {}", block.tool, block.text)
                };
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(elide_middle(&head, width))],
                    RowKind::Tool,
                    OUTPUT_INDENT,
                ));
            }
            BlockKind::ToolResult => {
                let lines: Vec<&str> = block.text.lines().collect();
                let shown = lines.len().min(RESULT_KEEP);
                for line in &lines[..shown] {
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(elide_cells(line, width, 1))],
                        RowKind::ToolResult { ok: block.ok },
                        OUTPUT_INDENT,
                    ));
                }
                let hidden = lines.len().saturating_sub(shown);
                if hidden > 0 {
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(t_count(
                            "shell.board.output_more_lines",
                            hidden,
                        ))],
                        RowKind::Dim,
                        OUTPUT_INDENT,
                    ));
                }
            }
            BlockKind::Text => {
                for line in aish_md_render::render_blocks(&block.text, width) {
                    // A markdown blank line is a separator, not content: it
                    // must not draw a stray indent on an empty row.
                    if line.spans.iter().all(|span| span.text.trim().is_empty()) {
                        if !rows.last().is_some_and(|row| row.kind == RowKind::Blank) {
                            rows.push(InspectorRow::blank());
                        }
                        continue;
                    }
                    let kind = md_row_kind(&line);
                    let indent = OUTPUT_INDENT.saturating_add(line.indent);
                    rows.push(InspectorRow::styled(line.spans, kind, indent));
                }
            }
            BlockKind::Status => {
                rows.push(InspectorRow::dim(elide_cells(
                    &block.text,
                    width,
                    STATUS_ROWS,
                )));
            }
        }
    }
    flush_thinking(&mut rows, &mut thinking);
    rows
}

/// `text` cut to at most `rows` wrapped rows of `budget` cells.
///
/// A status line is a note the panel carries, not a paragraph: the full text is
/// in the LOG page and the offload file.
fn elide_cells(text: &str, budget: usize, rows: usize) -> String {
    let allow = budget.saturating_mul(rows.max(1));
    if text.chars().count() <= allow && display_width(text) <= allow {
        return text.to_string();
    }
    let mut out = take_cells(text, allow.saturating_sub(1));
    out.push('…');
    out
}

/// `text` fitted onto one row of `budget` cells, keeping both ends.
///
/// A command's meaning is split: `ssh -o BatchMode=yes … root@host` names the
/// shape, and the quoted `| grep -iE "^httpd"` at the end names the actual
/// question. Cutting the tail would drop exactly the part that differs between
/// two calls, so the middle goes instead.
fn elide_middle(text: &str, budget: usize) -> String {
    if display_width(text) <= budget {
        return text.to_string();
    }
    let usable = budget.saturating_sub(1);
    let head_budget = usable * 3 / 5;
    let tail_budget = usable - head_budget;
    format!(
        "{}…{}",
        take_cells(text, head_budget),
        take_cells_tail(text, tail_budget)
    )
}

/// The longest prefix of `text` that fits in `budget` cells.
fn take_cells(text: &str, budget: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let advance = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + advance > budget {
            break;
        }
        used += advance;
        out.push(ch);
    }
    out
}

/// The longest suffix of `text` that fits in `budget` cells.
fn take_cells_tail(text: &str, budget: usize) -> String {
    let mut picked: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in text.chars().rev() {
        let advance = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + advance > budget {
            break;
        }
        used += advance;
        picked.push(ch);
    }
    picked.into_iter().rev().collect()
}

/// How many display cells `text` occupies on one row.
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

/// The row kind for a rendered markdown line: a code line is coral, a heading
/// is bold body text, everything else is prose.
fn md_row_kind(line: &MdLine) -> RowKind {
    if line
        .spans
        .iter()
        .all(|span| matches!(span.style, MdStyle::CodeBlock))
        && !line.spans.is_empty()
    {
        RowKind::Code
    } else if line
        .spans
        .iter()
        .any(|span| matches!(span.style, MdStyle::Heading(_)))
    {
        RowKind::Heading
    } else {
        RowKind::Body
    }
}

/// The backend column, `—` when nothing has run yet.
fn label_backend(row: &SessionRow) -> String {
    if row.backend.is_empty() {
        "—".to_string()
    } else {
        row.backend.clone()
    }
}

/// The context reading, `usage —` when the shell reported none.
fn ctx_text(row: &SessionRow) -> String {
    if row.ctx_percent <= 0.0 {
        "usage —".to_string()
    } else {
        format!("ctx {:.0}%", row.ctx_percent * 100.0)
    }
}

/// The idle suffix, empty when the agent is not idle.
fn idle_text(row: &SessionRow) -> String {
    if row.state == SessionState::Idle && !row.idle.is_empty() {
        format!(" · idle {}", row.idle)
    } else {
        String::new()
    }
}

/// What the agent is doing right now, in the reference's wording.
fn current_text(row: &SessionRow) -> String {
    match row.state {
        SessionState::Running => {
            if row.tool.is_empty() {
                "thinking".to_string()
            } else {
                row.tool.clone()
            }
        }
        // The three "a person is needed" labels come from the row, so the
        // inspector and the SESSIONS column cannot disagree about what a wait
        // is about — including the ticket a review row is waiting on.
        SessionState::Waiting | SessionState::Answer | SessionState::Review => row.state_label(),
        SessionState::Idle => "idle".to_string(),
        SessionState::Done => "✓ done".to_string(),
        SessionState::Failed => "✗ failed".to_string(),
    }
}

/// One tool call: `✓ read_file 14:05`.
fn tool_text(call: &ToolCallRow) -> String {
    let glyph = match call.ok {
        None => '⠋',
        Some(true) => '✓',
        Some(false) => '✗',
    };
    if call.at.is_empty() {
        format!("{glyph} {}", call.name)
    } else {
        format!("{glyph} {} {}", call.name, call.at)
    }
}

/// The action line: which keys apply to this lifecycle state.
///
/// `d` is always offered: deleting a running session is allowed (the supervisor
/// cancels the turn first), and a settled one has nothing else left to do with
/// it. `r` and `x` depend on the lifecycle, so the line says what the row in
/// front of the person can actually do.
fn action_hints(state: SessionState) -> String {
    let mut keys: Vec<String> = Vec::new();
    if can_revive(state) {
        keys.push(aish_i18n::t("shell.board.act_revive"));
    }
    if can_stop(state) {
        keys.push(aish_i18n::t("shell.board.act_stop"));
    }
    keys.push(aish_i18n::t("shell.board.act_delete"));
    keys.join("   ")
}

/// One inspector row after wrapping, positioned for the painter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaidRow {
    /// The styled runs of this screen row.
    pub spans: Vec<MdSpan>,
    /// How it is emphasised.
    pub kind: RowKind,
    /// Left indent, in cells, from the inspector's left edge.
    pub x: u16,
}

impl LaidRow {
    /// The row's visible text, indent excluded. Tests and the scroll bound read
    /// this; the painter reads [`LaidRow::spans`].
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// Wrap the inspector's sections to `width` cells.
///
/// Shared by the painter and the key handler so `PgDn` stops at the last row
/// that can actually be drawn: a scroll bound computed from the unwrapped row
/// count would let the cursor bank rows that never appear.
///
/// Wrapping is [`aish_md_table::wrap_runs`], the same algorithm the markdown
/// renderer uses, so a paragraph's inline emphasis survives a break instead of
/// being flattened. Code rows are the exception: a code line is hard-cut at the
/// column rather than re-flowed, because re-flowing source text changes it.
pub fn lay_out(rows: &[InspectorRow], width: u16) -> Vec<LaidRow> {
    let mut laid = Vec::with_capacity(rows.len());
    for row in rows {
        if row.kind == RowKind::Blank {
            laid.push(LaidRow {
                spans: Vec::new(),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        let budget = usize::from(width.saturating_sub(row.indent).max(4));
        if row.kind == RowKind::Code {
            laid.push(LaidRow {
                spans: hard_cut(&row.spans, budget),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        let runs: Vec<(String, MdStyle)> = row
            .spans
            .iter()
            .map(|span| (span.text.clone(), span.style.clone()))
            .collect();
        let wrapped = aish_md_table::wrap_runs(&runs, budget);
        if wrapped.is_empty() {
            laid.push(LaidRow {
                spans: Vec::new(),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        for line in wrapped {
            laid.push(LaidRow {
                spans: line
                    .into_iter()
                    .map(|(text, style)| MdSpan { text, style })
                    .collect(),
                kind: row.kind,
                x: row.indent,
            });
        }
    }
    laid
}

/// Truncate a span sequence to `budget` cells without re-flowing it.
///
/// A wide glyph that would straddle the edge is dropped, the way
/// [`Screen::put`] drops it: half a glyph is worse than a gap.
fn hard_cut(spans: &[MdSpan], budget: usize) -> Vec<MdSpan> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= budget {
            break;
        }
        let mut kept = String::new();
        for ch in span.text.chars() {
            let advance = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + advance > budget {
                break;
            }
            used += advance;
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push(MdSpan::styled(kept, span.style.clone()));
        }
        if used >= budget {
            break;
        }
    }
    out
}

/// How many content rows the inspector can draw in a `body_rows`-tall body.
///
/// When the content overflows, the last row is reserved for the `↓ N more`
/// marker; the painter and the scroll bound both read this, so `PgDn` stops on
/// the last content row that is actually visible instead of one that the
/// marker covers.
pub fn content_rows(total: usize, body_rows: usize) -> usize {
    if total > body_rows {
        body_rows.saturating_sub(1)
    } else {
        body_rows
    }
}

/// The largest meaningful scroll for `body_rows` visible rows.
pub fn max_scroll(rows: &[InspectorRow], width: u16, body_rows: u16) -> u16 {
    let total = lay_out(rows, width).len();
    let visible = content_rows(total, usize::from(body_rows));
    u16::try_from(total.saturating_sub(visible)).unwrap_or(u16::MAX)
}

/// The key-hint row, which changes with the screen mode.
pub fn hints(split: bool, screen: HubScreen, narrow_detail: bool) -> String {
    let key = match (screen, split, narrow_detail) {
        (HubScreen::Detail, _, _) => "shell.board.hub_hint_detail",
        (HubScreen::Roster, true, _) => "shell.board.hub_hint_roster_split",
        (HubScreen::Roster, false, true) => "shell.board.hub_hint_narrow_detail",
        (HubScreen::Roster, false, false) => "shell.board.hub_hint_narrow_roster",
    };
    aish_i18n::t(key)
}

/// Whether the hub is drawn as two columns at `width`.
pub fn split(width: u16) -> bool {
    width >= SPLIT_MIN_WIDTH
}

/// The roster column's width in split mode, clamped so the inspector keeps its
/// minimum and the roster never drops below its own.
pub fn roster_width(width: u16) -> u16 {
    let target = width * ROSTER_SHARE / 100;
    let max = width.saturating_sub(DETAIL_MIN_WIDTH);
    target.clamp(ROSTER_MIN_WIDTH.min(max), max)
}

/// The inspector's text column width for a terminal `width`.
///
/// Shared with the painter so the two cannot disagree: the painter indents two
/// cells inside the column and stops one cell before its right border, and a
/// scroll bound computed from a different span would let `PgDn` bank rows that
/// never appear.
pub fn inspector_text_width(width: u16) -> u16 {
    // `text_x = column_left + 2`, `text_end = column_right - 1`.
    let (left, right) = if split(width) {
        (
            roster_width(width).saturating_sub(1),
            width.saturating_sub(1),
        )
    } else {
        (0, width.saturating_sub(1))
    };
    let text_x = left.saturating_add(2);
    let text_end = right.saturating_sub(1);
    text_end.saturating_sub(text_x).max(4)
}

/// `PgUp` / `PgDn` step in entries.
pub fn page_step() -> isize {
    PAGE as isize
}

#[cfg(test)]
mod tests {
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
            });
        }
        blocks
    }

    /// How many terminal lines this turn costs in the panel.
    fn painted_lines(blocks: &[OutputBlock], width: u16) -> usize {
        lay_out(&output_rows(blocks, width), width).len()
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
            },
            OutputBlock {
                kind: BlockKind::ToolResult,
                text: "total 8".to_string(),
                tool: "bash".to_string(),
                ok: Some(true),
                at: 0,
            },
        ];
        let rows = inspector(Some(&session), &blocks, &[], 80);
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
        let rows = output_rows(&blocks, 97);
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
        let mut args = std::collections::HashMap::new();
        args.insert("n".to_string(), "5".to_string());
        args.insert("tools".to_string(), "bash ×5".to_string());
        assert_eq!(
            text,
            aish_i18n::t_with_args("shell.board.output_steps_hidden", &args)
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
            },
        );
        let painted: String = lay_out(&output_rows(&blocks, 97), 97)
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
        }];
        let rows = output_rows(&blocks, 97);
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
        let rows = inspector(Some(&row), &[], &[], 40);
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
        let rows = inspector(Some(&row), &[], &[], 40);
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
        let rows = inspector(Some(&row), &[], &["hello".to_string()], 40);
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
        let rows = inspector(None, &[], &[], 40);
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
}
