//! The Agent Hub: a full-screen roster of agents, with an inspector and a
//! full-screen detail screen.
//!
//! This module implements the agent hub's surface:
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
/// The column a roster row's task starts at, counted from the row's text
/// origin.
///
/// The id and the backend live inside it, so the task lines up down the
/// roster: both vary in length, and a task that starts wherever the previous
/// field ended leaves no column to scan. Sized for a minted label (`s12`) plus
/// a short backend name, which is what a row actually carries; a wider one
/// keeps its own width and pushes its own task right rather than being cut.
pub const TASK_COLUMN: u16 = 14;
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
    /// One agent, full screen: its identity, task, tools and transcript.
    Detail,
    /// One agent's conversation, full screen and nothing else.
    ///
    /// The transcript on its own, so a long exchange can be read end to end
    /// without the metadata sections taking a third of the screen. It is
    /// read-only: a worker's stdin is closed (`Stdio::null`), so there is
    /// nothing to type into — this is the conversation, not a session.
    Dialog,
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
    /// Durable result card for [`Hub::output_id`], when the session finished.
    pub result: Option<crate::state::SessionResult>,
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
    /// Whether the transcript follows its newest row.
    ///
    /// A conversation grows at the bottom, so a dialog that opened at `scroll =
    /// 0` would show the top of the transcript while the person watches the
    /// reply arrive below the frame. While this is set, appended rows keep the
    /// view at the bottom; scrolling up by hand clears it, so a line being read
    /// does not slide away under the cursor. `End` sets it again.
    pub following: bool,
    /// Tool results the reader has unfolded.
    ///
    /// A card shows two lines because the transcript is not a log viewer, but
    /// the ring keeps more than that and there is nowhere else on screen to
    /// read a command's real output.
    ///
    /// Each entry is the [`BlockKind::ToolResult`] block's `(tool, at, text)`,
    /// not its index: the ring drops its oldest block once it is full, so every
    /// index after that shifts by one and an index would unfold a different
    /// result a moment later. The text is the card's identity — two calls of
    /// the same tool in the same second that printed different output are
    /// different results — and a repeat of an identical result unfolds both,
    /// which is what a reader who asked for that output wants.
    pub expanded: Vec<(String, u64, String)>,
}

impl Hub {
    /// Whether the foldable block `block` is unfolded.
    pub fn is_expanded(&self, block: &OutputBlock) -> bool {
        self.expanded.contains(&Self::card_key(block))
    }

