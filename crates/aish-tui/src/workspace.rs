//! The fullscreen workspace: layout for the alternate-screen UI.
//!
//! Layout is a pure function of `(workspace, palette, width, height)`: it
//! fills a [`Screen`] and returns how much of the body did not fit. Nothing
//! here reads the clock, the filesystem or the shell — the caller supplies a
//! [`Workspace`] and gets cells back, which is what makes a golden-row test
//! possible.
//!
//! The shape is the three-zone dashboard (`docs/tui-redesign.md` §1.2, demo B):
//! a title bar, the tabs, the goal, a full-width rule, the needs-you strip,
//! then the TICKETS tab — every ticket in a compact top list, the selected
//! ticket's detail bottom-left and its live output bottom-right; the composer
//! and the key hints keep the last two rows.

use crate::render::{visible_width, TAB_WIDTH};
use crate::screen::{CellStyle, Screen};

/// A semantic colour, resolved through [`Palette`].
///
/// Tones rather than names keep the layout readable and let a theme re-point
/// every use at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tone {
    /// Body text. The default, because a slot with no colour of its own should
    /// draw in the body colour rather than in something arbitrary.
    #[default]
    Bright,
    /// Selection and links.
    Accent,
    /// A lighter accent for emphasis.
    AccentBright,
    /// Secondary chrome: rules, dividers, borders.
    Chrome,
    /// Waiting on the user.
    Warn,
    /// Finished successfully.
    Ok,
    /// Failed.
    Error,
    /// De-emphasised text.
    Dim,
    /// Warm highlight.
    Coral,
    /// Cool highlight.
    Cyan,
    /// The orchestrator.
    Violet,
    /// Soft highlight.
    Pink,
}

impl Tone {
    /// The 24-bit colour of this tone.
    pub fn rgb(self, palette: &Palette) -> (u8, u8, u8) {
        match self {
            Tone::Bright => palette.bright,
            Tone::Accent => palette.accent,
            Tone::AccentBright => palette.accent_bright,
            Tone::Chrome => palette.chrome,
            Tone::Warn => palette.warn,
            Tone::Ok => palette.ok,
            Tone::Error => palette.error,
            Tone::Dim => palette.dim,
            Tone::Coral => palette.coral,
            Tone::Cyan => palette.cyan,
            Tone::Violet => palette.violet,
            Tone::Pink => palette.pink,
        }
    }

    /// The cell style of this tone.
    pub fn style(self, palette: &Palette) -> CellStyle {
        palette.style(self.rgb(palette))
    }
}

/// Palette, as 24-bit values. Semantics rather than names, so a theme can
/// re-point them without touching the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Body text.
    pub bright: (u8, u8, u8),
    /// Selection and links.
    pub accent: (u8, u8, u8),
    /// A lighter accent for emphasis.
    pub accent_bright: (u8, u8, u8),
    /// Secondary chrome: rules, footers, borders.
    pub chrome: (u8, u8, u8),
    /// Waiting on the user.
    pub warn: (u8, u8, u8),
    /// Finished successfully.
    pub ok: (u8, u8, u8),
    /// Failed.
    pub error: (u8, u8, u8),
    /// De-emphasised text.
    pub dim: (u8, u8, u8),
    /// Warm highlight.
    pub coral: (u8, u8, u8),
    /// Cool highlight.
    pub cyan: (u8, u8, u8),
    /// The orchestrator.
    pub violet: (u8, u8, u8),
    /// Soft highlight.
    pub pink: (u8, u8, u8),
}

impl Palette {
    /// The default palette, matching the reference panel's twelve tones.
    pub const fn default_palette() -> Self {
        Self {
            bright: (0xe8, 0xea, 0xf0),
            accent: (0x6f, 0xa8, 0xff),
            accent_bright: (0x9a, 0xc2, 0xff),
            chrome: (0x4e, 0x69, 0x91),
            warn: (0xf4, 0xbe, 0x5c),
            ok: (0x98, 0xc3, 0x79),
            error: (0xe0, 0x6c, 0x75),
            dim: (0x9a, 0xa3, 0xad),
            coral: (0xf0, 0x8a, 0x7e),
            cyan: (0x65, 0xcb, 0xd4),
            violet: (0xb9, 0x94, 0xf0),
            pink: (0xe5, 0x8f, 0xc0),
        }
    }

    /// Every tone, in the order the reference panel declares them.
    pub const fn tones(&self) -> [Tone; 12] {
        [
            Tone::Bright,
            Tone::Accent,
            Tone::AccentBright,
            Tone::Chrome,
            Tone::Warn,
            Tone::Ok,
            Tone::Error,
            Tone::Dim,
            Tone::Coral,
            Tone::Cyan,
            Tone::Violet,
            Tone::Pink,
        ]
    }

    fn style(&self, rgb: (u8, u8, u8)) -> CellStyle {
        CellStyle::fg(rgb)
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::default_palette()
    }
}

/// Tabs of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// The ticket list: one full-width row per ticket, detail inline.
    #[default]
    Tickets,
    /// The selected ticket's worker output.
    Output,
    /// Event stream.
    Log,
    /// The dependency diagram, read-only.
    Flow,
}

impl Tab {
    /// Every tab, in display order.
    pub const ALL: [Tab; 4] = [Tab::Tickets, Tab::Output, Tab::Log, Tab::Flow];

    /// The tab's label.
    pub fn label(self) -> &'static str {
        match self {
            Tab::Tickets => "TICKETS",
            Tab::Output => "OUTPUT",
            Tab::Log => "LOG",
            Tab::Flow => "FLOW",
        }
    }

    /// Next tab, wrapping.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Previous tab, wrapping.
    pub fn previous(self) -> Self {
        let index = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[(index + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    /// Tab for a `1`-based key press, if it names one.
    pub fn from_digit(digit: u8) -> Option<Self> {
        let index = usize::from(digit).checked_sub(1)?;
        Self::ALL.get(index).copied()
    }
}

/// One agent row.
///
/// The field set is fixed: the shell builds these literally, so a new field
/// here would break every construction site outside this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLine {
    /// Stable id of the ticket this row shows, so a key press can address it.
    ///
    /// Without it the panel could only paint; every action would have to guess
    /// which ticket the selection pointed at.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Lifecycle state, driving the glyph and the tone.
    pub state: AgentState,
    /// Short activity string, e.g. the current tool or the open question.
    pub activity: String,
    /// Elapsed time, already formatted.
    pub elapsed: String,
    /// Whether a retry applies to this row.
    pub retryable: bool,
    /// Who ran it: `aish`, or an external agent's name.
    ///
    /// Empty when nothing has run yet. This is what the card's `agent` field
    /// shows — not the ticket's own name, which is already in the title.
    pub worker: String,
    /// Whether this row needs the user right now (an open question).
    ///
    /// The HUD and the needs-you strip key off this rather than re-deriving
    /// it from the state, so the definition of "needs you" lives in one place.
    pub needs_attention: bool,
    /// The ticket's creating ask, as the detail zone's `goal` field. Empty
    /// when the caller has nothing better than the session-wide goal line.
    pub goal: String,
}

/// Agent lifecycle, the five states the redesign names
/// (`docs/tui-redesign.md` §2.2): a failed ticket must never read as done,
/// and an idle one must never spin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentState {
    /// Planned but not dispatched.
    #[default]
    Queued,
    /// Running.
    Running,
    /// Alive but not working; a trigger on its thread continues it.
    Idle,
    /// Blocked on the person, with the action they owe it.
    Waits(WaitKind),
    /// Finished with an accepted report.
    Done,
    /// Ended without a ready report: stopped, or ended empty.
    Stopped,
    /// Blocked after a failure.
    Blocked,
    /// Failed.
    Failed,
}

/// Why a ticket is waiting on the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitKind {
    /// Answer a question.
    #[default]
    Answer,
    /// Review finished work.
    Review,
    /// Unblock it.
    Blocked,
    /// Retry after a failure.
    Failed,
}

impl WaitKind {
    /// The label the state column shows.
    pub fn label(self) -> &'static str {
        match self {
            WaitKind::Answer => "waits·answer",
            WaitKind::Review => "waits·review",
            WaitKind::Blocked => "waits·blocked",
            WaitKind::Failed => "waits·failed",
        }
    }
}

impl AgentState {
    /// The single-cell glyph for this state.
    pub fn glyph(self) -> char {
        match self {
            AgentState::Queued | AgentState::Idle => '○',
            AgentState::Running => '●',
            AgentState::Waits(_) => '◆',
            AgentState::Done => '✓',
            AgentState::Stopped => '■',
            AgentState::Blocked | AgentState::Failed => '✗',
        }
    }

    /// Lower-case label.
    pub fn label(self) -> &'static str {
        match self {
            AgentState::Queued => "queued",
            AgentState::Running => "running",
            AgentState::Idle => "idle",
            AgentState::Waits(kind) => kind.label(),
            AgentState::Done => "done",
            AgentState::Stopped => "stopped",
            AgentState::Blocked => "blocked",
            AgentState::Failed => "failed",
        }
    }

    /// What the detail header and the state column say: the terse label, with
    /// the wait kinds spelled out so a person knows which action is owed.
    pub fn phrase(self) -> &'static str {
        match self {
            AgentState::Waits(WaitKind::Answer) => "waits·answer",
            AgentState::Waits(WaitKind::Review) => "waits·review",
            AgentState::Waits(WaitKind::Blocked) => "waits·blocked",
            AgentState::Waits(WaitKind::Failed) => "waits·failed",
            other => other.label(),
        }
    }

    /// The tone the state's glyph is painted in, per the design table.
    pub fn tone(self) -> Tone {
        match self {
            AgentState::Queued | AgentState::Idle | AgentState::Stopped => Tone::Dim,
            AgentState::Running => Tone::Accent,
            AgentState::Waits(_) => Tone::Warn,
            AgentState::Done => Tone::Ok,
            AgentState::Blocked | AgentState::Failed => Tone::Error,
        }
    }

    /// The glyph and its tone, as the reference panel's `LOOK` table.
    pub fn look(self) -> (char, Tone) {
        (self.glyph(), self.tone())
    }

    /// Whether this state needs the person right now.
    pub fn waits_on_person(self) -> bool {
        matches!(self, AgentState::Waits(_))
    }

    /// Whether the ticket is over: no key can move it but retry.
    pub fn ended(self) -> bool {
        matches!(
            self,
            AgentState::Done | AgentState::Stopped | AgentState::Failed
        )
    }
}

/// How a stage marks itself in the STAGES list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StageMark {
    /// Finished.
    Done,
    /// The one underway.
    Now,
    /// Waiting on the user, an open gate.
    Open,
    /// A gate that has not been reached.
    Gate,
    /// Not started.
    #[default]
    Todo,
}

