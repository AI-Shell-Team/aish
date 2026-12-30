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

mod inspector;
mod layout;
mod roster;

use self::inspector::display_width;
use self::roster::matches;
use crate::state::{SessionRow, SessionState, Snapshot};
use aish_core::{BlockKind, OutputBlock};

pub use self::inspector::{dialog, inspector, InspectorRow, RowKind};
pub use self::layout::{
    content_rows, dialog_hints, dialog_text_width, hints, inspector_text_width, lay_out,
    max_scroll, page_step, roster_width, split, LaidRow,
};
pub use self::roster::{
    can_revive, can_stop, delete_question, entry_rows, revive_refusal, state_glyph, stop_refusal,
    window, Pick,
};

#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;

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