    /// Fold or unfold every tool card and thinking region on screen.
    ///
    /// All of them at once rather than one at a time: the cursor is a roster
    /// position, not a row inside a card, so there is nothing to aim a
    /// single-card key with.
    ///
    /// Thinking regions fold too. A model's reasoning is a long paragraph that
    /// almost never contains a newline, so a budget counted in source lines
    /// spends nothing on it and the whole thing lands in the transcript; a
    /// reader who wants it can unfold it, and one who does not never has to
    /// scroll past it.
    ///
    /// A tool call folds with its result: the command is part of the same card,
    /// and a result shown without the command that produced it cannot be read.
    pub fn toggle_expanded(&mut self, blocks: &[OutputBlock]) {
        let foldable: Vec<&OutputBlock> = blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.kind,
                    BlockKind::ToolCall | BlockKind::ToolResult | BlockKind::Thinking
                )
            })
            .collect();
        if foldable.is_empty() {
            return;
        }
        let all_open = foldable.iter().all(|block| self.is_expanded(block));
        if all_open {
            self.expanded.clear();
        } else {
            self.expanded = foldable.into_iter().map(Self::card_key).collect();
        }
    }

    /// The identity a [`Hub::expanded`] entry matches on.
    fn card_key(block: &OutputBlock) -> (String, u64, String) {
        (block.tool.clone(), block.at, block.text.clone())
    }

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

    /// The title bar's right-hand summary, at whatever length fits `budget`.
    ///
    /// The long form names each state ("3 agents · ● 1 running · ◆ 1 waiting").
    /// When the frame is too narrow for it the bar used to lose the whole
    /// string, so a title said nothing at all about a roster that is entirely
    /// on the same screen. This drops the labels and the filter note instead,
    /// keeping the counts a person glancing at the bar is looking for.
    pub fn summary_fitting(&self, snapshot: &Snapshot, budget: u16) -> String {
        let full = self.summary(snapshot);
        if display_width(&full) <= usize::from(budget) {
            return full;
        }
        let entries = self.entries(snapshot);
        let running = entries
            .iter()
            .filter(|row| row.state == SessionState::Running)
            .count();
        let waiting = entries
            .iter()
            .filter(|row| row.state.needs_person())
            .count();
        let mut parts = vec![entries.len().to_string()];
        if running > 0 {
            parts.push(format!("●{running}"));
        }
        if waiting > 0 {
            parts.push(format!("◆{waiting}"));
        }
        parts.join(" ")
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
        // Alive and reachable, so it reads as live rather than parked: nothing
        // is owed, and the next move is the person's own.
        SessionState::Listening => '▶',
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
    /// What the person asked for, drawn as its own speaker.
    ///
    /// The request half of the conversation. It gets a speaker label rather
    /// than a tone of its own so the transcript reads as a dialog: the accent
    /// would put it in the same visual class as a tool call, which is a
    /// different kind of thing.
    User,
    /// A tool call opener, drawn in the accent colour.
    Tool,
    /// A tool result; `Ok`/`Error` by the call's outcome, `Dim` when unknown.
    ToolResult { ok: Option<bool> },
    /// The row that closes a tool card (`╰─ ✔ bash done`).
    ///
    /// Its own kind because it is the only row that is both a tool row and a
    /// status: drawing it as `Tool` would put the completion in the accent
    /// colour, which is the colour of a call that is *starting*.
    ToolEnd { ok: Option<bool> },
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
    expanded: &[(String, u64, String)],
    result: Option<&crate::state::SessionResult>,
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

    if let Some(result) = result {
        if !result.acceptance.is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_acceptance",
            )));
            for (index, criterion) in result.acceptance.iter().enumerate() {
                rows.push(InspectorRow::body(format!(
                    "{}. {}",
                    index + 1,
                    criterion.trim()
                )));
            }
        }
        if !result.artifacts.is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_artifacts",
            )));
            for path in &result.artifacts {
                rows.push(InspectorRow::body(format!("• {}", path.trim())));
            }
        }
        if !result.body.trim().is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_result",
            )));
            for line in result.body.lines() {
                if line.trim().is_empty() {
                    rows.push(InspectorRow::blank());
                } else {
                    rows.push(InspectorRow::body(line.to_string()));
                }
            }
        }
    }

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
    rows.extend(transcript_rows(blocks, output, text_width, expanded));

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_actions",
    )));
    rows.push(InspectorRow::dim(action_hints(row.state)));

    rows
}

/// The dialog screen's rows: the conversation and nothing else.
///
/// [`inspector`] spends its first sections on metadata (task, current work,
/// tool list, actions), which is what the roster's side column is for. This
/// keeps only the identity line a reader needs to know whose conversation it
/// is, then the transcript — so a long exchange gets the whole screen.
pub fn dialog(
    row: Option<&SessionRow>,
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    let Some(row) = row else {
        return vec![
            InspectorRow::heading(aish_i18n::t("shell.board.no_agent_selected")),
            InspectorRow::dim(aish_i18n::t("shell.board.pick_agent")),
        ];
    };
    // One header row instead of three: a dialog is read top to bottom, and the
    // frame title already names the agent — repeating it, its state and a blank
    // line spent a fifth of a short terminal on nothing. What stays is what the
    // title cannot say: the state, the context depth, and how long it has been
    // quiet.
    let mut rows = vec![InspectorRow::body(format!(
        "{} · {}{}",
        row.state_label(),
        ctx_text(row),
        idle_text(row)
    ))];
    rows.push(InspectorRow::blank());
    let transcript = transcript_rows(blocks, output, text_width, expanded);
    // An empty conversation says what to do about it. A bare `—` reads as a
    // rendering failure, and the one thing a person in a dialog wants to know
    // is how to start one.
    if transcript.len() == 1 && transcript[0].text() == "—" {
        rows.push(InspectorRow::dim(aish_i18n::t("shell.board.dialog_empty")));
    } else {
        rows.extend(transcript);
    }
    rows
}

/// The transcript rows, shared by [`inspector`] and [`dialog`].
///
/// One function so the two screens cannot drift: a dialog that rendered a
/// tool card differently from the inspector beside it would be the same
/// conversation shown two ways.
fn transcript_rows(
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    if blocks.is_empty() && output.is_empty() {
        vec![InspectorRow::dim("—")]
    } else if blocks.is_empty() {
        // Pre-block worker: the old rendering, one dim line each.
        output
            .iter()
            .map(|line| InspectorRow::dim(line.clone()))
            .collect()
    } else {
        output_rows(blocks, text_width, expanded)
    }
}