impl StageMark {
    /// The glyph and tone, as the reference panel's `MARK` table.
    pub fn look(self) -> (char, Tone) {
        match self {
            StageMark::Done => ('✓', Tone::Ok),
            StageMark::Now => ('●', Tone::Accent),
            StageMark::Open => ('◆', Tone::Warn),
            StageMark::Gate => ('◇', Tone::Dim),
            StageMark::Todo => ('○', Tone::Dim),
        }
    }
}

/// One stage of the current plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageLine {
    /// Stage name.
    pub name: String,
    /// Whether it is finished.
    pub done: bool,
    /// Whether it is the current one.
    pub current: bool,
    /// Progress label, e.g. `2/3`, right-aligned in the row.
    pub progress: String,
    /// How the stage marks itself; [`StageLine::mark`] falls back to the
    /// `done` / `current` flags when this is left at [`StageMark::Todo`].
    pub mark: StageMark,
}

impl StageLine {
    /// The mark to paint: the explicit one when set, else derived from the
    /// legacy flags.
    pub fn mark(&self) -> StageMark {
        match self.mark {
            StageMark::Todo if self.done => StageMark::Done,
            StageMark::Todo if self.current => StageMark::Now,
            mark => mark,
        }
    }
}

/// One background task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLine {
    /// Task id, as shown to the user.
    pub id: String,
    /// Command or one-line summary.
    pub summary: String,
    /// Elapsed time, already formatted.
    pub elapsed: String,
    /// Whether it has finished.
    pub finished: bool,
}

/// One event-log row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// Timestamp, `HH:MM`.
    pub at: String,
    /// Event text.
    pub text: String,
}

/// Everything the layout paints, as plain data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspace {
    /// Session title, shown in the title bar.
    pub title: String,
    /// Right-aligned goal line, and the goal field of the detail block.
    pub goal: String,
    /// Agents.
    pub agents: Vec<AgentLine>,
    /// Stages.
    pub stages: Vec<StageLine>,
    /// Background tasks.
    pub tasks: Vec<TaskLine>,
    /// Event log, newest first.
    pub log: Vec<LogLine>,
    /// Clock, `HH:MM`.
    pub clock: String,
    /// Context-window usage, 0..=100.
    pub context_percent: u8,
    /// Selected row in the active tab.
    ///
    /// Derived from [`Workspace::selected_id`] on every snapshot merge; a
    /// caller that only sets `selected` gets it re-anchored on the next merge.
    pub selected: usize,
    /// The id of the selected ticket, the real anchor.
    ///
    /// The list reorders every tick (a needs-you row jumps to the top), so an
    /// index would make the cursor drift onto another ticket. Selection moves
    /// by id; `selected` is only where that id currently sits.
    pub selected_id: Option<String>,
    /// Whether the selected row's detail block is expanded inline.
    pub expanded: bool,
    /// Rows the body is scrolled past, overflow-driven.
    pub scroll: u16,
    /// Whether a stop (`x`) is armed: the first press shows a confirm prompt,
    /// the second press on the same key executes it.
    pub confirm_stop: bool,
    /// Active tab.
    pub tab: Tab,
    /// Text being typed into the composer, if it is open.
    pub draft: Option<String>,
    /// Cursor position within `draft`, in chars.
    pub draft_cursor: usize,
    /// What the composer will do when submitted.
    pub composer: Composer,
    /// For each agent row, the rows it waits on. Index-aligned with `agents`;
    /// a missing entry means "starts at once".
    pub prerequisites: Vec<Vec<usize>>,
    /// For each agent row, the rows it reviews as each one lands. An entry
    /// moves the row out of the dependency tree into the flow's right lane.
    pub reviews: Vec<Vec<usize>>,
    /// The selected agent's last output lines, shown in its live window.
    pub window: Vec<String>,
    /// Transient action feedback (retry/stop/answer result), shown above the
    /// input row. Plain data: the frame loop decays it, not the layout.
    pub toast: Option<String>,
}

/// What the open composer is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Composer {
    /// Nothing open; keys navigate.
    #[default]
    Closed,
    /// Answer the selected ticket's question.
    Answer,
    /// Send a message to the selected ticket without a question.
    Say,
}

impl Workspace {
    /// Whether anything on screen is moving.
    ///
    /// Whether the projection alone says something can move.
    ///
    /// The panel asks [`crate::motion::Motion::moving`] instead, which also
    /// knows about effects that are not a state (an arrival still fading). This
    /// is the cheaper answer for callers with no scene, and the one the tests
    /// use to describe a fixture.
    pub fn animated(&self) -> bool {
        self.agents
            .iter()
            .any(|agent| matches!(agent.state, AgentState::Running | AgentState::Waits(_)))
    }

    /// The selected agent row, if the list is not empty.
    pub fn selected_agent(&self) -> Option<&AgentLine> {
        self.agents.get(self.selected)
    }

    /// The selected agent row, mutably.
    pub fn selected_agent_mut(&mut self) -> Option<&mut AgentLine> {
        self.agents.get_mut(self.selected)
    }

    /// The rows agent `index` waits on.
    pub fn prerequisites_of(&self, index: usize) -> &[usize] {
        self.prerequisites
            .get(index)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The rows agent `index` reviews.
    pub fn reviews_of(&self, index: usize) -> &[usize] {
        self.reviews.get(index).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The label of the stage underway, if one is marked.
    pub fn current_stage_label(&self) -> &str {
        self.stages
            .iter()
            .find(|stage| stage.mark() == StageMark::Now || stage.current)
            .map(|stage| stage.name.as_str())
            .unwrap_or("")
    }

    /// How many agents wait on the user.
    pub fn waiting_count(&self) -> usize {
        self.agents
            .iter()
            .filter(|agent| agent.needs_attention || agent.state.waits_on_person())
            .count()
    }

    /// Open the composer for the given purpose.
    ///
    /// Refuses to open while one is already open: typing must never be
    /// silently redirected to a different target mid-sentence.
    pub fn open_composer(&mut self, purpose: Composer, seed: impl Into<String>) -> bool {
        if self.composer != Composer::Closed {
            return false;
        }
        let seed = seed.into();
        self.draft_cursor = seed.chars().count();
        self.draft = Some(seed);
        self.composer = purpose;
        true
    }

    /// Close the composer and drop what was typed.
    pub fn close_composer(&mut self) {
        self.composer = Composer::Closed;
        self.draft = None;
        self.draft_cursor = 0;
    }

    /// Append one character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        let byte = char_to_byte(draft, self.draft_cursor);
        draft.insert(byte, ch);
        self.draft_cursor += 1;
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        if self.draft_cursor == 0 {
            return;
        }
        let byte = char_to_byte(draft, self.draft_cursor - 1);
        draft.remove(byte);
        self.draft_cursor -= 1;
    }

    /// Take the composed text, closing the composer.
    pub fn take_draft(&mut self) -> (Composer, String) {
        let purpose = self.composer;
        let text = self.draft.take().unwrap_or_default();
        self.composer = Composer::Closed;
        self.draft_cursor = 0;
        (purpose, text)
    }

    /// Recompute `selected` from `selected_id`.
    ///
    /// The anchor is the id: after a reorder the same ticket stays selected,
    /// wherever it moved. A missing id (the ticket ended and dropped off) falls
    /// back to row 0.
    pub fn reanchor_selection(&mut self) {
        self.selected = self
            .selected_id
            .as_ref()
            .and_then(|id| self.agents.iter().position(|agent| &agent.id == id))
            .unwrap_or(0);
        if let Some(agent) = self.agents.get(self.selected) {
            self.selected_id = Some(agent.id.clone());
        } else {
            self.selected_id = None;
        }
    }

    /// Move the selection by `delta` rows, anchored on the id.
    ///
    /// The anchor travels with the list: moving down selects the next row in
    /// the *current* order, and that row's id becomes the new anchor — so a
    /// reorder between presses can never drift the cursor onto another ticket.
    pub fn step_selection(&mut self, delta: isize) {
        if self.agents.is_empty() {
            self.selected = 0;
            self.selected_id = None;
            return;
        }
        let last = self.agents.len() - 1;
        let next = (self.selected as isize + delta).clamp(0, last as isize);
        self.selected = next as usize;
        self.selected_id = Some(self.agents[self.selected].id.clone());
    }

    /// Toggle the selected row's inline detail.
    pub fn toggle_detail(&mut self) {
        self.expanded = !self.expanded;
    }

    /// Move the scroll so the selected row is inside a body of `body_height`
    /// rows.
    ///
    /// Overflow-driven: when everything fits, the scroll is zero. The caller
    /// clones the workspace before drawing, so this stays a pure function of
    /// the input it was handed.
    pub fn follow_selection(&mut self, body_height: u16) {
        let height = usize::from(body_height).max(1);
        let selected = self.selected;
        // The selected row must be within [scroll, scroll + height).
        if selected < usize::from(self.scroll) {
            self.scroll = selected as u16;
        } else if selected >= usize::from(self.scroll) + height {
            self.scroll = (selected + 1 - height) as u16;
        }
    }
}

/// Byte offset of the `chars`-th character in `text`.
fn char_to_byte(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

/// Minimum usable geometry; below it the screen is a single message.
pub const MIN_WIDTH: u16 = 40;
/// Minimum usable height.
pub const MIN_HEIGHT: u16 = 10;

/// Columns between two tab labels.
const TAB_GAP: u16 = 3;

/// Column (relative to the right column) where a detail field's value starts.
///
/// Sized for the longest label plus one blank column: `activity` is eight
/// characters and the label carries one leading space, so eleven puts `goal`,
/// `agent`, `state`, `activity` and `after` in the same column instead of
/// leaving `activity` one short.
const DETAIL_VALUE_COLUMN: u16 = 11;

/// Width of a flow box.
const FLOW_BOX: u16 = 26;
/// Left margin of the flow, where the trunk runs.
const FLOW_INDENT: u16 = 5;
/// Horizontal step per dependency level.
const FLOW_STEP: u16 = 4;
/// Height of a flow box: top border, three content rows, bottom border.
const FLOW_HEIGHT: u16 = 5;
/// Rows from one box's top to the next box's top.
const FLOW_SLOT: u16 = 6;
/// Height of the orchestrator's box.
const FLOW_ORCH: u16 = 3;
/// Deepest indentation the flow allows before boxes stay in one column.
const FLOW_MAX_DEPTH: u16 = 6;

/// What the layout produced besides the cells.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drawn {
    /// Rows the body overflowed by; the caller scrolls by this much.
    pub overflow: u16,
    /// Where the moving parts are.
    ///
    /// Layout registers positions and never computes a colour from time: the
    /// caller hands the scene to [`crate::motion::Motion`], which repaints those
    /// cells for the current frame. Keeping the split is what lets `draw` stay a
    /// pure function with golden tests while the panel still animates.
    pub scene: Scene,
}

/// A set of cells that move together, and the phase they move on.
///
/// `seed` comes from the ticket id, so two workers running the same effect do
/// not turn in lockstep — which would read as one animation instead of two.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Slot {
    /// The cells to decorate.
    pub points: Vec<(u16, u16)>,
    /// Phase offset, from the subject's id.
    pub seed: u64,
    /// The colour the effect starts from.
    pub tone: Tone,
}