/// A card head with its clock in the fixed gutter to its left.
///
/// The gutter is padded, not trimmed, so every card in a run has its content on
/// the same column whether or not it has a clock to show: a worker whose blocks
/// predate `at` gets blank cells where a newer one gets `HH:MM`, and the two
/// still align. An unknown time (`at == 0`, or a clock the platform refuses to
/// format) draws nothing rather than `00:00`.
fn stamped(head: &str, at: u64) -> Vec<MdSpan> {
    let clock = if at == 0 {
        String::new()
    } else {
        crate::view::clock_at_secs(at)
    };
    let pad = STAMP_GUTTER.saturating_sub(display_width(&clock) + 1);
    let mut spans = vec![MdSpan::styled(
        format!("{}{clock} ", " ".repeat(pad)),
        aish_md_render::MdStyle::Dim,
    )];
    spans.push(MdSpan::plain(head.to_string()));
    spans
}

/// A translated line with its `{n}` count substituted.
fn t_count(key: &str, value: usize) -> String {
    let mut args = std::collections::HashMap::new();
    args.insert("n".to_string(), value.to_string());
    aish_i18n::t_with_args(key, &args)
}

/// How many result lines a tool card shows before its own fold line.
///
/// The PTY card's height, from the shared constant, so the same output is
/// folded to the same height in both places. The ring still keeps
/// [`aish_core::TOOL_RESULT_LINES`], which is what an unfolded card has to
/// show.
const RESULT_KEEP: usize = aish_core::TOOL_RESULT_LINES_SHOWN;
/// Most recent tool cards the transcript paints in full.
///
/// Five, not eight: a card is now a head, two result lines, a fold line and a
/// close row — the PTY card's five rows — so eight of them is forty rows in a
/// panel that holds thirty. Five keeps the turn inside the same bound it has
/// always had, and every card in it reads as its own step; the rest stay
/// counted in the `… N earlier steps` row and on the LOG page.
const TOOL_KEEP: usize = 5;
/// Wrapped rows a status line may take: it is a note, not a paragraph.
const STATUS_ROWS: usize = 1;
/// Indent of a tool card's result lines, and of rendered prose.
const OUTPUT_INDENT: u16 = 2;
/// Cells a card's timestamp gutter occupies before its content.
///
/// The gutter is what keeps a tool call and its result on one vertical axis:
/// with the clock right-aligned in a fixed column, a `→ bash` head and the
/// lines it produced line up on the same left edge, and a run of cards reads
/// as a sequence of steps rather than a wall of text. `HH:MM` is five cells;
/// the sixth is the gap that stops the clock touching the tool name.
const STAMP_GUTTER: usize = 6;
/// Cells the mid rail occupies before content: `│` plus three spaces.
///
/// The PTY card writes `│   output`, so the content starts four cells in.
const RAIL_WIDTH: usize = 4;
/// The rail a tool card's content hangs off, as the PTY card draws it.
///
/// `aish-shell` boxes a tool call as `╭─ ❯ bash (args)` / `│   output` /
/// `╰─ ✔ bash done`. The hub drew the same transcript with a bare `→` and no
/// rail, so the same person read two different card grammars in one program.
/// These are the shell's glyphs verbatim (`theme::TOOL_BOX_*`, `TOOL_PREFIX`,
/// `ICON_SUCCESS`/`ICON_ERROR`) rather than lookalikes: a copy that differs by
/// one character is a second convention, not a shared one.
const RAIL_TOP: &str = "╭─";
const RAIL_MID: &str = "│";
const RAIL_BOT: &str = "╰─";
/// The prompt glyph that opens a card, and the two that close it.
const CARD_OPEN: &str = "❯";
const ICON_OK: &str = "✔";
const ICON_BAD: &str = "✘";

/// The speaker label a request is drawn under.
///
/// Lower case like the CHAT pane's `you` (`crate::state::Who::label`), so the
/// hub's transcript and the console's timeline name the person the same way.
const USER_LABEL: &str = "you";

/// The OUTPUT section's rows, one per structured block.
///
/// Consecutive thinking blocks are one region, not one block each: the model
/// streams reasoning in many small deltas, so the "last N lines" budget has to
/// span the whole run rather than be spent per delta.
fn output_rows(
    blocks: &[OutputBlock],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    let mut rows = Vec::new();
    let width = usize::from(text_width.saturating_sub(OUTPUT_INDENT).max(4));
    // The thinking blocks of the region being accumulated, so the folded label
    // can say how much it hides and `e` can unfold exactly these.
    let mut thinking: Vec<String> = Vec::new();
    let mut thinking_blocks: Vec<&OutputBlock> = Vec::new();
    let flush_thinking = |rows: &mut Vec<InspectorRow>,
                          thinking: &mut Vec<String>,
                          blocks: &mut Vec<&OutputBlock>| {
        if thinking.is_empty() {
            return;
        }
        // Folded unless every block of the region was unfolded. A region is
        // folded as a unit: the model's reasoning is one train of thought, and
        // unfolding half of it would show a paragraph with no beginning.
        let open = !blocks.is_empty()
            && blocks
                .iter()
                .all(|block| expanded.contains(&Hub::card_key(block)));
        if open {
            for line in thinking.drain(..) {
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(line)],
                    RowKind::Thinking,
                    OUTPUT_INDENT,
                ));
            }
        } else {
            // One line, named, with the size it hides. The budget used to be
            // counted in source lines and kept the last six — but reasoning is
            // a paragraph with almost no newlines, so six source lines cost
            // nothing and the whole thing was painted, wrapped to three or four
            // screen rows each.
            let hidden = thinking.len();
            rows.push(InspectorRow::styled(
                vec![MdSpan::plain(format!(
                    "▸ {} {}",
                    aish_i18n::t("shell.board.output_thinking"),
                    t_count("shell.board.output_more_lines", hidden)
                ))],
                RowKind::Dim,
                OUTPUT_INDENT,
            ));
            thinking.clear();
        }
        blocks.clear();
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
            flush_thinking(&mut rows, &mut thinking, &mut thinking_blocks);
        }
        match block.kind {
            BlockKind::Thinking => {
                for line in block.text.lines() {
                    thinking.push(line.to_string());
                }
                thinking_blocks.push(block);
            }
            BlockKind::ToolCall => {
                // Folded, the row names the tool and nothing else; the command
                // it ran is in the expanded card. `elide_middle` used to squeeze
                // the whole command onto this one line, which produced a row
                // like `→ bash · omp --help | sed -n '/CO…"exit=${PIPESTATUS[0]}"`
                // — unreadable, and with no way to see the rest.
                let open = expanded.contains(&Hub::card_key(block));
                // The PTY card's head: `╭─ ❯ bash (command)`. Folded, the
                // command is elided rather than dropped — a card that says
                // only `❯ bash` leaves the reader guessing which of four
                // calls it is, and the full text is one `e` away.
                let args = if block.text.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", block.text)
                };
                let head = if block.tool.is_empty() {
                    format!("{CARD_OPEN} {}{args}", block.text)
                } else {
                    format!("{CARD_OPEN} {}{args}", block.tool)
                };
                // Unfolded rows are wrapped by `lay_out` rather than cut: a
                // command broken across rows still reads as one command.
                let head = if open {
                    head
                } else {
                    elide_cells(&head, width.saturating_sub(STAMP_GUTTER), 1)
                };
                rows.push(InspectorRow::styled(
                    stamped(&format!("{RAIL_TOP} {head}"), block.at),
                    RowKind::Tool,
                    OUTPUT_INDENT,
                ));
            }
            BlockKind::ToolResult => {
                let lines: Vec<&str> = block.text.lines().collect();
                let open = expanded.contains(&Hub::card_key(block));
                let shown = if open {
                    lines.len()
                } else {
                    lines.len().min(RESULT_KEEP)
                };
                // The rail indents the content, so the result lines sit at the
                // same column the head's text starts on: the card is one shape,
                // not a head with a paragraph under it.
                let rail_indent = OUTPUT_INDENT + STAMP_GUTTER as u16;
                let body = width
                    .saturating_sub(STAMP_GUTTER)
                    .saturating_sub(RAIL_WIDTH);
                for line in &lines[..shown] {
                    // Unfolded rows are wrapped by `lay_out`: a long result
                    // line must be readable, not cut at the panel width.
                    let text = if open {
                        format!("{RAIL_MID}   {line}")
                    } else {
                        format!("{RAIL_MID}   {}", elide_cells(line, body, 1))
                    };
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(text)],
                        RowKind::ToolResult { ok: block.ok },
                        rail_indent,
                    ));
                }
                if open {
                    if block.truncated {
                        let mut note = format!(
                            "{RAIL_MID}   {}",
                            aish_i18n::t("shell.board.output_truncated")
                        );
                        if !block.offload_paths.is_empty() {
                            note.push_str(&format!(
                                " ─── {}: {}",
                                aish_i18n::t("shell.board.output_full"),
                                block.offload_paths.join(", ")
                            ));
                        }
                        rows.push(InspectorRow::styled(
                            vec![MdSpan::plain(note)],
                            RowKind::Dim,
                            rail_indent,
                        ));
                    }
                } else {
                    // The raw total can include wrapper lines the stored text
                    // never had. Only trust it when the block is truncated and
                    // the card already hides whole stored lines; otherwise the
                    // stored line count is the truth.
                    let stored = lines.len();
                    let hidden = if block.truncated && stored > RESULT_KEEP {
                        block
                            .total_lines
                            .map(|total| total.max(stored).saturating_sub(shown))
                            .unwrap_or(0)
                    } else if !block.truncated {
                        stored.saturating_sub(shown)
                    } else {
                        0
                    };
                    if block.truncated || hidden > 0 {
                        // The PTY card's fold line, with the same wording and
                        // the same `───` rule before the key.
                        let what = if block.truncated {
                            if hidden > 0 {
                                format!(
                                    "{} ({hidden} {})",
                                    aish_i18n::t("shell.board.output_truncated"),
                                    aish_i18n::t("shell.board.output_hidden_lines")
                                )
                            } else {
                                aish_i18n::t("shell.board.output_truncated")
                            }
                        } else {
                            format!(
                                "{hidden} {}",
                                aish_i18n::t("shell.board.output_hidden_lines")
                            )
                        };
                        rows.push(InspectorRow::styled(
                            vec![MdSpan::plain(format!(
                                "{RAIL_MID}   {}{what} ─── {}",
                                aish_i18n::t("shell.board.output_hidden_prefix"),
                                aish_i18n::t("shell.board.output_expand_hint")
                            ))],
                            RowKind::Dim,
                            rail_indent,
                        ));
                    }
                }
                // Close the card with the PTY card's completion row, so a run
                // of calls reads as a sequence of finished steps. `ok` is the
                // call's own outcome; `None` (an old worker that never reported
                // one) closes with the tool name and no claim about success.
                let (icon, status) = match block.ok {
                    Some(true) => (ICON_OK, aish_i18n::t("shell.board.tool_done")),
                    Some(false) => (ICON_BAD, aish_i18n::t("shell.board.tool_failed")),
                    None => ("·", aish_i18n::t("shell.board.tool_ended")),
                };
                let name = if block.tool.is_empty() {
                    aish_i18n::t("shell.board.tool_unknown")
                } else {
                    block.tool.clone()
                };
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(format!("{RAIL_BOT} {icon} {name} {status}"))],
                    RowKind::ToolEnd { ok: block.ok },
                    rail_indent,
                ));
            }
            BlockKind::User => {
                // The request, as the person wrote it: plain text on its own
                // lines, under a speaker label. Markdown is not applied — a
                // prompt that happens to contain `*` or a backtick is not
                // asking to be typeset, and rendering it would let a prompt
                // forge emphasis in the transcript.
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(format!("{USER_LABEL} "))],
                    RowKind::User,
                    OUTPUT_INDENT,
                ));
                for line in block.text.lines() {
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(line.to_string())],
                        RowKind::User,
                        OUTPUT_INDENT.saturating_add(2),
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
    flush_thinking(&mut rows, &mut thinking, &mut thinking_blocks);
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
        SessionState::Listening => row.state_label(),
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
        (HubScreen::Dialog, _, _) => "shell.board.hub_hint_dialog",
        (HubScreen::Detail, _, _) => "shell.board.hub_hint_detail",
        (HubScreen::Roster, true, _) => "shell.board.hub_hint_roster_split",
        (HubScreen::Roster, false, true) => "shell.board.hub_hint_narrow_detail",
        (HubScreen::Roster, false, false) => "shell.board.hub_hint_narrow_roster",
    };
    aish_i18n::t(key)
}

/// The dialog's hint for an agent in `state`.
///
/// A live session can take another message, so the hint names the key. A finished
/// one cannot, so naming `i` there would be a key that does nothing — and a person
/// who pressed it would be told only that the worker is gone.
pub fn dialog_hints(state: SessionState) -> String {
    match state {
        SessionState::Listening => aish_i18n::t("shell.board.hub_hint_dialog_live"),
        _ => aish_i18n::t("shell.board.hub_hint_dialog"),
    }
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

/// The dialog's text column width for a terminal `width`.
///
/// The dialog has no roster beside it, so it gets the whole screen: measuring
/// it with [`inspector_text_width`] would reserve a column that is not drawn
/// and wrap the conversation a third narrower than it needs.
pub fn dialog_text_width(width: u16) -> u16 {
    // `text_x = 2` from the frame's left border, one cell clear of the right.
    width.saturating_sub(4).max(4)
}

/// `PgUp` / `PgDn` step in entries.
pub fn page_step() -> isize {
    PAGE as isize
}

#[cfg(test)]
mod tests {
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
}