/// Where the moving parts are, as plain data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scene {
    /// Glyphs that turn while their subject works.
    pub spins: Vec<Slot>,
    /// Cells whose colour breathes.
    pub breathes: Vec<Slot>,
    /// The selected box's border, in the order it is walked.
    pub ring: Option<Slot>,
}

/// One styled span of text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    text: String,
    tone: Tone,
    bold: bool,
}

fn run(text: impl Into<String>, tone: Tone) -> Run {
    Run {
        text: text.into(),
        tone,
        bold: false,
    }
}

/// A stable phase seed from a ticket id.
///
/// The motion layer offsets each subject's effects by this, so two workers with
/// the same effect do not run in lockstep. FNV-1a: short, dependency-free, and
/// it only has to scatter, not resist attack.
fn seed_of(id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn bold(text: impl Into<String>, tone: Tone) -> Run {
    Run {
        text: text.into(),
        tone,
        bold: true,
    }
}

/// A row of styled spans, the unit the right column and the detail are laid
/// out in before they are clipped into the grid.
type Line = Vec<Run>;

/// Clip `text` to `width` display columns, never splitting a wide glyph.
fn truncate(text: &str, width: u16) -> String {
    let limit = width as usize;
    if usize::from(visible_width(text)) <= limit {
        return text.to_string();
    }
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let advance = if ch == '\t' {
            TAB_WIDTH - (used % TAB_WIDTH)
        } else {
            unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if used + advance > limit {
            break;
        }
        used += advance;
        out.push(ch);
    }
    out
}

/// `text` in exactly `width` cells: padded with spaces, or cut.
fn fit(text: &str, width: u16) -> String {
    let cut = truncate(text, width);
    let used = usize::from(visible_width(&cut));
    let mut out = cut;
    out.push_str(&" ".repeat(usize::from(width).saturating_sub(used)));
    out
}

/// `left` and `right` in `width` cells, `right` flush with the edge; `left`
/// is cut first.
fn spread(left: &str, right: &str, width: u16) -> String {
    if right.is_empty() {
        return fit(left, width);
    }
    let right_width = visible_width(right);
    let left_room = width.saturating_sub(right_width).saturating_sub(1);
    format!("{} {}", fit(left, left_room), right)
}

/// Greedy wrap on spaces; a word longer than `width` is cut into pieces.
fn wrap(text: &str, width: u16) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let mut rest = word.to_string();
        loop {
            if rest.is_empty() {
                break;
            }
            let candidate = if current.is_empty() {
                visible_width(&rest)
            } else {
                visible_width(&current) + 1 + visible_width(&rest)
            };
            if candidate <= width {
                if !current.is_empty() {
                    current.push(' ');
                }
                current.push_str(&rest);
                break;
            }
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
                continue;
            }
            // A single word too long for a row: cut it and carry the tail.
            let head = truncate(&rest, width);
            if head.is_empty() {
                break;
            }
            let taken = head.chars().count();
            out.push(head);
            rest = rest.chars().skip(taken).collect();
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Write `runs` at `(x, y)`, clipped to `width` cells and to the screen.
///
/// Returns the column just past what was written.
fn put_runs(
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    runs: &[Run],
    palette: &Palette,
) -> u16 {
    let mut col = x;
    let limit = x.saturating_add(width);
    for span in runs {
        if col >= limit {
            break;
        }
        let room = limit - col;
        let text = truncate(&span.text, room);
        if text.is_empty() {
            continue;
        }
        let mut style = span.tone.style(palette);
        if span.bold {
            style = style.bolded();
        }
        screen.put(col, y, &text, &style);
        col = col.saturating_add(visible_width(&text));
    }
    col
}

/// Paint `workspace` into `screen`.
///
/// Rows are `title / tabs / goal / rule / needs-you... / body... / input /
/// hints`; the body takes whatever height is left, and the two footer rows are
/// never compressed (a clipped footer hides the key that gets the user out).
pub fn draw(workspace: &Workspace, palette: &Palette, screen: &mut Screen) -> Drawn {
    screen.clear();
    let width = screen.width();
    let height = screen.height();

    if width < MIN_WIDTH || height < MIN_HEIGHT {
        let msg = format!("aish fullscreen needs {MIN_WIDTH} columns and {MIN_HEIGHT} rows");
        screen.put(0, 0, &truncate(&msg, width), &palette.style(palette.error));
        return Drawn::default();
    }

    let mut scene = Scene::default();

    draw_title_bar(workspace, palette, screen, width);
    draw_tabs(workspace, palette, screen, width);
    draw_goal(workspace, palette, screen, width);
    screen.fill_row(0, 3, width, '─', &Tone::Chrome.style(palette));

    // Two footer rows: the input line and the key hints.
    let input_row = height - 2;
    let hint_row = height - 1;
    let mut row: u16 = 4;
    row = row.saturating_add(draw_needs_you(
        workspace, palette, screen, row, width, input_row,
    ));
    // One blank row between the strip and the body, even with no strip.
    row = row.saturating_add(1);
    let body_top = row.min(input_row);
    let body_height = input_row.saturating_sub(body_top);

    // Keep the selection inside the visible window by moving the scroll, never
    // the selection: the anchor is the id, the scroll is only the viewport.
    let mut workspace = workspace.clone();
    workspace.follow_selection(input_row.saturating_sub(body_top));

    let overflow = match workspace.tab {
        Tab::Tickets => draw_tickets(
            // The dashboard: compact ticket list on top, detail+output deck
            // below. `draw_tickets` scrolls internally.
            &workspace,
            palette,
            screen,
            body_top,
            body_height,
            &mut scene,
        ),
        Tab::Output => draw_output(&workspace, palette, screen, body_top, body_height),
        Tab::Log => draw_log(&workspace, palette, screen, body_top, body_height),
        Tab::Flow => draw_flow_page(
            &workspace,
            palette,
            screen,
            body_top,
            body_height,
            &mut scene,
        ),
    };

    // Toast: transient action feedback, one row above the input. Yellow for
    // success notes, red for refusals.
    if let Some(toast) = &workspace.toast {
        if input_row > 0 {
            let tone = if toast.starts_with("refused") || toast.starts_with("error") {
                Tone::Error
            } else {
                Tone::Warn
            };
            screen.put(
                0,
                input_row - 1,
                &truncate(toast, width.saturating_sub(4)),
                &tone.style(palette),
            );
        }
    }
    draw_input(&workspace, palette, screen, input_row);
    draw_hints(&workspace, palette, screen, width, hint_row);
    // The scene travels with the frame: the caller hands it to the motion layer,
    // which repaints exactly these cells and nothing else.
    Drawn { overflow, scene }
}

/// The `aish  name  ·  stage` title and the needs-you count with the clock.
fn draw_title_bar(workspace: &Workspace, palette: &Palette, screen: &mut Screen, width: u16) {
    let waiting = workspace.waiting_count();
    let mut right = String::new();
    if waiting > 0 {
        right.push_str(&format!("◆ {waiting} needs you  ·  "));
    }
    if !workspace.clock.is_empty() {
        right.push_str(&workspace.clock);
    }
    let right_style = if waiting > 0 {
        Tone::Warn.style(palette)
    } else {
        Tone::Dim.style(palette)
    };

    // The right segment keeps its air: two columns between it and the title so
    // "auth-refresh◆ 1 needs you" can never happen.
    let right_width = if right.is_empty() {
        0
    } else {
        visible_width(&right) + 2
    };
    let title_budget = width.saturating_sub(right_width);
    let mut title: Line = vec![bold("aish", Tone::Bright)];
    if !workspace.title.is_empty() {
        title.push(run("  ", Tone::Dim));
        title.push(run(workspace.title.as_str(), Tone::Accent));
    }
    let stage = workspace.current_stage_label();
    if !stage.is_empty() {
        title.push(run("  ·  ", Tone::Dim));
        title.push(run(stage, Tone::Bright));
    }
    put_runs(screen, 0, 0, title_budget, &title, palette);

    if !right.is_empty() {
        screen.put_right(width.saturating_sub(1), 0, &right, &right_style);
    }
}

/// `1 MISSION   2 AGENTS   3 TASKS   4 LOG`, the active one lit.
fn draw_tabs(workspace: &Workspace, palette: &Palette, screen: &mut Screen, width: u16) {
    let mut col = 1u16;
    for (index, tab) in Tab::ALL.iter().enumerate() {
        let label = format!("{} {}", index + 1, tab.label());
        let step = visible_width(&label) + TAB_GAP;
        if col.saturating_add(visible_width(&label)) > width {
            break;
        }
        let style = if *tab == workspace.tab {
            Tone::Accent.style(palette).bolded()
        } else {
            Tone::Dim.style(palette)
        };
        screen.put(col, 1, &label, &style);
        col = col.saturating_add(step);
    }
}

/// The goal, right-aligned and dim.
fn draw_goal(workspace: &Workspace, palette: &Palette, screen: &mut Screen, width: u16) {
    if workspace.goal.is_empty() {
        return;
    }
    let goal = truncate(&workspace.goal, width.saturating_sub(2));
    screen.put_right(width.saturating_sub(1), 2, &goal, &Tone::Dim.style(palette));
}

/// One warn-toned row per waiting agent, an `o Open window` key at the edge.
///
/// Returns the rows it used.
fn draw_needs_you(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    width: u16,
    bottom: u16,
) -> u16 {
    let mut row = top;
    for agent in workspace
        .agents
        .iter()
        .filter(|agent| agent.needs_attention || agent.state.waits_on_person())
    {
        if row >= bottom {
            break;
        }
        // The strip is not selectable; `o` acts on the main list's selection.
        // Naming the key here sent users to a different ticket's window, so
        // the row ends with the question instead — the answer path is `a` on
        // the selected row (the strip mirrors what the list already shows).
        let left = if agent.activity.is_empty() {
            format!("▌ ◆ {}waits on you", fit(&agent.name, 7))
        } else {
            format!(
                "▌ ◆ {}waits on you · {}",
                fit(&agent.name, 7),
                agent.activity
            )
        };
        screen.put(
            0,
            row,
            &truncate(&left, width.saturating_sub(1)),
            &Tone::Warn.style(palette),
        );
        row += 1;
    }
    row - top
}

// ---- the TICKETS tab --------------------------------------------------------

/// Split between the ticket list and the detail+output deck.
///
/// The list takes a bit over half; the deck below needs enough rows for the
/// detail fields and a few lines of output to be worth showing at all.
const LIST_SHARE: u16 = 55; // percent of the body height
/// Minimum list rows so three tickets stay visible on a short terminal.
const MIN_LIST_ROWS: u16 = 4;

/// The three-zone dashboard: every ticket in a compact top list, the selected
/// ticket's detail bottom-left and its live output bottom-right.
///
/// The zones are fixed — no page switching to see a worker's output while
/// still seeing who else is running. The list scrolls; the deck shows the
/// selection whatever row it sits on.
fn draw_tickets(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width();
    // Keep the selection inside the visible list by moving the scroll, never
    // the selection: the anchor is the id, the scroll is only the viewport.
    let mut workspace = workspace.clone();
    workspace.follow_selection(list_rows(height));

    let list_height = list_rows(height);
    let list_bottom = top.saturating_add(list_height);
    let overflow = draw_ticket_list(
        &workspace,
        palette,
        screen,
        top,
        list_height,
        list_bottom,
        scene,
    );

    // The split rule belongs to the deck: it is the line the two bottom zones
    // hang from, drawn even when the list is empty.
    let split_row = list_bottom.min(top.saturating_add(height.saturating_sub(1)));
    screen.fill_row(0, split_row, width, '─', &Tone::Chrome.style(palette));

    let deck_top = split_row.saturating_add(1);
    let deck_height = top.saturating_add(height).saturating_sub(deck_top);
    if deck_height == 0 {
        return overflow;
    }
    draw_deck(&workspace, palette, screen, deck_top, deck_height, width);
    overflow
}

/// List rows the body of `height` gives the top zone.
fn list_rows(height: u16) -> u16 {
    let body = height.saturating_sub(1); // the split rule takes one row
    let rows = body * LIST_SHARE / 100;
    rows.clamp(MIN_LIST_ROWS.min(body), body)
}

/// The top zone: one compact row per ticket, marker/glyph/id/title/worker/
/// state/elapsed, the selected one lit. Everything always visible.
fn draw_ticket_list(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    bottom: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width();
    draw_section("TICKETS", palette, screen, 0, top, width);
    let mut row = top.saturating_add(1);
    let mut needed = 0u16;

    for (index, agent) in workspace.agents.iter().enumerate() {
        if index < usize::from(workspace.scroll) {
            // Scrolled off the top; it still counts toward the overflow.
            needed += 1;
            continue;
        }
        let selected = index == workspace.selected;
        needed += 1;
        if row >= bottom {
            continue;
        }
        let line = ticket_row(agent, selected, width);
        put_runs(screen, 0, row, width, &line, palette);
        // A running row's glyph turns; a waiting row breathes: it is the panel
        // asking. The layout picks the cells, the motion layer repaints them.
        if agent.state == AgentState::Running {
            scene.spins.push(Slot {
                points: vec![(1, row)],
                seed: seed_of(&agent.id),
                tone: agent.state.tone(),
            });
        }
        if agent.state.waits_on_person() {
            scene.breathes.push(Slot {
                points: vec![(1, row), (3, row)],
                seed: seed_of(&agent.id),
                tone: agent.state.tone(),
            });
        }
        row += 1;
    }
    needed.saturating_sub(height.saturating_sub(1))
}

/// One ticket's compact summary: `▸ glyph id title worker state elapsed`.
fn ticket_row(agent: &AgentLine, selected: bool, width: u16) -> Line {
    let marker = if selected { "▸" } else { " " };
    let state = agent.state.phrase();
    // The trailing columns are fixed-width so the title gets whatever is left:
    // the widest phrase (`waits·blocked`) fits the state column, and the id
    // column holds the `tk-…` ids the shell prints.
    let elapsed_width = 6u16;
    let state_width = 14u16;
    let worker_width = 10u16;
    let elapsed = fit(&truncate(&agent.elapsed, elapsed_width), elapsed_width);
    let state_cell = fit(state, state_width);
    let worker = fit(&truncate(&agent.worker, worker_width), worker_width);
    let fixed = 2 // marker + space
        + 2 // glyph + space
        + 10 // id + space
        + worker_width
        + 1
        + state_width
        + 1
        + elapsed_width;
    let title_width = width.saturating_sub(fixed).max(4);
    let title = fit(&agent.name, title_width);
    vec![
        run(format!("{marker} "), Tone::Accent),
        run(format!("{} ", agent.state.glyph()), agent.state.tone()),
        run(format!("{:>9} ", agent.id), Tone::Dim),
        run(title, Tone::Bright),
        run(format!(" {worker}"), Tone::Violet),
        run(format!(" {state_cell}"), agent.state.tone()),
        run(format!(" {elapsed}"), Tone::Dim),
    ]
}

/// The bottom deck: the selected ticket's detail on the left, its live output
/// on the right. Two views of one ticket, no page switch between them.
fn draw_deck(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    width: u16,
) {
    let detail_w = deck_detail_width(width);
    let bottom = top.saturating_add(height);

    draw_section(
        "DETAIL",
        palette,
        screen,
        0,
        top,
        detail_w.saturating_sub(1),
    );
    // The divider column the two zones share.
    for row in top..bottom {
        screen.put(
            detail_w.saturating_sub(1),
            row,
            "│",
            &Tone::Chrome.style(palette),
        );
    }
    draw_section("OUTPUT · live", palette, screen, detail_w, top, width);

    let body_top = top.saturating_add(1);
    if let Some(agent) = workspace.selected_agent() {
        draw_detail_fields(
            workspace,
            agent,
            palette,
            screen,
            body_top,
            detail_w.saturating_sub(1),
            bottom,
        );
    }
    draw_output_lines(
        workspace, palette, screen, body_top, detail_w, width, bottom,
    );
}

/// Columns the detail zone takes; the output zone gets the rest.
fn deck_detail_width(width: u16) -> u16 {
    width * 45 / 100
}

/// The detail fields of the selected ticket, in the left zone.
fn draw_detail_fields(
    workspace: &Workspace,
    agent: &AgentLine,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    width: u16,
    bottom: u16,
) {
    let mut row = top;
    let mut field = |row: &mut u16, name: &str, text: &str, tone: Tone| {
        if text.is_empty() {
            return;
        }
        let room = width.saturating_sub(DETAIL_VALUE_COLUMN).max(8);
        for (offset, part) in wrap(text, room).into_iter().take(2).enumerate() {
            if *row >= bottom {
                return;
            }
            let label = if offset == 0 {
                format!(" {name}")
            } else {
                String::new()
            };
            let line = vec![
                run(fit(&label, DETAIL_VALUE_COLUMN), Tone::Dim),
                run(part, tone),
            ];
            put_runs(screen, 0, *row, width, &line, palette);
            *row += 1;
        }
    };

    let worker = if agent.worker.is_empty() {
        "not dispatched yet".to_string()
    } else {
        agent.worker.clone()
    };
    field(&mut row, "worker", &worker, Tone::AccentBright);
    let index = workspace.selected;
    if agent.state.waits_on_person() {
        field(&mut row, "question", &agent.activity, Tone::Warn);
    } else if !agent.activity.is_empty() {
        field(&mut row, "report", &agent.activity, Tone::Bright);
    }
    if !agent.goal.is_empty() {
        field(&mut row, "goal", &agent.goal, Tone::Dim);
    }
    let waits_on = workspace
        .prerequisites_of(index)
        .iter()
        .filter_map(|parent| workspace.agents.get(*parent))
        .map(|parent| parent.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if !waits_on.is_empty() {
        field(&mut row, "after", &waits_on, Tone::Dim);
    }
    // The state column the compact row has no room to spell out.
    field(&mut row, "state", agent.state.phrase(), Tone::Dim);
    field(&mut row, "elapsed", &agent.elapsed, Tone::Dim);
}

/// The output zone: the selected ticket's recent worker output, newest last,
/// with the live cursor under it. Blank when the ticket has not spoken.
fn draw_output_lines(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    x: u16,
    width: u16,
    bottom: u16,
) {
    let mut row = top;
    for text in &workspace.window {
        if row >= bottom {
            break;
        }
        screen.put(
            x + 1,
            row,
            &truncate(text, width.saturating_sub(x + 2)),
            &Tone::Bright.style(palette),
        );
        row += 1;
    }
    if row < bottom && !workspace.window.is_empty() {
        screen.put(x + 1, row, "▌", &Tone::Accent.style(palette).bolded());
    }
}

/// The OUTPUT tab: the selected ticket's worker output. R2 fills it; the frame
/// and the heading exist so the tab is reachable without a panic.
fn draw_output(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
) -> u16 {
    let width = screen.width();
    let who = workspace
        .selected_agent()
        .map(|agent| format!("{} · {}", agent.id, agent.name))
        .unwrap_or_else(|| "no ticket selected".to_string());
    draw_section("OUTPUT", palette, screen, 0, top, width);
    screen.put(
        1,
        top.saturating_add(1),
        &truncate(&who, width.saturating_sub(2)),
        &Tone::Dim.style(palette),
    );
    // The tail that fits, newest last: a page of the same stream the deck
    // shows, with room to actually read it.
    let first_line = top.saturating_add(2);
    let rows = height.saturating_sub(2) as usize;
    let skip = workspace.window.len().saturating_sub(rows);
    let mut row = first_line;
    for text in workspace.window.iter().skip(skip) {
        if row >= top.saturating_add(height) {
            break;
        }
        screen.put(
            1,
            row,
            &truncate(text, width.saturating_sub(2)),
            &Tone::Bright.style(palette),
        );
        row += 1;
    }
    if row < top.saturating_add(height) && !workspace.window.is_empty() {
        screen.put(1, row, "▌", &Tone::Accent.style(palette).bolded());
    }
    skip as u16
}

/// The FLOW tab: the dependency diagram, read-only, nothing else on the page.
fn draw_flow_page(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width();
    let flow = layout_flow(workspace, width);
    let bottom = top.saturating_add(height);
    blit_flow(&flow, screen, palette, 0, top, bottom);
    register_flow_scene(workspace, &flow, 0, top, bottom, scene);
    flow.height.saturating_sub(height)
}
/// `─ TITLE ────────` in chrome, `width` cells wide.
fn draw_section(label: &str, palette: &Palette, screen: &mut Screen, x: u16, row: u16, width: u16) {
    let head = format!("─ {label} ");
    let rest = "─".repeat(usize::from(width.saturating_sub(visible_width(&head))));
    screen.put(
        x,
        row,
        &format!("{head}{rest}"),
        &Tone::Chrome.style(palette),
    );
}

// ---- the flow ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlowCell {
    ch: char,
    tone: Tone,
}

/// A character canvas for the flow: signs are merged where wires meet, so two
/// edges sharing a stem read as one junction.
#[derive(Debug, Clone)]
struct FlowCanvas {
    width: u16,
    height: u16,
    cells: Vec<FlowCell>,
}

impl FlowCanvas {
    fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            cells: vec![
                FlowCell {
                    ch: ' ',
                    tone: Tone::Chrome,
                };
                usize::from(width) * usize::from(height)
            ],
        }
    }

    fn cell(&self, row: u16, col: u16) -> Option<&FlowCell> {
        if row >= self.height || col >= self.width {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.width) + usize::from(col))
    }

    fn cell_mut(&mut self, row: u16, col: u16) -> Option<&mut FlowCell> {
        if row >= self.height || col >= self.width {
            return None;
        }
        self.cells
            .get_mut(usize::from(row) * usize::from(self.width) + usize::from(col))
    }

    fn put(&mut self, row: u16, col: u16, text: &str, tone: Tone) {
        let mut x = col;
        for ch in text.chars() {
            let width = unicode_width::UnicodeWidthChar::width(ch)
                .unwrap_or(0)
                .max(1) as u16;
            if let Some(cell) = self.cell_mut(row, x) {
                *cell = FlowCell { ch, tone };
            }
            x = x.saturating_add(width);
        }
    }

    /// Put a sign, merging it with whatever wire is already there.
    fn wire(&mut self, row: u16, col: u16, text: &str, tone: Tone) {
        let mut x = col;
        for ch in text.chars() {
            let merged = match (self.cell(row, x).map(|cell| cell.ch), directions(ch)) {
                (Some(old), Some(next)) => directions(old).map_or(ch, |old| {
                    let bits: String = old
                        .chars()
                        .zip(next.chars())
                        .map(|(a, b)| if a == '1' || b == '1' { '1' } else { '0' })
                        .collect();
                    joint(&bits).unwrap_or(ch)
                }),
                _ => ch,
            };
            if let Some(cell) = self.cell_mut(row, x) {
                *cell = FlowCell { ch: merged, tone };
            }
            x = x.saturating_add(1);
        }
    }

    /// Replace the shapes on a path with their dashed forms, keeping the tone.
    fn dash(&mut self, path: &[(u16, u16)]) {
        for (row, col) in path {
            if let Some(cell) = self.cell_mut(*row, *col) {
                cell.ch = match cell.ch {
                    '│' => '╎',
                    '─' => '╌',
                    '└' => '╰',
                    '┌' => '╭',
                    other => other,
                };
            }
        }
    }

    fn box_frame(&mut self, row: u16, col: u16, width: u16, height: u16, tone: Tone, double: bool) {
        if width < 2 || height < 2 {
            return;
        }
        let (tl, tr, bl, br, hz, vt) = if double {
            ('╔', '╗', '╚', '╝', '═', '║')
        } else {
            ('╭', '╮', '╰', '╯', '─', '│')
        };
        let right = col + width - 1;
        let bottom = row + height - 1;
        self.put(row, col, &tl.to_string(), tone);
        self.put(row, right, &tr.to_string(), tone);
        self.put(bottom, col, &bl.to_string(), tone);
        self.put(bottom, right, &br.to_string(), tone);
        for x in (col + 1)..right {
            self.put(row, x, &hz.to_string(), tone);
            self.put(bottom, x, &hz.to_string(), tone);
        }
        for y in (row + 1)..bottom {
            self.put(y, col, &vt.to_string(), tone);
            self.put(y, right, &vt.to_string(), tone);
        }
    }
}

/// Which of up / down / left / right a sign reaches.
fn directions(ch: char) -> Option<&'static str> {
    Some(match ch {
        '│' | '╎' => "1100",
        '─' | '╌' => "0011",
        '└' | '╰' => "1001",
        '┘' => "1010",
        '┌' | '╭' => "0101",
        '┐' => "0110",
        '├' => "1101",
        '┤' => "1110",
        '┼' => "1111",
        '┴' => "1011",
        '┬' => "0111",
        _ => return None,
    })
}

/// The sign reaching exactly these directions.
fn joint(bits: &str) -> Option<char> {
    Some(match bits {
        "1100" | "1000" | "0100" => '│',
        "0011" | "0010" | "0001" => '─',
        "1101" => '├',
        "1110" => '┤',
        "1111" => '┼',
        "1011" => '┴',
        "0111" => '┬',
        "1001" => '└',
        "1010" => '┘',
        "0101" => '┌',
        "0110" => '┐',
        _ => return None,
    })
}

#[derive(Debug, Clone)]
struct Flow {
    canvas: FlowCanvas,
    height: u16,
    /// Where each agent's box ended up, in canvas coordinates.
    ///
    /// The scene registration needs it: only the layout knows which cells a box
    /// owns, and the motion layer is not allowed to guess positions.
    boxes: Vec<PlacedBox>,
}

/// One agent's box, as the flow placed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlacedBox {
    index: usize,
    row: u16,
    col: u16,
    width: u16,
    height: u16,
}

/// Depth-first walk: the node, then its children.
fn walk_order(index: usize, children: &[Vec<usize>], seen: &mut [bool], order: &mut Vec<usize>) {
    if index >= seen.len() || seen[index] {
        return;
    }
    seen[index] = true;
    order.push(index);
    for child in &children[index] {
        walk_order(*child, children, seen, order);
    }
}

/// Lay the FLOW out as a dependency tree, then blit it.
fn layout_flow(workspace: &Workspace, width: u16) -> Flow {
    let count = workspace.agents.len();
    let box_width = FLOW_BOX.min(width.saturating_sub(FLOW_INDENT)).max(12);
    let is_reviewer = |index: usize| !workspace.reviews_of(index).is_empty();

    // The first prerequisite that is itself a builder is the parent; the rest
    // are cross-links the tree cannot show without cycles.
    let mut parent: Vec<Option<usize>> = vec![None; count];
    for (index, slot) in parent.iter_mut().enumerate() {
        if is_reviewer(index) {
            continue;
        }
        *slot = workspace
            .prerequisites_of(index)
            .iter()
            .copied()
            .find(|p| *p < count && *p != index && !is_reviewer(*p));
    }

    // Depth by relaxation, bounded so a cycle cannot grow the canvas.
    let mut depth = vec![0u16; count];
    for _ in 0..count {
        let mut changed = false;
        for index in 0..count {
            if is_reviewer(index) {
                continue;
            }
            if let Some(p) = parent[index] {
                let next = (depth[p] + 1).min(FLOW_MAX_DEPTH);
                if next > depth[index] {
                    depth[index] = next;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Depth-first, so a dependent's box sits under its prerequisite's.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut roots: Vec<usize> = Vec::new();
    for (index, parent) in parent.iter().enumerate() {
        if is_reviewer(index) {
            continue;
        }
        match parent {
            Some(p) => children[*p].push(index),
            None => roots.push(index),
        }
    }
    let mut order = Vec::with_capacity(count);
    let mut seen = vec![false; count];
    for root in roots.iter().copied() {
        walk_order(root, &children, &mut seen, &mut order);
    }
    for index in 0..count {
        if !is_reviewer(index) {
            walk_order(index, &children, &mut seen, &mut order);
        }
    }

    let levels = width
        .saturating_sub(box_width + FLOW_INDENT)
        .wrapping_div(FLOW_STEP.max(1));
    let col_of = |depth: u16| FLOW_INDENT + depth.min(levels) * FLOW_STEP;

    let mut height = FLOW_ORCH + (order.len() as u16).saturating_mul(FLOW_SLOT);
    let reviewers: Vec<usize> = (0..count).filter(|index| is_reviewer(*index)).collect();
    if !reviewers.is_empty() {
        height = height.saturating_add(FLOW_SLOT);
    }
    let mut canvas = FlowCanvas::new(width, height.max(FLOW_ORCH + 1));

    // The orchestrator heads the tree.
    canvas.box_frame(0, 0, box_width, FLOW_ORCH, Tone::Chrome, false);
    canvas.put(1, 2, "● orchestrator", Tone::Bright);

    let mut placed: Vec<Option<(u16, u16)>> = vec![None; count];
    let mut boxes: Vec<PlacedBox> = Vec::new();
    for (slot, index) in order.iter().copied().enumerate() {
        let row = FLOW_ORCH + slot as u16 * FLOW_SLOT;
        let col = col_of(depth[index]);
        if let Some(placed_box) = place_box(workspace, &mut canvas, index, row, col, box_width, "")
        {
            boxes.push(placed_box);
        }
        placed[index] = Some((row, col));
    }

    // A dependent hangs off its prerequisite: down from that box, then into
    // this one's middle row, dashed while the prerequisite is not done.
    for index in order.iter().copied() {
        let Some(p) = parent[index] else {
            continue;
        };
        let (Some((parent_row, parent_col)), Some((row, col))) = (placed[p], placed[index]) else {
            continue;
        };
        let mid = row + 2;
        let edge = (parent_col + 2).min(col.saturating_sub(2));
        let mut path = Vec::new();
        for r in (parent_row + FLOW_HEIGHT)..mid {
            path.push((r, edge));
        }
        let mut signed = Vec::new();
        for (r, c) in path.iter().copied() {
            canvas.wire(r, c, "│", Tone::Chrome);
            signed.push((r, c));
        }
        canvas.wire(mid, edge, "└", Tone::Chrome);
        signed.push((mid, edge));
        for c in (edge + 1)..col.saturating_sub(1) {
            canvas.wire(mid, c, "─", Tone::Chrome);
            signed.push((mid, c));
        }
        canvas.put(mid, col.saturating_sub(1), "▶", Tone::Chrome);

        if workspace.agents.get(p).map(|a| a.state) != Some(AgentState::Done) {
            canvas.dash(&signed);
        }
        let label = format!("after {}", workspace.agents[p].name);
        canvas.put(row.saturating_sub(1), col, &label, Tone::Dim);
    }

    // The trunk: from under the orchestrator to every role that starts at once.
    let root_rows: Vec<u16> = roots
        .iter()
        .filter_map(|index| placed[*index].map(|(row, _)| row + 2))
        .collect();
    if let (Some(last), true) = (root_rows.iter().copied().max(), !root_rows.is_empty()) {
        canvas.wire(FLOW_ORCH - 1, 2, "┬", Tone::Chrome);
        for r in FLOW_ORCH..last {
            canvas.wire(r, 2, "│", Tone::Chrome);
        }
        for mid in root_rows {
            canvas.wire(mid, 2, if mid == last { "└" } else { "├" }, Tone::Chrome);
            canvas.wire(mid, 3, "─", Tone::Chrome);
            canvas.put(mid, FLOW_INDENT - 1, "▶", Tone::Chrome);
        }
    }

    // Reviewers sit in a lane to the right of the widest box, joined to each
    // branch they review; without room they stack below the tree.
    if let Some(&reviewer) = reviewers.first() {
        let right = placed
            .iter()
            .flatten()
            .map(|(_, col)| col + box_width)
            .max()
            .unwrap_or(box_width);
        let spine = right + 2;
        let lane_width = FLOW_BOX.min(24).min(width.saturating_sub(spine + 4));
        let side = lane_width >= 16 && spine + 4 < width;
        if side {
            let sources: Vec<(usize, u16)> = workspace
                .reviews_of(reviewer)
                .iter()
                .copied()
                .filter_map(|source| {
                    placed
                        .get(source)
                        .copied()
                        .flatten()
                        .map(|(row, _)| (source, row + 2))
                })
                .collect();
            let rows: Vec<u16> = sources.iter().map(|(_, row)| *row).collect();
            let reviewer_mid = if rows.is_empty() {
                FLOW_ORCH + 2
            } else {
                let lo = rows.iter().copied().min().unwrap_or(FLOW_ORCH);
                let hi = rows.iter().copied().max().unwrap_or(FLOW_ORCH);
                (lo + hi) / 2
            };
            for (source, at) in &sources {
                let Some((_, source_col)) = placed[*source] else {
                    continue;
                };
                let done = matches!(
                    workspace.agents.get(*source).map(|a| a.state),
                    Some(AgentState::Done) | Some(AgentState::Running)
                );
                let tone = if done { Tone::Ok } else { Tone::Chrome };
                for c in (source_col + box_width)..spine {
                    canvas.wire(*at, c, "─", tone);
                }
                canvas.wire(
                    *at,
                    spine,
                    if *at < reviewer_mid {
                        "┐"
                    } else if *at > reviewer_mid {
                        "┘"
                    } else {
                        "─"
                    },
                    tone,
                );
                if *at != reviewer_mid {
                    let (lo, hi) = if *at < reviewer_mid {
                        (*at, reviewer_mid)
                    } else {
                        (reviewer_mid, *at)
                    };
                    for r in (lo + 1)..hi {
                        canvas.wire(r, spine, "│", tone);
                    }
                    canvas.wire(
                        reviewer_mid,
                        spine,
                        if *at < reviewer_mid { "└" } else { "┌" },
                        tone,
                    );
                }
                canvas.wire(reviewer_mid, spine + 1, "──", tone);
                canvas.put(reviewer_mid, spine + 3, "▶", tone);
            }
            let row = reviewer_mid.saturating_sub(2);
            if let Some(placed_box) = place_box(
                workspace,
                &mut canvas,
                reviewer,
                row,
                spine + 4,
                lane_width,
                "",
            ) {
                boxes.push(placed_box);
            }
        } else {
            let row = FLOW_ORCH + order.len() as u16 * FLOW_SLOT;
            let note = format!(
                "reviews {} as each lands",
                workspace
                    .reviews_of(reviewer)
                    .iter()
                    .filter_map(|index| workspace.agents.get(*index))
                    .map(|agent| agent.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if let Some(placed_box) = place_box(
                workspace,
                &mut canvas,
                reviewer,
                row,
                FLOW_INDENT,
                box_width,
                &note,
            ) {
                boxes.push(placed_box);
            }
        }
    }

    // The canvas was built tall enough for the reviewer's lane; trim it to
    // the last row that carries anything so the detail follows the diagram
    // instead of a field of blank rows.
    let used = (0..canvas.height)
        .rev()
        .find(|row| {
            (0..canvas.width).any(|col| canvas.cell(*row, col).is_some_and(|cell| cell.ch != ' '))
        })
        .map(|row| row + 1)
        .unwrap_or(FLOW_ORCH);

    Flow {
        height: used,
        canvas,
        boxes,
    }
}

/// Draw one agent's box: its name and state cut across the interior, then its
/// activity and elapsed time.
fn place_box(
    workspace: &Workspace,
    canvas: &mut FlowCanvas,
    index: usize,
    row: u16,
    col: u16,
    width: u16,
    note: &str,
) -> Option<PlacedBox> {
    let agent = workspace.agents.get(index)?;
    let selected = index == workspace.selected;
    let tone = agent.state.tone();
    // The border is drawn in the state's colour; the motion layer repaints the
    // selected box's border as a travelling gradient. Selection is also marked
    // structurally (a double frame), so the still frame shows it too.
    let border = if agent.state == AgentState::Queued {
        Tone::Chrome
    } else {
        tone
    };
    canvas.box_frame(row, col, width, FLOW_HEIGHT, border, selected);
    let inner = width.saturating_sub(4);
    let head = spread(
        &format!("{} {}", agent.state.glyph(), agent.name),
        agent.state.phrase(),
        inner,
    );
    canvas.put(row + 1, col + 2, &truncate(&head, inner), tone);
    canvas.put(
        row + 2,
        col + 2,
        &truncate(&agent.activity, inner),
        Tone::Dim,
    );
    let third = if note.is_empty() {
        truncate(&agent.elapsed, inner)
    } else {
        truncate(note, inner)
    };
    canvas.put(
        row + 3,
        col + 2,
        &third,
        if note.is_empty() {
            Tone::Chrome
        } else {
            Tone::Dim
        },
    );
    Some(PlacedBox {
        index,
        row,
        col,
        width,
        height: FLOW_HEIGHT,
    })
}

/// Register the flow diagram's spinners and the selection ring.
///
/// The ring is walked in the order a pen would draw the box — top edge, right,
/// bottom, left — because the motion layer advances along that order to make the
/// colour travel rather than flicker.
fn register_flow_scene(
    workspace: &Workspace,
    flow: &Flow,
    x: u16,
    y: u16,
    bottom: u16,
    scene: &mut Scene,
) {
    for one in &flow.boxes {
        let screen_row = y + one.row;
        if screen_row >= bottom {
            continue;
        }
        let Some(agent) = workspace.agents.get(one.index) else {
            continue;
        };
        let seed = seed_of(&agent.id);
        // The box's own head glyph, one row in and two columns past the border.
        if agent.state == AgentState::Running {
            let head = (x + one.col + 2, screen_row + 1);
            if head.0 < x + flow.canvas.width && head.1 < bottom {
                scene.spins.push(Slot {
                    points: vec![head],
                    seed,
                    tone: agent.state.tone(),
                });
            }
        }
        if one.index != workspace.selected {
            continue;
        }
        let left = x + one.col;
        let right = left + one.width.saturating_sub(1);
        let top = screen_row;
        let bottom_edge = screen_row + one.height.saturating_sub(1);
        if bottom_edge >= bottom {
            continue;
        }
        let mut points = Vec::new();
        for column in left..=right {
            points.push((column, top));
        }
        for row in (top + 1)..bottom_edge {
            points.push((right, row));
        }
        for column in (left..=right).rev() {
            points.push((column, bottom_edge));
        }
        for row in ((top + 1)..bottom_edge).rev() {
            points.push((left, row));
        }
        scene.ring = Some(Slot {
            points,
            seed: SELECTION_SLOT_SEED,
            tone: Tone::Accent,
        });
    }
}

/// A fixed phase for the selection's own effects, so it never shares one with a
/// row: they are different things and should not pulse together.
const SELECTION_SLOT_SEED: u64 = u64::MAX;

/// Copy the flow canvas onto the screen, stopping at `bottom`.
fn blit_flow(flow: &Flow, screen: &mut Screen, palette: &Palette, x: u16, y: u16, bottom: u16) {
    for row in 0..flow.height {
        let screen_row = y + row;
        if screen_row >= bottom {
            break;
        }
        for col in 0..flow.canvas.width {
            let Some(cell) = flow.canvas.cell(row, col) else {
                continue;
            };
            if cell.ch == ' ' {
                continue;
            }
            screen.put(
                x + col,
                screen_row,
                &cell.ch.to_string(),
                &cell.tone.style(palette),
            );
        }
    }
}

/// The event stream, timestamp first.
fn draw_log(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
) -> u16 {
    let width = screen.width();
    let mut row = top;
    for entry in &workspace.log {
        if row >= top + height {
            break;
        }
        screen.put(1, row, &entry.at, &Tone::Chrome.style(palette));
        screen.put(
            8,
            row,
            &truncate(&entry.text, width.saturating_sub(9)),
            &Tone::Bright.style(palette),
        );
        row += 1;
    }
    row.saturating_sub(top + height)
}

// ---- the footer -------------------------------------------------------------

/// The composer line: a prompt, the draft, and the context gauge at the edge.
fn draw_input(workspace: &Workspace, palette: &Palette, screen: &mut Screen, row: u16) {
    let (prompt, tone) = match workspace.composer {
        Composer::Closed => ("❯", Tone::Accent),
        Composer::Answer => ("answer❯", Tone::Warn),
        Composer::Say => ("say❯", Tone::Accent),
    };
    screen.put(0, row, prompt, &tone.style(palette));
    if let Some(draft) = &workspace.draft {
        let start = visible_width(prompt) + 1;
        screen.put(
            start,
            row,
            &truncate(draft, screen.width().saturating_sub(start + 12)),
            &Tone::Bright.style(palette),
        );
    }
    let ctx = format!("ctx {}%", workspace.context_percent);
    screen.put_right(
        screen.width().saturating_sub(1),
        row,
        &ctx,
        &Tone::Dim.style(palette),
    );
}

/// The key hints: only the keys that apply to what is selected.
///
/// The list is assembled by priority rather than joined wholesale, so a narrow
/// terminal drops the least useful hint instead of cutting `q close` off the
/// right edge — the key that gets the user out must survive.
fn draw_hints(workspace: &Workspace, palette: &Palette, screen: &mut Screen, width: u16, row: u16) {
    let style = Tone::Chrome.style(palette);
    if workspace.composer != Composer::Closed {
        let hints = "type a message   ⏎ send   Esc cancel";
        screen.put(1, row, &truncate(hints, width.saturating_sub(2)), &style);
        return;
    }

    // Only offer the keys that apply to the selected row: showing "a answer"
    // on a row with no question teaches the user that keys silently do nothing.
    let selected = workspace.selected_agent();
    let mut parts: Vec<&str> = vec!["↑↓ select"];
    if selected.is_some_and(|a| a.state == AgentState::Waits(WaitKind::Answer)) {
        parts.push("a answer");
    }
    if selected.is_some() {
        parts.push("s say");
    }
    if selected.is_some_and(|a| a.retryable) {
        parts.push("r retry");
    }
    if selected.is_some_and(|a| !a.state.ended()) {
        parts.push("x stop");
    }
    if selected.is_some() {
        parts.push("⏎ detail");
        parts.push("o output");
    }
    if workspace.confirm_stop {
        parts.push("x again confirms");
    }
    parts.push("? help");
    parts.push("PgUp/PgDn page");
    parts.push("Tab tabs");
    parts.push("1-4 tab");

    // Fit by priority: the way out is reserved first, then the hints in the
    // order they are offered, so a narrow row drops the last hint rather than
    // cutting `q close` off the right edge.
    let room = usize::from(width.saturating_sub(2));
    let mut out: Vec<&str> = Vec::new();
    let mut used = "q close".len();
    out.push("q close");
    for part in parts {
        let step = part.len() + 3;
        if used + step > room {
            continue;
        }
        used += step;
        out.push(part);
    }
    // Back into reading order, with the way out last.
    let exit = out.remove(0);
    out.push(exit);
    if out.is_empty() {
        return;
    }
    screen.put(1, row, &out.join("   "), &style);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> Palette {
        Palette::default()
    }

    fn agent(id: &str, name: &str, state: AgentState, activity: &str) -> AgentLine {
        AgentLine {
            id: id.to_string(),
            name: name.to_string(),
            state,
            activity: activity.to_string(),
            elapsed: "0:42".to_string(),
            retryable: false,
            worker: "aish".to_string(),
            needs_attention: state.waits_on_person(),
            goal: String::new(),
        }
    }

    /// Four tickets in the states the design table exercises.
    fn sample() -> Workspace {
        Workspace {
            title: "auth-refresh".to_string(),
            goal: "Rotate tokens on every use".to_string(),
            agents: vec![
                agent(
                    "tk-3",
                    "fix the parser",
                    AgentState::Running,
                    "reading input.rs",
                ),
                agent(
                    "tk-1",
                    "rotate tokens",
                    AgentState::Waits(WaitKind::Answer),
                    "Trust this folder?",
                ),
                agent("tk-2", "write tests", AgentState::Done, "3 tests pass"),
                agent("tk-4", "migrate config", AgentState::Queued, ""),
            ],
            stages: Vec::new(),
            tasks: Vec::new(),
            log: vec![LogLine {
                at: "12:07".to_string(),
                text: "dispatched fix the parser".to_string(),
            }],
            clock: "12:07".to_string(),
            context_percent: 42,
            selected: 0,
            selected_id: Some("tk-3".to_string()),
            expanded: false,
            scroll: 0,
            confirm_stop: false,
            tab: Tab::Tickets,
            draft: None,
            draft_cursor: 0,
            composer: Composer::Closed,
            prerequisites: Vec::new(),
            reviews: Vec::new(),
            window: Vec::new(),
            toast: None,
        }
    }

    fn row_text(screen: &Screen, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| match screen.cell(x, y) {
                Some(cell) if !cell.ch.is_empty() => cell.ch.clone(),
                _ => " ".to_string(),
            })
            .collect()
    }

    fn render(workspace: &Workspace, width: u16, height: u16) -> Screen {
        let mut screen = Screen::new(width, height);
        draw(workspace, &palette(), &mut screen);
        screen
    }

    #[test]
    fn too_small_a_screen_draws_one_message() {
        let mut screen = Screen::new(30, 8);
        draw(&sample(), &palette(), &mut screen);
        let text = row_text(&screen, 0, 30);
        assert!(text.contains("40 colum"), "message clipped away: {text:?}");
        assert!(row_text(&screen, 1, 30).trim().is_empty());
    }

    #[test]
    fn golden_rows_at_110_columns() {
        let screen = render(&sample(), 110, 24);

        let title = row_text(&screen, 0, 110);
        assert!(title.starts_with("aish  auth-refresh"), "{title:?}");
        assert!(
            title.trim_end().ends_with("◆ 1 needs you  ·  12:07"),
            "{title:?}"
        );
        assert_eq!(
            row_text(&screen, 1, 110).trim_end(),
            " 1 TICKETS   2 OUTPUT   3 LOG   4 FLOW"
        );
        assert_eq!(row_text(&screen, 3, 110), "─".repeat(110));

        // The first ticket row: marker, glyph, id, title, worker, state, elapsed.
        // One needs-you strip row plus the blank row push the body to row 6;
        // row 6 is the TICKETS section head, the first ticket row 7.
        assert!(
            row_text(&screen, 6, 110).starts_with("─ TICKETS "),
            "{:?}",
            row_text(&screen, 6, 110)
        );
        let first = row_text(&screen, 7, 110);
        assert!(
            first.starts_with("▸ ● ") && first.contains("tk-3"),
            "{first:?}"
        );
        assert!(first.contains("fix the parser"), "{first:?}");
        assert!(first.contains("running"), "{first:?}");
        assert!(first.trim_end().ends_with("0:42"), "{first:?}");
    }

    #[test]
    fn each_ticket_row_shows_id_worker_state_elapsed() {
        let screen = render(&sample(), 110, 24);
        let rows: Vec<String> = (6..11).map(|y| row_text(&screen, y, 110)).collect();
        let joined = rows.join("\n");
        for id in ["tk-3", "tk-1", "tk-2", "tk-4"] {
            assert!(joined.contains(id), "{id} missing: {joined}");
        }
        assert!(joined.contains("waits·answer"), "{joined}");
        assert!(joined.contains("done"), "{joined}");
        assert!(joined.contains("queued"), "{joined}");
    }

    #[test]
    fn state_table_matches_the_design() {
        for (state, glyph, phrase, tone) in [
            (AgentState::Queued, '○', "queued", Tone::Dim),
            (AgentState::Running, '●', "running", Tone::Accent),
            (
                AgentState::Waits(WaitKind::Answer),
                '◆',
                "waits·answer",
                Tone::Warn,
            ),
            (
                AgentState::Waits(WaitKind::Review),
                '◆',
                "waits·review",
                Tone::Warn,
            ),
            (
                AgentState::Waits(WaitKind::Blocked),
                '◆',
                "waits·blocked",
                Tone::Warn,
            ),
            (
                AgentState::Waits(WaitKind::Failed),
                '◆',
                "waits·failed",
                Tone::Warn,
            ),
            (AgentState::Blocked, '✗', "blocked", Tone::Error),
            (AgentState::Failed, '✗', "failed", Tone::Error),
            (AgentState::Done, '✓', "done", Tone::Ok),
            (AgentState::Stopped, '■', "stopped", Tone::Dim),
            (AgentState::Idle, '○', "idle", Tone::Dim),
        ] {
            assert_eq!(state.look(), (glyph, tone), "{state:?}");
            assert_eq!(state.phrase(), phrase, "{state:?}");
        }
    }

    #[test]
    fn selection_is_anchored_on_the_id_across_a_reorder() {
        let mut workspace = sample();
        workspace.selected_id = Some("tk-4".to_string());
        workspace.selected = 3;
        // A needs-you ticket jumps to the top, shifting every index: tk-4
        // moves from row 3 to row 0.
        workspace.agents.rotate_right(1);
        workspace.reanchor_selection();
        assert_eq!(workspace.selected, 0, "tk-4 moved to the top");
        assert_eq!(workspace.selected_agent().unwrap().id, "tk-4");
    }

    #[test]
    fn a_vanished_id_falls_back_to_row_zero() {
        let mut workspace = sample();
        workspace.selected_id = Some("tk-gone".to_string());
        workspace.selected = 2;
        workspace.reanchor_selection();
        assert_eq!(workspace.selected, 0);
        assert_eq!(workspace.selected_id.as_deref(), Some("tk-3"));
    }

    #[test]
    fn stepping_updates_the_anchor() {
        let mut workspace = sample();
        workspace.step_selection(1);
        assert_eq!(workspace.selected_id.as_deref(), Some("tk-1"));
        workspace.step_selection(-2);
        assert_eq!(workspace.selected_id.as_deref(), Some("tk-3"));
        workspace.step_selection(-99);
        assert_eq!(workspace.selected, 0);
        workspace.step_selection(99);
        assert_eq!(workspace.selected, 3);
    }

    #[test]
    fn scroll_follows_the_selection() {
        let mut workspace = sample();
        workspace.scroll = 0;
        workspace.follow_selection(2);
        assert_eq!(workspace.scroll, 0);
        workspace.step_selection(3); // last of four, two visible
        workspace.follow_selection(2);
        assert_eq!(workspace.scroll, 2);
        workspace.step_selection(-3);
        workspace.follow_selection(2);
        assert_eq!(workspace.scroll, 0);
    }

    #[test]
    fn scrolled_rows_leave_the_top_and_the_overflow_is_reported() {
        let mut workspace = sample();
        // More tickets than the body can hold at 110x20 (12 body rows).
        for index in 0..20 {
            workspace.agents.push(agent(
                &format!("tk-x{index}"),
                &format!("ticket {index}"),
                AgentState::Queued,
                "",
            ));
            workspace.prerequisites.push(Vec::new());
            workspace.reviews.push(Vec::new());
        }
        workspace.reanchor_selection();
        // The list starts under the needs-you strip; 20+ rows overflow.
        let mut probe = Screen::new(110, 20);
        let drawn = draw(&workspace, &palette(), &mut probe);
        assert!(drawn.overflow > 0, "overflow not reported");
        // The selected row is the last visible one: follow_selection put it there.
        let screen = render(&workspace, 110, 20);
        let selected = workspace.selected_agent().unwrap().id.clone();
        let mut found = false;
        for y in 6..18 {
            if row_text(&screen, y, 110).contains(&selected) {
                found = true;
            }
        }
        assert!(found, "selected {selected} not visible after follow");
    }

    #[test]
    fn the_detail_zone_shows_the_selected_ticket_fields() {
        let screen = render(&sample(), 110, 24);
        let deck: Vec<String> = (14..22).map(|y| row_text(&screen, y, 110)).collect();
        let joined = deck.join("\n");
        assert!(joined.contains("─ DETAIL "), "{joined}");
        assert!(joined.contains("worker"), "{joined}");
        assert!(joined.contains("report"), "{joined}");
    }

    #[test]
    fn the_goal_field_comes_from_the_ticket_not_the_session() {
        let mut workspace = sample();
        workspace.goal = "session-wide goal line".to_string();
        workspace.agents[0].goal = "the ask the worker was given".to_string();
        let screen = render(&workspace, 110, 24);
        let deck: Vec<String> = (15..22).map(|y| row_text(&screen, y, 110)).collect();
        let joined = deck.join("\n");
        assert!(
            joined.contains("the ask the worker was given"),
            "the ticket's own goal missing: {joined}"
        );
        assert!(
            !joined.contains("session-wide goal line"),
            "the session goal leaked into the detail: {joined}"
        );
    }

    #[test]
    fn the_question_field_appears_for_a_waiting_row() {
        let mut workspace = sample();
        workspace.selected_id = Some("tk-1".to_string());
        workspace.reanchor_selection();
        let screen = render(&workspace, 110, 24);
        let deck: Vec<String> = (14..22).map(|y| row_text(&screen, y, 110)).collect();
        let joined = deck.join("\n");
        assert!(joined.contains("question"), "{joined}");
        assert!(joined.contains("Trust this folder?"), "{joined}");
    }

    #[test]
    fn the_output_zone_shows_the_selected_ticket_window() {
        let mut workspace = sample();
        workspace.window = vec![
            "[worker] start: fix the parser".to_string(),
            "read_file src/input.rs".to_string(),
        ];
        let screen = render(&workspace, 110, 24);
        let deck: Vec<String> = (15..22).map(|y| row_text(&screen, y, 110)).collect();
        let joined = deck.join("\n");
        assert!(joined.contains("OUTPUT · live"), "{joined}");
        assert!(joined.contains("[worker] start"), "{joined}");
        assert!(joined.contains("read_file src/input.rs"), "{joined}");
        // The live cursor under the newest line.
        assert!(joined.contains("▌"), "{joined}");
    }

    #[test]
    fn the_deck_follows_the_selection() {
        let mut workspace = sample();
        workspace.selected_id = Some("tk-1".to_string());
        workspace.reanchor_selection();
        let screen = render(&workspace, 110, 24);
        let detail: Vec<String> = (15..22).map(|y| row_text(&screen, y, 60)).collect();
        let joined = detail.join("\n");
        // tk-1 waits on the person: the question field, not a report.
        assert!(joined.contains("question"), "{joined}");
        assert!(!joined.contains("report"), "{joined}");
    }

    #[test]
    fn detail_and_output_zones_keep_their_divider() {
        let screen = render(&sample(), 110, 24);
        // The shared divider column at 45% width.
        let divider = (110 * 45 / 100 - 1) as usize;
        for y in 15..20 {
            let row = row_text(&screen, y, 110);
            assert_eq!(
                row.chars().nth(divider),
                Some('│'),
                "divider missing at {y}: {row:?}"
            );
        }
    }

    #[test]
    fn a_short_terminal_still_draws_the_deck() {
        // 14 rows: 5 chrome + strip + blank + section head + 4 list rows.
        let screen = render(&sample(), 80, 14);
        let text: Vec<String> = (0..14).map(|y| row_text(&screen, y, 80)).collect();
        let joined = text.join("\n");
        assert!(joined.contains("─ TICKETS "), "{joined}");
        assert!(joined.contains("─ DETAIL "), "{joined}");
        assert!(joined.contains("OUTPUT · live"), "{joined}");
        assert!(text[13].contains("q close"), "{:?}", text[13]);
    }

    #[test]
    fn enter_no_longer_changes_the_layout() {
        // The detail is a fixed zone now; Enter must not collapse it.
        let mut workspace = sample();
        workspace.toggle_detail();
        let screen = render(&workspace, 110, 24);
        assert!(
            row_text(&screen, 15, 110).contains("─ DETAIL"),
            "detail zone vanished on Enter"
        );
    }

    #[test]
    fn title_bar_counts_waiting_rows() {
        let screen = render(&sample(), 100, 24);
        let title = row_text(&screen, 0, 100);
        assert!(title.contains("1 needs you"), "{title:?}");
        assert!(title.trim_end().ends_with("12:07"), "{title:?}");
    }

    #[test]
    fn tabs_highlight_the_active_one() {
        let mut workspace = sample();
        workspace.tab = Tab::Flow;
        let screen = render(&workspace, 100, 24);
        let tabs = row_text(&screen, 1, 100);
        assert!(tabs.contains("4 FLOW"), "{tabs:?}");
        let tabs_line = row_text(&screen, 1, 100);
        let number_x = tabs_line.find("4 FLOW").expect("flow tab painted") as u16;
        let cell = screen.cell(number_x, 1).unwrap();
        assert!(cell.bold, "active tab not bold");
    }

    #[test]
    fn the_output_page_shows_the_window_full_width() {
        let mut workspace = sample();
        workspace.tab = Tab::Output;
        workspace.window = vec![
            "[worker] start: fix the parser".to_string(),
            "read_file src/input.rs".to_string(),
        ];
        let screen = render(&workspace, 100, 24);
        let body: Vec<String> = (4..22).map(|y| row_text(&screen, y, 100)).collect();
        let joined = body.join("\n");
        assert!(joined.contains("─ OUTPUT "), "{joined}");
        assert!(joined.contains("tk-3 · fix the parser"), "{joined}");
        assert!(joined.contains("[worker] start"), "{joined}");
        assert!(joined.contains("read_file src/input.rs"), "{joined}");
        assert!(
            row_text(&screen, 23, 100).contains("q close"),
            "footer intact"
        );
    }

    #[test]
    fn hints_offer_only_the_keys_that_apply() {
        // sample() selects a running row: no answer, no retry.
        let mut workspace = sample();
        workspace.selected_id = Some("tk-1".to_string());
        workspace.reanchor_selection();
        let screen = render(&workspace, 130, 24);
        let hints = row_text(&screen, 23, 130);
        assert!(hints.contains("a answer"), "{hints:?}");
        assert!(!hints.contains("r retry"), "{hints:?}");
        assert!(hints.contains("⏎ detail"), "{hints:?}");
        assert!(hints.contains("o output"), "{hints:?}");
        assert!(hints.contains("? help"), "{hints:?}");
        assert!(hints.contains("PgUp/PgDn"), "{hints:?}");
        assert!(hints.contains("q close"), "{hints:?}");

        // A done row offers neither answer nor stop.
        let mut workspace = sample();
        workspace.selected_id = Some("tk-2".to_string());
        workspace.reanchor_selection();
        let screen = render(&workspace, 130, 24);
        let hints = row_text(&screen, 23, 130);
        assert!(!hints.contains("a answer"), "{hints:?}");
        assert!(!hints.contains("x stop"), "{hints:?}");
    }

    #[test]
    fn narrow_hints_keep_the_way_out() {
        let screen = render(&sample(), 44, 16);
        let hints = row_text(&screen, 15, 44);
        assert!(hints.contains("q close"), "the way out was cut: {hints:?}");
    }

    #[test]
    fn the_composer_input_row_shows_what_is_typed() {
        let mut workspace = sample();
        workspace.open_composer(Composer::Say, "hello");
        let screen = render(&workspace, 100, 24);
        let row = row_text(&screen, 22, 100);
        assert!(row.contains("say"), "prompt missing: {row:?}");
        assert!(row.contains("hello"), "draft missing: {row:?}");
        assert!(row.contains("ctx 42%"), "context gauge missing: {row:?}");
    }

    #[test]
    fn a_toast_draws_above_the_input_row() {
        let mut workspace = sample();
        workspace.toast = Some("refused: already ended".to_string());
        let screen = render(&workspace, 100, 24);
        let row = row_text(&screen, 21, 100);
        assert!(row.contains("refused"), "{row:?}");
    }

    #[test]
    fn no_cell_holds_an_escape_byte() {
        for (width, height) in [(110u16, 24u16), (96, 58), (60, 20)] {
            let mut workspace = sample();
            workspace.goal = "goal \u{1b}[31mred\u{1b}[0m".to_string();
            workspace.log[0].text = "oops \u{1b}]0;title\u{7}".to_string();
            let screen = render(&workspace, width, height);
            for y in 0..height {
                for x in 0..width {
                    let ch = screen
                        .cell(x, y)
                        .map(|cell| cell.ch.clone())
                        .unwrap_or_default();
                    assert!(
                        !ch.contains('\u{1b}') && !ch.contains('\u{7}'),
                        "escape reached ({x},{y}) at {width}x{height}: {ch:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn narrow_screens_still_draw_their_frame() {
        for (width, height) in [(40u16, 12u16), (50, 16), (60, 20)] {
            let screen = render(&sample(), width, height);
            assert!(
                row_text(&screen, 0, width).starts_with("aish"),
                "{width}x{height} lost its title"
            );
            let hints = row_text(&screen, height - 1, width);
            assert!(hints.contains("q close"), "{width}x{height}: {hints:?}");
        }
    }

    #[test]
    fn an_empty_workspace_still_draws_its_frame() {
        let workspace = Workspace::default();
        let screen = render(&workspace, 80, 24);
        assert!(row_text(&screen, 0, 80).starts_with("aish"));
        assert!(row_text(&screen, 23, 80).contains("q close"));
    }

    #[test]
    fn tab_rotation_wraps_both_ways() {
        assert_eq!(Tab::Flow.next(), Tab::Tickets);
        assert_eq!(Tab::Tickets.previous(), Tab::Flow);
        assert_eq!(Tab::from_digit(3), Some(Tab::Log));
        assert_eq!(Tab::from_digit(9), None);
        assert_eq!(Tab::from_digit(0), None);
    }

    #[test]
    fn truncate_never_splits_a_wide_glyph() {
        assert_eq!(truncate("中文字", 3), "中");
        assert_eq!(truncate("abc", 2), "ab");
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(visible_width(&fit("中文", 5)), 5);
    }

    #[test]
    fn spread_flushes_the_right_part() {
        let row = spread("left", "right", 12);
        assert_eq!(visible_width(&row), 12);
        assert!(row.ends_with("right"), "{row:?}");
        assert_eq!(spread("left", "", 6), "left  ");
    }

    #[test]
    fn wrap_keeps_every_word_and_cuts_long_ones() {
        assert_eq!(wrap("a b c", 3), vec!["a b", "c"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap("", 4), vec![String::new()]);
    }

    #[test]
    fn the_composer_refuses_to_open_twice() {
        let mut workspace = sample();
        assert!(workspace.open_composer(Composer::Say, ""));
        assert!(!workspace.open_composer(Composer::Answer, "x"));
        assert_eq!(workspace.composer, Composer::Say);
    }

    #[test]
    fn typing_and_backspace_edit_the_draft_at_the_cursor() {
        let mut workspace = sample();
        workspace.open_composer(Composer::Say, "");
        for ch in "abc".chars() {
            workspace.insert_char(ch);
        }
        assert_eq!(workspace.draft.as_deref(), Some("abc"));
        workspace.backspace();
        assert_eq!(workspace.draft.as_deref(), Some("ab"));
        for _ in 0..5 {
            workspace.backspace();
        }
        assert_eq!(workspace.draft.as_deref(), Some(""), "no underflow");
    }

    #[test]
    fn multibyte_characters_survive_editing() {
        let mut workspace = sample();
        workspace.open_composer(Composer::Answer, "");
        for ch in "中文🚀x".chars() {
            workspace.insert_char(ch);
        }
        assert_eq!(workspace.draft.as_deref(), Some("中文🚀x"));
        workspace.backspace();
        assert_eq!(workspace.draft.as_deref(), Some("中文🚀"));
    }

    #[test]
    fn taking_the_draft_closes_the_composer() {
        let mut workspace = sample();
        workspace.open_composer(Composer::Answer, "seed");
        let (purpose, text) = workspace.take_draft();
        assert_eq!(purpose, Composer::Answer);
        assert_eq!(text, "seed");
        assert_eq!(workspace.composer, Composer::Closed);
    }

    #[test]
    fn the_palette_carries_the_twelve_reference_tones() {
        let p = palette();
        assert_eq!(p.tones().len(), 12);
        assert_eq!(p.bright, (0xe8, 0xea, 0xf0));
        assert_eq!(Tone::Cyan.rgb(&p), p.cyan);
        assert_eq!(Tone::Pink.rgb(&p), p.pink);
    }
}
