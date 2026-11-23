//! The fullscreen workspace: layout for the alternate-screen UI.
//!
//! Layout is a pure function of `(workspace, palette, width, height)`: it
//! fills a [`Screen`] and returns how much of the body did not fit. Nothing
//! here reads the clock, the filesystem or the shell — the caller supplies a
//! [`Workspace`] and gets cells back, which is what makes a golden-row test
//! possible.
//!
//! The shape follows the reference panel (`troupe`): a title bar, the tabs,
//! the goal, a full-width rule, the needs-you strip, then on the MISSION tab a
//! left column of ROLES / STAGES / ACTIVITY beside the FLOW diagram and the
//! selected agent's detail with its live window; the composer and the key
//! hints keep the last two rows.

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
    /// Roles, stages, activity, flow.
    #[default]
    Mission,
    /// Flat agent list.
    Agents,
    /// Background tasks.
    Tasks,
    /// Event stream.
    Log,
}

impl Tab {
    /// Every tab, in display order.
    pub const ALL: [Tab; 4] = [Tab::Mission, Tab::Agents, Tab::Tasks, Tab::Log];

    /// The tab's label.
    pub fn label(self) -> &'static str {
        match self {
            Tab::Mission => "MISSION",
            Tab::Agents => "AGENTS",
            Tab::Tasks => "TASKS",
            Tab::Log => "LOG",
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
}

/// Agent lifecycle, in the order the reference panel resolves them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentState {
    /// Planned but not dispatched.
    #[default]
    Planned,
    /// Running.
    Running,
    /// Alive but not working.
    Idle,
    /// Blocked on the user.
    Waits,
    /// Finished.
    Done,
    /// Stopped by the user before it could finish.
    Blocked,
    /// Failed.
    Failed,
}

impl AgentState {
    /// The single-cell glyph for this state.
    pub fn glyph(self) -> char {
        match self {
            AgentState::Planned => '○',
            AgentState::Running => '●',
            AgentState::Idle => '◐',
            AgentState::Waits => '◆',
            AgentState::Done => '✓',
            AgentState::Blocked | AgentState::Failed => '✕',
        }
    }

    /// Lower-case label.
    pub fn label(self) -> &'static str {
        match self {
            AgentState::Planned => "planned",
            AgentState::Running => "working",
            AgentState::Idle => "idle",
            AgentState::Waits => "waits",
            AgentState::Done => "done",
            AgentState::Blocked => "blocked",
            AgentState::Failed => "failed",
        }
    }

    /// What the flow box and the detail header say, `waits on you` rather than
    /// the terse `waits`.
    pub fn phrase(self) -> &'static str {
        match self {
            AgentState::Waits => "waits on you",
            other => other.label(),
        }
    }

    /// The tone the state's glyph is painted in.
    pub fn tone(self) -> Tone {
        match self {
            AgentState::Planned => Tone::Dim,
            AgentState::Running | AgentState::Done => Tone::Ok,
            AgentState::Idle => Tone::Accent,
            AgentState::Waits => Tone::Warn,
            AgentState::Blocked | AgentState::Failed => Tone::Error,
        }
    }

    /// The glyph and its tone, as the reference panel's `LOOK` table.
    pub fn look(self) -> (char, Tone) {
        (self.glyph(), self.tone())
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
    pub selected: usize,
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
            .any(|agent| matches!(agent.state, AgentState::Running | AgentState::Waits))
    }

    /// The selected agent row, if the list is not empty.
    pub fn selected_agent(&self) -> Option<&AgentLine> {
        self.agents.get(self.selected)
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
            .filter(|agent| agent.state == AgentState::Waits)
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

    /// Move the selection by `delta`, clamped to the rows.
    pub fn step_selection(&mut self, delta: isize) {
        if self.agents.is_empty() {
            self.selected = 0;
            return;
        }
        let last = self.agents.len() - 1;
        let next = (self.selected as isize + delta).clamp(0, last as isize);
        self.selected = next as usize;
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

/// The MISSION tab's left column: 26 cells of text, then the divider.
pub const LEFT_COLUMN: u16 = 27;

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

    let overflow = match workspace.tab {
        Tab::Mission => draw_mission(
            workspace,
            palette,
            screen,
            body_top,
            body_height,
            &mut scene,
        ),
        Tab::Agents => draw_agents(
            workspace,
            palette,
            screen,
            body_top,
            body_height,
            &mut scene,
        ),
        Tab::Tasks => draw_tasks(workspace, palette, screen, body_top, body_height),
        Tab::Log => draw_log(workspace, palette, screen, body_top, body_height),
    };

    draw_input(workspace, palette, screen, input_row);
    draw_hints(workspace, palette, screen, width, hint_row);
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
        .filter(|agent| agent.state == AgentState::Waits)
    {
        if row >= bottom {
            break;
        }
        let open = "o Open window";
        let left = if agent.activity.is_empty() {
            format!("▌ ◆ {}waits on you", fit(&agent.name, 7))
        } else {
            format!(
                "▌ ◆ {}waits on you · {}",
                fit(&agent.name, 7),
                agent.activity
            )
        };
        let left_room = width.saturating_sub(visible_width(open) + 1);
        screen.put(
            0,
            row,
            &truncate(&left, left_room),
            &Tone::Warn.style(palette),
        );
        screen.put_right(
            width.saturating_sub(1),
            row,
            open,
            &Tone::Warn.style(palette),
        );
        row += 1;
    }
    row - top
}

// ---- the MISSION tab --------------------------------------------------------

/// The left column, then FLOW and the selected agent's detail on the right.
fn draw_mission(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width();
    // The divider owns column 27; the left column's text stops one column
    // short of it, so `─ ROLES ───` never touches the divider. Below 70
    // columns the left column gives way: an 11-cell flow is not a diagram.
    let left = if width >= 70 {
        LEFT_COLUMN
    } else {
        (width / 3).clamp(12, LEFT_COLUMN)
    };
    let split = left;
    let bottom = top.saturating_add(height);

    // The divider owns its column for the whole body, even where no text is.
    for row in top..bottom {
        screen.put(split, row, "│", &Tone::Chrome.style(palette));
    }

    let used_left = draw_left_column(workspace, palette, screen, top, height, left, scene);
    let used_right = draw_right_column(workspace, palette, screen, top, height, left + 2, scene);

    used_left.max(used_right).saturating_sub(height)
}

/// ROLES, STAGES and ACTIVITY in the fixed left column. Returns the rows it
/// would have needed.
fn draw_left_column(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    left: u16,
    scene: &mut Scene,
) -> u16 {
    let mut row = top;
    let bottom = top + height;
    let rule_width = left.saturating_sub(1);
    let mut needed = 0u16;

    needed += 1;
    draw_section("ROLES", palette, screen, 0, row, rule_width);
    row += 1;

    // Depth-first, like the flow, so a `└` sits under what the row waits on.
    for index in left_order(workspace) {
        let Some(agent) = workspace.agents.get(index) else {
            continue;
        };
        needed += 1;
        if row >= bottom {
            row += 1;
            continue;
        }
        let selected = index == workspace.selected;
        let marker = if selected { "▸" } else { " " };
        let edge = if workspace.prerequisites_of(index).is_empty() {
            "   "
        } else {
            " └ "
        };
        // The marker is drawn at full strength here and dimmed by the motion
        // layer on each frame: `draw` decides where selection shows and what
        // colour it starts from, never how bright it is right now.
        screen.put(0, row, marker, &Tone::Accent.style(palette).bolded());
        if selected {
            scene.breathes.push(Slot {
                points: vec![(0, row)],
                seed: crate::motion::SELECTION_SEED,
                tone: Tone::Accent,
            });
        }
        screen.put(1, row, edge, &Tone::Chrome.style(palette));
        screen.put(
            4,
            row,
            &agent.state.glyph().to_string(),
            &agent.state.tone().style(palette),
        );
        // A working row's glyph turns. The layout picks the cell and the colour;
        // the motion layer only swaps the character.
        if agent.state == AgentState::Running {
            scene.spins.push(Slot {
                points: vec![(4, row)],
                seed: seed_of(&agent.id),
                tone: agent.state.tone(),
            });
        }
        // A row waiting on a person breathes: it is the panel asking.
        if agent.state == AgentState::Waits {
            scene.breathes.push(Slot {
                points: vec![(4, row), (6, row)],
                seed: seed_of(&agent.id),
                tone: agent.state.tone(),
            });
        }
        let name = fit(&agent.name, 12);
        let style = if selected {
            Tone::Bright.style(palette).bolded()
        } else {
            Tone::Bright.style(palette)
        };
        screen.put(6, row, &name, &style);
        // The reference column leaves three cells before the divider for a
        // badge and the context share; ours carries the elapsed time there.
        screen.put_right(
            left.saturating_sub(3),
            row,
            &truncate(&agent.elapsed, 5),
            &Tone::Dim.style(palette),
        );
        row += 1;
    }

    needed += 1;
    if row < bottom {
        draw_section("STAGES", palette, screen, 0, row, rule_width);
    }
    row += 1;
    for stage in &workspace.stages {
        needed += 1;
        if row >= bottom {
            row += 1;
            continue;
        }
        let (glyph, tone) = stage.mark().look();
        let mark = stage.mark();
        let style = match mark {
            StageMark::Now | StageMark::Open => tone.style(palette).bolded(),
            StageMark::Done | StageMark::Gate | StageMark::Todo => tone.style(palette),
        };
        screen.put(2, row, &glyph.to_string(), &style);
        let name_style = match mark {
            StageMark::Now | StageMark::Open => tone.style(palette).bolded(),
            StageMark::Done => Tone::Bright.style(palette),
            StageMark::Gate | StageMark::Todo => Tone::Dim.style(palette),
        };
        screen.put(4, row, &fit(&stage.name, 16), &name_style);
        screen.put_right(
            left.saturating_sub(2),
            row,
            &truncate(&stage.progress, 5),
            &Tone::Dim.style(palette),
        );
        row += 1;
    }

    needed += 1;
    if row < bottom {
        draw_section("ACTIVITY", palette, screen, 0, row, rule_width);
    }
    row += 1;
    for entry in &workspace.log {
        needed += 1;
        if row >= bottom {
            row += 1;
            continue;
        }
        let head = format!(" {} ", truncate(&entry.at, 5));
        let head_width = visible_width(&head);
        screen.put(0, row, &head, &Tone::Dim.style(palette));
        // The text starts past the timestamp, not at column zero.
        screen.put(
            head_width,
            row,
            &truncate(&entry.text, left.saturating_sub(head_width + 1)),
            &Tone::Bright.style(palette),
        );
        row += 1;
    }

    needed
}

/// Agent rows, depth-first through the prerequisites, then anything the
/// ordering could not reach.
fn left_order(workspace: &Workspace) -> Vec<usize> {
    let count = workspace.agents.len();
    let is_reviewer = |index: usize| !workspace.reviews_of(index).is_empty();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut roots: Vec<usize> = Vec::new();
    for index in 0..count {
        if is_reviewer(index) {
            children[index].clear();
            continue;
        }
        match workspace
            .prerequisites_of(index)
            .iter()
            .copied()
            .find(|parent| *parent < count && *parent != index && !is_reviewer(*parent))
        {
            Some(parent) => children[parent].push(index),
            None => roots.push(index),
        }
    }
    let mut order = Vec::with_capacity(count);
    let mut seen = vec![false; count];
    for root in roots {
        walk_order(root, &children, &mut seen, &mut order);
    }
    for index in 0..count {
        walk_order(index, &children, &mut seen, &mut order);
    }
    order
}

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

/// The right column: a FLOW rule, the diagram, the selected agent's detail and
/// its live window. Returns the rows it would have needed.
fn draw_right_column(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    x: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width().saturating_sub(x);
    let bottom = top + height;
    if width < 4 || top >= bottom {
        return 0;
    }
    let mut row = top;
    let mut needed = 0u16;

    // ─ FLOW ──────
    needed += 1;
    if row < bottom {
        let head = "─ FLOW ";
        let rest = "─".repeat(usize::from(width.saturating_sub(visible_width(head))));
        screen.put(
            x,
            row,
            &format!("{head}{rest}"),
            &Tone::Chrome.style(palette),
        );
    }
    row += 1;

    let flow = layout_flow(workspace, width);
    let flow_rows = flow.height;
    blit_flow(&flow, screen, palette, x, row, bottom);
    // Register the flow's moving parts at *screen* coordinates: the diagram is
    // laid out into an off-screen canvas and blitted here, so this is the first
    // place an absolute position exists.
    register_flow_scene(workspace, &flow, x, row, bottom, scene);
    needed += flow_rows;
    row = row.saturating_add(flow_rows);

    if row < bottom {
        row += 1;
        needed += 1;
    }

    // The selected agent's detail.
    let detail = match workspace.selected_agent() {
        Some(agent) => detail_lines(workspace, agent, workspace.selected, width),
        None => vec![vec![run("no agent selected", Tone::Dim)]],
    };
    let detail_rows = detail.len() as u16;
    needed += detail_rows;
    for line in &detail {
        if row >= bottom {
            break;
        }
        put_runs(screen, x, row, width, line, palette);
        row += 1;
    }

    // Its live window, in a box with the title cut into the top border.
    let room = bottom.saturating_sub(row);
    if room >= 3 {
        needed += 1;
        row += 1;
        let box_rows = room.saturating_sub(1).clamp(3, 7);
        draw_window_box(workspace, palette, screen, x, row, width, box_rows);
        row = row.saturating_add(box_rows);
        needed += box_rows;

        // The detail's own keys, after the box.
        if row < bottom {
            let mut keys: Line = vec![run(" ", Tone::Dim)];
            keys.push(run("o Open window", Tone::Bright));
            keys.push(run("    ", Tone::Dim));
            keys.push(run("s Send…", Tone::Bright));
            keys.push(run("    ", Tone::Dim));
            keys.push(run("d Diff", Tone::Bright));
            if workspace
                .selected_agent()
                .is_some_and(|a| a.state == AgentState::Waits)
            {
                keys.push(run("    answer it first", Tone::Dim));
            }
            put_runs(screen, x, row, width, &keys, palette);
        }
    }

    needed
}

/// The selected agent's detail block: `─ ○ name · state ───`, then `label` at
/// column 1 and its value at [`DETAIL_VALUE_COLUMN`].
fn detail_lines(workspace: &Workspace, agent: &AgentLine, index: usize, width: u16) -> Vec<Line> {
    let head = format!(
        "{} {} · {}",
        agent.state.glyph(),
        agent.name,
        agent.state.phrase()
    );
    let mut lines: Vec<Line> = Vec::new();
    let mut header: Line = vec![run("─ ", Tone::Chrome)];
    header.push(run(head.clone(), agent.state.tone()));
    header.push(run(
        format!(
            " {}",
            "─".repeat(usize::from(width.saturating_sub(visible_width(&head) + 3)))
        ),
        Tone::Chrome,
    ));
    lines.push(header);

    // A field's label sits at column 1 and its value at
    // `DETAIL_VALUE_COLUMN`; a wrapped continuation leaves the label blank.
    let field = |lines: &mut Vec<Line>, name: &str, text: &str, tone: Tone| {
        let room = width.saturating_sub(DETAIL_VALUE_COLUMN).max(8);
        for (offset, part) in wrap(text, room).into_iter().take(2).enumerate() {
            let label = if offset == 0 {
                format!(" {name}")
            } else {
                String::new()
            };
            lines.push(vec![
                run(fit(&label, DETAIL_VALUE_COLUMN), Tone::Dim),
                run(part, tone),
            ]);
        }
    };

    field(&mut lines, "goal", &workspace.goal, Tone::Bright);
    // Which worker did it, not which ticket it is: the ticket's name is in the
    // header right above. An operator asking "why is this wrong" checks who ran
    // it first.
    let worker = if agent.worker.is_empty() {
        "not dispatched yet".to_string()
    } else {
        agent.worker.clone()
    };
    field(&mut lines, "agent", &worker, Tone::AccentBright);
    field(
        &mut lines,
        "state",
        &format!("{} · {}", agent.state.phrase(), agent.elapsed),
        agent.state.tone(),
    );
    if !agent.activity.is_empty() {
        field(&mut lines, "activity", &agent.activity, Tone::Bright);
    }
    let waits_on = workspace
        .prerequisites_of(index)
        .iter()
        .filter_map(|parent| workspace.agents.get(*parent))
        .map(|parent| parent.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    field(
        &mut lines,
        "after",
        if waits_on.is_empty() {
            "starts at once"
        } else {
            &waits_on
        },
        Tone::Dim,
    );
    lines
}

/// `┌─ its window, live ───┐` and the selected agent's last output lines.
fn draw_window_box(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
) {
    if width < 4 || height < 3 {
        return;
    }
    let chrome = Tone::Chrome.style(palette);
    screen.put(x, y, "┌", &chrome);
    let title = " its window, live ";
    screen.put(x + 1, y, "─", &chrome);
    screen.put(x + 2, y, title, &chrome);
    let used = 2 + visible_width(title);
    let rest = width.saturating_sub(used + 1);
    screen.fill_row(x + used, y, rest, '─', &chrome);
    screen.put(x + width - 1, y, "┐", &chrome);

    let inner = height.saturating_sub(2);
    let defaults: Vec<String> = Vec::new();
    let shown: Vec<&String> = workspace
        .window
        .iter()
        .chain(defaults.iter())
        .rev()
        .take(usize::from(inner))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    for offset in 0..inner {
        let row = y + 1 + offset;
        screen.put(x, row, "│", &chrome);
        screen.put(x + width - 1, row, "│", &chrome);
        let text = shown.get(usize::from(offset)).map(|line| line.as_str());
        match text {
            Some(text) => {
                screen.put(
                    x + 2,
                    row,
                    &truncate(text, width.saturating_sub(4)),
                    &Tone::Bright.style(palette),
                );
            }
            None if offset == 0 => {
                screen.put(x + 2, row, "no output yet", &Tone::Dim.style(palette));
            }
            None => {}
        }
    }
    let last = y + height - 1;
    screen.put(x, last, "└", &chrome);
    screen.fill_row(x + 1, last, width - 2, '─', &chrome);
    screen.put(x + width - 1, last, "┘", &chrome);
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
    let border = if agent.state == AgentState::Planned {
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

// ---- the other tabs ---------------------------------------------------------

/// `STATE / NAME / ACTIVITY / ELAPSED`, one row per agent.
fn draw_agents(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
    scene: &mut Scene,
) -> u16 {
    let width = screen.width();
    // Column starts, not widths: the widest state is "▸✕ blocked" (10), so the
    // name column starts past it.
    const STATE_COL: u16 = 1;
    const NAME_COL: u16 = 12;
    const ACTIVITY_COL: u16 = 32;
    let chrome = Tone::Chrome.style(palette);
    screen.put(STATE_COL, top, "STATE", &chrome);
    screen.put(NAME_COL, top, "NAME", &chrome);
    screen.put(ACTIVITY_COL, top, "ACTIVITY", &chrome);
    screen.put_right(width.saturating_sub(2), top, "ELAPSED", &chrome);

    let mut row = top + 1;
    for (index, agent) in workspace.agents.iter().enumerate() {
        if row >= top + height {
            break;
        }
        let selected = index == workspace.selected;
        let marker = if selected { "▸" } else { " " };
        let state = format!("{marker}{} {}", agent.state.glyph(), agent.state.label());
        // The glyph sits one column past the marker.
        if agent.state == AgentState::Running {
            scene.spins.push(Slot {
                points: vec![(STATE_COL + 1, row)],
                seed: seed_of(&agent.id),
                tone: agent.state.tone(),
            });
        }
        let style = if selected {
            Tone::Accent.style(palette).bolded()
        } else {
            agent.state.tone().style(palette)
        };
        screen.put(STATE_COL, row, &state, &style);
        let name_style = if selected {
            Tone::Bright.style(palette).bolded()
        } else {
            Tone::Bright.style(palette)
        };
        screen.put(
            NAME_COL,
            row,
            &truncate(&agent.name, ACTIVITY_COL - NAME_COL - 1),
            &name_style,
        );
        screen.put(
            ACTIVITY_COL,
            row,
            &truncate(&agent.activity, width.saturating_sub(ACTIVITY_COL + 12)),
            &Tone::Dim.style(palette),
        );
        screen.put_right(
            width.saturating_sub(2),
            row,
            &agent.elapsed,
            &Tone::Dim.style(palette),
        );
        row += 1;
    }
    row.saturating_sub(top + height)
}

/// `ID / COMMAND / ELAPSED`, one row per background task.
fn draw_tasks(
    workspace: &Workspace,
    palette: &Palette,
    screen: &mut Screen,
    top: u16,
    height: u16,
) -> u16 {
    let width = screen.width();
    const ID_COL: u16 = 1;
    const COMMAND_COL: u16 = 18;
    let chrome = Tone::Chrome.style(palette);
    screen.put(ID_COL, top, "ID", &chrome);
    screen.put(COMMAND_COL, top, "COMMAND", &chrome);
    screen.put_right(width.saturating_sub(2), top, "ELAPSED", &chrome);

    let mut row = top + 1;
    for (index, task) in workspace.tasks.iter().enumerate() {
        if row >= top + height {
            break;
        }
        let glyph = if task.finished { '✓' } else { '●' };
        let tone = if task.finished {
            Tone::Ok
        } else {
            Tone::Accent
        };
        let selected = index == workspace.selected;
        let marker = if selected { "▸" } else { " " };
        let style = if selected {
            Tone::Accent.style(palette).bolded()
        } else {
            tone.style(palette)
        };
        screen.put(
            ID_COL,
            row,
            &format!(
                "{marker}{glyph} {}",
                truncate(&task.id, COMMAND_COL - ID_COL - 4)
            ),
            &style,
        );
        screen.put(
            COMMAND_COL,
            row,
            &truncate(&task.summary, width.saturating_sub(COMMAND_COL + 12)),
            &Tone::Bright.style(palette),
        );
        screen.put_right(
            width.saturating_sub(2),
            row,
            &task.elapsed,
            &Tone::Dim.style(palette),
        );
        row += 1;
    }
    row.saturating_sub(top + height)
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
    if selected.is_some_and(|a| a.state == AgentState::Waits) {
        parts.push("a answer");
    }
    if selected.is_some() {
        parts.push("s say");
    }
    if selected.is_some_and(|a| a.retryable) {
        parts.push("r retry");
    }
    if selected.is_some() && !matches!(selected.map(|a| a.state), Some(AgentState::Done)) {
        parts.push("x stop");
    }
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

    fn agent(name: &str, state: AgentState, activity: &str) -> AgentLine {
        AgentLine {
            id: format!("tk-{name}"),
            name: name.to_string(),
            state,
            activity: activity.to_string(),
            elapsed: "0:42".to_string(),
            retryable: false,
            worker: "aish".to_string(),
        }
    }

    fn stage(name: &str, mark: StageMark, progress: &str) -> StageLine {
        StageLine {
            name: name.to_string(),
            done: mark == StageMark::Done,
            current: mark == StageMark::Now,
            progress: progress.to_string(),
            mark,
        }
    }

    /// The fixture the golden rows are written against: two builders, one
    /// waiting on the other, and a reviewer that takes both as they land.
    fn sample() -> Workspace {
        Workspace {
            title: "auth-refresh".to_string(),
            goal: "Refresh tokens rotate on every use, and a reused one is refused".to_string(),
            agents: vec![
                agent("api", AgentState::Waits, "Trust this folder?"),
                agent("web", AgentState::Planned, "claude sonnet"),
                agent("store", AgentState::Running, "claude opus"),
                agent("review", AgentState::Planned, "claude sonnet"),
            ],
            stages: vec![
                stage("Plan", StageMark::Done, ""),
                stage("Plan OK?", StageMark::Done, "10:42"),
                stage("Build", StageMark::Now, "0/3"),
                stage("Review", StageMark::Todo, "0/1"),
                stage("MR OK?", StageMark::Gate, ""),
                stage("Open MR", StageMark::Todo, ""),
                stage("Merged?", StageMark::Gate, ""),
                stage("Teardown", StageMark::Todo, ""),
            ],
            tasks: vec![TaskLine {
                id: "t1a2060".to_string(),
                summary: "cargo test --workspace".to_string(),
                elapsed: "0:12".to_string(),
                finished: false,
            }],
            log: vec![
                LogLine {
                    at: "12:07".to_string(),
                    text: "dispatched store".to_string(),
                },
                LogLine {
                    at: "12:07".to_string(),
                    text: "dispatched api".to_string(),
                },
                LogLine {
                    at: "10:42".to_string(),
                    text: "stage: build".to_string(),
                },
                LogLine {
                    at: "10:42".to_string(),
                    text: "plan approved".to_string(),
                },
                LogLine {
                    at: "10:41".to_string(),
                    text: "plan gate opened".to_string(),
                },
            ],
            clock: "12:07".to_string(),
            context_percent: 4,
            selected: 0,
            tab: Tab::Mission,
            draft: None,
            draft_cursor: 0,
            composer: Composer::Closed,
            prerequisites: vec![vec![], vec![0], vec![], vec![]],
            reviews: vec![vec![], vec![], vec![], vec![0, 2]],
            window: vec![
                "Trust this folder?".to_string(),
                "/home/me/app/.aish/worktrees/auth-refresh/api".to_string(),
                String::new(),
                "\u{203a} 1. Trust and continue".to_string(),
                "  2. Exit".to_string(),
            ],
        }
    }

    /// One row as text, an empty cell standing in as a space so columns keep
    /// their real offsets.
    fn row_text(screen: &Screen, y: u16, width: u16) -> String {
        (0..width)
            .map(|x| match screen.cell(x, y) {
                Some(cell) if !cell.ch.is_empty() => cell.ch.clone(),
                _ => " ".to_string(),
            })
            .collect()
    }

    /// The part of row `y` from display column `col` on, so a multi-byte glyph
    /// never lands a check mid-character.
    fn from_col(screen: &Screen, y: u16, col: u16) -> String {
        let row = row_text(screen, y, screen.width());
        row.chars().skip(usize::from(col)).collect()
    }

    fn cell_ch(screen: &Screen, x: u16, y: u16) -> String {
        screen
            .cell(x, y)
            .map(|cell| cell.ch.clone())
            .unwrap_or_default()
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
        let screen = render(&sample(), 110, 35);

        let title = row_text(&screen, 0, 110);
        assert!(
            title.starts_with("aish  auth-refresh  ·  Build"),
            "{title:?}"
        );
        assert!(
            title.trim_end().ends_with("◆ 1 needs you  ·  12:07"),
            "{title:?}"
        );
        assert!(
            !title.contains("auth-refresh◆"),
            "no air before the count: {title:?}"
        );

        assert_eq!(
            row_text(&screen, 1, 110).trim_end(),
            " 1 MISSION   2 AGENTS   3 TASKS   4 LOG"
        );
        assert!(row_text(&screen, 2, 110)
            .trim_end()
            .ends_with("Refresh tokens rotate on every use, and a reused one is refused"));
        assert_eq!(row_text(&screen, 3, 110), "─".repeat(110));
        assert_eq!(
            row_text(&screen, 4, 110).trim_end(),
            "▌ ◆ api    waits on you · Trust this folder?                                                    o Open window"
        );
        assert_eq!(row_text(&screen, 5, 110).trim_end(), "");

        // The MISSION header: the left rule stops at the divider, then the
        // FLOW rule starts two columns later.
        let header = row_text(&screen, 6, 110);
        assert!(header.starts_with("─ ROLES ─"), "{header:?}");
        assert_eq!(cell_ch(&screen, 27, 6), "│", "{header:?}");
        assert!(
            from_col(&screen, 6, 29).starts_with("─ FLOW ─"),
            "{header:?}"
        );

        // The detail's value column is `DETAIL_VALUE_COLUMN` of the right
        // column: 29 + 10 = 39, one past the widest label (`activity`).
        let detail_header = (6..35)
            .find(|y| row_text(&screen, *y, 110).contains("─ ◆ api · waits on you ─"))
            .expect("detail header");
        let goal_row = detail_header + 1;
        assert_eq!(cell_ch(&screen, 30, goal_row), "g", "goal label");
        // The value starts right after the padded label; locate it instead of
        // hard-coding a column, so this test fails only when alignment itself
        // breaks.
        let line = row_text(&screen, goal_row, 110);
        let label_end = line.find("goal").expect("goal label") + "goal".len();
        let value_col = line[label_end..]
            .find('R')
            .map(|at| label_end + at)
            .unwrap();
        // Every label's padded width is the same, so this column is also the
        // one `agent`, `state`, `activity` and `after` start at.
        let cut = line[..value_col].rfind(' ');
        assert!(cut.is_some(), "value follows a label: {line:?}");
        // Only the detail block: `after api` also appears inside the flow
        // diagram, and matching that would compare two different things. The
        // `after` field is absent here because this fixture's selected agent has
        // no prerequisite, so it is not in the list.
        for other in ["agent", "state", "activity"] {
            let at = (goal_row..goal_row + 8)
                .find(|y| row_text(&screen, *y, 110).contains(other))
                .unwrap_or_else(|| panic!("{other} row"));
            let other_line = row_text(&screen, at, 110);
            let label_at = other_line.find(other).expect("label");
            let start = other_line[label_at + other.len()..]
                .find(|c: char| c != ' ')
                .map(|k| label_at + other.len() + k)
                .expect("value");
            assert_eq!(start, value_col, "{other} aligns with goal: {other_line:?}");
        }
    }

    #[test]
    fn title_bar_carries_the_name_the_clock_and_the_waiting_count() {
        let screen = render(&sample(), 100, 30);
        let title = row_text(&screen, 0, 100);
        assert!(title.contains("aish"), "{title:?}");
        assert!(title.contains("auth-refresh"), "{title:?}");
        assert!(title.contains("1 needs you"), "{title:?}");
        assert!(title.contains("12:07"), "{title:?}");
        // The mission's stage label follows the name.
        assert!(title.contains("·  Build"), "{title:?}");
    }

    #[test]
    fn title_and_right_segment_never_collide() {
        let screen = render(&sample(), 100, 30);
        let title = row_text(&screen, 0, 100);
        assert!(!title.contains("auth-refresh◆"), "no air: {title:?}");
        assert!(title.trim_end().ends_with("12:07"), "{title:?}");
        // The count is painted in warn, the clock with it.
        let marker = (0..100)
            .find(|x| cell_ch(&screen, *x, 0) == "◆")
            .expect("the needs-you marker");
        assert_eq!(screen.cell(marker, 0).unwrap().fg, Some(palette().warn));
    }

    #[test]
    fn detail_values_are_separated_from_their_labels() {
        let screen = render(&sample(), 100, 40);
        let body: Vec<String> = (6..40).map(|y| row_text(&screen, y, 100)).collect();
        let joined = body.join("\n");
        assert!(
            !joined.contains("goalRefresh"),
            "label ran into value: {joined}"
        );
        assert!(!joined.contains("agentapi"), "{joined}");
        assert!(joined.contains("waits on you"), "{joined}");
        assert!(joined.contains("Trust this folder?"), "{joined}");
    }

    #[test]
    fn golden_rows_at_96_columns() {
        let screen = render(&sample(), 96, 58);
        let rows: Vec<String> = (0..58).map(|y| row_text(&screen, y, 96)).collect();

        assert!(
            rows[0].trim_end().ends_with("◆ 1 needs you  ·  12:07"),
            "{:?}",
            rows[0]
        );
        assert_eq!(
            rows[1].trim_end(),
            " 1 MISSION   2 AGENTS   3 TASKS   4 LOG"
        );
        assert_eq!(rows[3], "─".repeat(96));

        // The left column and the flow's first boxes, row for row.
        assert_eq!(
            rows[7].trim_end(),
            "▸   ◆ api           0:42   │ ╭────────────────────────╮"
        );
        assert_eq!(
            rows[8].trim_end(),
            "  └ ○ web           0:42   │ │ ● orchestrator         │"
        );
        assert_eq!(
            rows[10].trim_end(),
            "    ○ review        0:42   │   │  ╔════════════════════════╗"
        );
        assert_eq!(
            rows[12].trim_end(),
            "  ✓ Plan                   │   ├─▶║ Trust this folder?     ║──────┐"
        );
        assert_eq!(
            rows[13].trim_end(),
            "  ✓ Plan OK?        10:42  │   │  ║ 0:42                   ║      │"
        );
        assert_eq!(
            rows[15].trim_end(),
            "  ○ Review            0/1  │   │    ╎ after api                   │"
        );
        assert_eq!(
            rows[16].trim_end(),
            "  ◇ MR OK?                 │   │    ╎ ╭────────────────────────╮  │   ╭──────────────────────╮"
        );

        // The detail block: the label sits just past the divider's air and the
        // value always starts in column 10 of the right column.
        let detail_at = rows
            .iter()
            .position(|row| row.contains("─ ◆ api · waits on you ─"))
            .expect("detail header");
        for label in ["goal", "agent", "state", "activity", "after"] {
            let y = (detail_at + 1..rows.len())
                .find(|y| rows[*y].contains(&format!(" {label}")))
                .unwrap_or_else(|| panic!("{label} row missing from {rows:?}"));
            assert!(
                from_col(&screen, y as u16, 30).starts_with(label),
                "{label} label moved: {:?}",
                rows[y]
            );
            let value = from_col(&screen, y as u16, 39);
            assert!(
                !value.trim_start().starts_with(label),
                "{label} value not at column 10: {value:?}"
            );
            assert!(!value.trim().is_empty(), "{label} has no value: {value:?}");
        }

        // The live window follows the fields and closes on its own bottom.
        let box_top = rows
            .iter()
            .position(|row| row.contains("┌─ its window, live ─"))
            .expect("window box");
        assert!(box_top > detail_at, "the box comes after the fields");
        assert!(rows[box_top + 1].contains("Trust this folder?"));
        assert_eq!(cell_ch(&screen, 29, box_top as u16), "┌");
        let box_bottom = (box_top as u16 + 1..58)
            .find(|y| cell_ch(&screen, 95, *y) == "┘")
            .expect("box bottom") as usize;
        assert_eq!(cell_ch(&screen, 29, box_bottom as u16), "└");

        // The key line closes the detail; the hints keep the last row.
        assert!(
            rows[box_bottom + 1].contains("o Open window"),
            "{:?}",
            rows[box_bottom + 1]
        );
        assert!(rows[box_bottom + 1].contains("answer it first"));
        assert!(rows[57].contains("q close"), "{:?}", rows[57]);
    }

    #[test]
    fn no_cell_holds_an_escape_byte() {
        for (width, height) in [(110u16, 35u16), (96, 58), (60, 20)] {
            let mut workspace = sample();
            workspace.goal = "goal \u{1b}[31mred\u{1b}[0m".to_string();
            workspace.log[0].text = "oops \u{1b}]0;title\u{7}".to_string();
            let screen = render(&workspace, width, height);
            for y in 0..height {
                for x in 0..width {
                    let ch = cell_ch(&screen, x, y);
                    assert!(
                        !ch.contains('\u{1b}') && !ch.contains('\u{7}'),
                        "escape reached ({x},{y}) at {width}x{height}: {ch:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_flow_wires_align_under_their_boxes() {
        let screen = render(&sample(), 96, 58);

        // The orchestrator's box: its bottom tee sits one column in from the
        // left edge, and the trunk drops straight from there.
        let orch_top = (7..20)
            .find(|y| cell_ch(&screen, 29, *y) == "╭")
            .expect("orchestrator box");
        let orch_bottom = orch_top + 2;
        assert_eq!(cell_ch(&screen, 29, orch_bottom), "╰", "rounded corner");
        assert_eq!(cell_ch(&screen, 30, orch_bottom), "─");
        assert_eq!(cell_ch(&screen, 31, orch_bottom), "┬", "the trunk's tee");
        for y in (orch_bottom + 1)..=(orch_bottom + 2) {
            assert_eq!(cell_ch(&screen, 31, y), "│", "trunk broke at row {y}");
        }
        // The trunk tees into `api` on that box's middle row.
        assert_eq!(cell_ch(&screen, 31, orch_bottom + 3), "├", "tee into api");

        // `api` sits at the indent; the arrow into it ends beside its corner.
        let api_top = (7..25)
            .find(|y| cell_ch(&screen, 34, *y) == "╔")
            .expect("api box");
        assert_eq!(cell_ch(&screen, 33, api_top + 2), "▶", "arrow into api");

        // A dependent's edge: down from under `api`, then right into `web`,
        // which sits one step deeper.
        let web_left = 34 + FLOW_STEP;
        let web_top = (api_top..40)
            .find(|y| cell_ch(&screen, web_left, *y) == "╭")
            .expect("web box");
        let web_mid = web_top + 2;
        assert_eq!(
            cell_ch(&screen, web_left - 1, web_mid),
            "▶",
            "arrow into web"
        );
        assert_eq!(cell_ch(&screen, web_left - 2, web_mid), "╰", "edge corner");
        for y in (api_top + 5)..web_mid {
            assert_eq!(
                cell_ch(&screen, web_left - 2, y),
                "╎",
                "dashed edge at row {y}"
            );
        }
    }

    #[test]
    fn the_reviewer_lane_connects_to_every_branch() {
        let screen = render(&sample(), 96, 58);
        // The spine is the busiest vertical run right of the builder boxes.
        let (spine, bars) = (60..96)
            .map(|x| {
                (
                    x,
                    (6..40).filter(|y| cell_ch(&screen, x, *y) == "│").count(),
                )
            })
            .max_by_key(|(_, bars)| *bars)
            .expect("a lane spine");
        assert!(bars >= 2, "no lane spine found: {bars} bars at {spine}");

        // Each reviewed branch leaves its box on that box's middle row and
        // turns onto the spine.
        let mut joints = Vec::new();
        for y in 6..40 {
            let ch = cell_ch(&screen, spine, y);
            if matches!(ch.as_str(), "┐" | "┘" | "├" | "┼") {
                joints.push((y, ch));
            }
        }
        assert!(joints.len() >= 2, "the lane joins once: {joints:?}");
        for (y, ch) in &joints {
            // A merged junction keeps a run on at least one side of the spine.
            let left = cell_ch(&screen, spine - 1, *y);
            let right = cell_ch(&screen, spine + 1, *y);
            assert!(
                matches!(left.as_str(), "─" | "┼") || matches!(right.as_str(), "─" | "┼"),
                "joint {ch} at {y} has no run into it: {left:?} {right:?}"
            );
        }

        // The reviewer's arrow leaves the spine, and its box starts two
        // columns later.
        let (arrow_row, _) = joints
            .iter()
            .find(|(y, _)| cell_ch(&screen, spine + 3, *y) == "▶")
            .expect("an arrow into the reviewer");
        assert_eq!(cell_ch(&screen, spine + 1, *arrow_row), "─");
        assert_eq!(cell_ch(&screen, spine + 2, *arrow_row), "─");
        let box_left = spine + 4;
        assert_eq!(
            cell_ch(&screen, box_left, *arrow_row),
            "│",
            "the reviewer's box rail"
        );
        assert!(
            (0..=*arrow_row).any(|y| cell_ch(&screen, box_left, y) == "╭"),
            "the reviewer's box top"
        );
    }

    #[test]
    fn glyph_tables_match_the_reference_rows() {
        for (state, glyph, tone) in [
            (AgentState::Planned, '○', Tone::Dim),
            (AgentState::Running, '●', Tone::Ok),
            (AgentState::Idle, '◐', Tone::Accent),
            (AgentState::Waits, '◆', Tone::Warn),
            (AgentState::Done, '✓', Tone::Ok),
            (AgentState::Blocked, '✕', Tone::Error),
            (AgentState::Failed, '✕', Tone::Error),
        ] {
            assert_eq!(state.look(), (glyph, tone), "{state:?}");
        }
        for (mark, glyph, tone) in [
            (StageMark::Done, '✓', Tone::Ok),
            (StageMark::Now, '●', Tone::Accent),
            (StageMark::Open, '◆', Tone::Warn),
            (StageMark::Gate, '◇', Tone::Dim),
            (StageMark::Todo, '○', Tone::Dim),
        ] {
            assert_eq!(mark.look(), (glyph, tone), "{mark:?}");
        }
    }

    #[test]
    fn the_palette_carries_the_twelve_reference_tones() {
        let p = palette();
        assert_eq!(p.tones().len(), 12);
        assert_eq!(p.bright, (0xe8, 0xea, 0xf0));
        assert_eq!(p.accent, (0x6f, 0xa8, 0xff));
        assert_eq!(p.accent_bright, (0x9a, 0xc2, 0xff));
        assert_eq!(p.chrome, (0x4e, 0x69, 0x91));
        assert_eq!(p.warn, (0xf4, 0xbe, 0x5c));
        assert_eq!(p.ok, (0x98, 0xc3, 0x79));
        assert_eq!(p.error, (0xe0, 0x6c, 0x75));
        assert_eq!(p.dim, (0x9a, 0xa3, 0xad));
        assert_eq!(p.coral, (0xf0, 0x8a, 0x7e));
        assert_eq!(p.cyan, (0x65, 0xcb, 0xd4));
        assert_eq!(p.violet, (0xb9, 0x94, 0xf0));
        assert_eq!(p.pink, (0xe5, 0x8f, 0xc0));
        assert_eq!(Tone::Cyan.rgb(&p), p.cyan);
        assert_eq!(Tone::Pink.rgb(&p), p.pink);
        assert_eq!(Tone::Coral.rgb(&p), p.coral);
        assert_eq!(Tone::AccentBright.rgb(&p), p.accent_bright);
    }

    #[test]
    fn the_title_falls_back_to_the_clock_without_waiting_rows() {
        let mut workspace = sample();
        for agent in &mut workspace.agents {
            agent.state = AgentState::Running;
        }
        let screen = render(&workspace, 96, 30);
        let title = row_text(&screen, 0, 96);
        assert!(!title.contains("needs you"), "{title:?}");
        assert!(title.trim_end().ends_with("12:07"), "{title:?}");
        // No strip either, so the body starts one blank row after the rule.
        assert!(row_text(&screen, 4, 96).trim().is_empty());
        assert!(
            row_text(&screen, 5, 96).starts_with("─ ROLES ─"),
            "body moved"
        );
        assert!(screen.cell(96 - 2, 0).unwrap().fg.is_some());
    }

    #[test]
    fn tabs_highlight_the_active_one() {
        let mut workspace = sample();
        workspace.tab = Tab::Tasks;
        let screen = render(&workspace, 100, 30);
        let tabs = row_text(&screen, 1, 100);
        assert!(tabs.contains("3 TASKS"), "{tabs:?}");
        assert!(!tabs.contains("MISSION2"), "tabs ran together: {tabs:?}");
        for label in ["1 MISSION", "2 AGENTS", "3 TASKS", "4 LOG"] {
            let at = tabs.find(label).expect(label) + label.len();
            assert_eq!(&tabs[at..at + 3], "   ", "{label} gap: {tabs:?}");
        }
        let number_x = (0..100)
            .find(|x| cell_ch(&screen, *x, 1) == "3")
            .expect("tasks number painted");
        let cell = screen.cell(number_x, 1).unwrap();
        assert!(cell.bold, "active tab not bold");
        assert_eq!(cell.fg, Some(palette().accent));
        let inactive = screen.cell(2, 1).unwrap();
        assert!(!inactive.bold);
        assert_eq!(inactive.fg, Some(palette().dim));
    }

    #[test]
    fn mission_splits_at_the_fixed_left_column() {
        let screen = render(&sample(), 100, 30);
        for y in 6..28 {
            assert_eq!(cell_ch(&screen, LEFT_COLUMN, y), "│", "row {y}");
            // The right column starts two columns later, never against the
            // divider.
            assert_eq!(cell_ch(&screen, LEFT_COLUMN + 1, y), "", "row {y}");
        }
    }

    #[test]
    fn the_left_column_keeps_its_rule_off_the_divider() {
        let screen = render(&sample(), 100, 30);
        let header = row_text(&screen, 6, 100);
        assert_eq!(visible_width(&header), 100);
        let tail = from_col(&screen, 6, LEFT_COLUMN - 2);
        assert!(tail.starts_with("─ │"), "air before the divider: {tail:?}");
    }

    #[test]
    fn wide_glyph_names_do_not_shift_the_split() {
        let mut workspace = sample();
        workspace.agents[0].name = "编排者超长名字".to_string();
        let screen = render(&workspace, 100, 30);
        for y in 6..28 {
            assert_eq!(cell_ch(&screen, LEFT_COLUMN, y), "│", "row {y}");
        }
    }

    #[test]
    fn stages_show_their_state_glyphs() {
        let screen = render(&sample(), 100, 34);
        let body: Vec<String> = (6..34).map(|y| row_text(&screen, y, 100)).collect();
        let joined = body.join("\n");
        assert!(joined.contains("✓ Plan"), "{joined}");
        assert!(joined.contains("● Build"), "{joined}");
        assert!(joined.contains("0/3"), "{joined}");
        assert!(joined.contains("◇ MR OK?"), "{joined}");
        assert!(joined.contains("○ Teardown"), "{joined}");
    }

    #[test]
    fn agents_tab_columns_never_run_together() {
        let mut workspace = sample();
        workspace.tab = Tab::Agents;
        // "blocked" is the longest state; with a narrow state column it used
        // to spill into the name.
        workspace.agents[2].state = AgentState::Blocked;
        let screen = render(&workspace, 100, 30);
        let rows: Vec<String> = (6..12).map(|y| row_text(&screen, y, 100)).collect();
        assert!(
            !rows.iter().any(|row| row.contains("blockedstore")),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("store")), "{rows:?}");
    }

    #[test]
    fn tasks_tab_shows_id_and_command() {
        let mut workspace = sample();
        workspace.tab = Tab::Tasks;
        let screen = render(&workspace, 100, 30);
        let body: Vec<String> = (6..28).map(|y| row_text(&screen, y, 100)).collect();
        let joined = body.join("\n");
        assert!(joined.contains("t1a2060"), "{joined}");
        assert!(joined.contains("cargo test"), "{joined}");
    }

    #[test]
    fn log_tab_keeps_the_hint_row_intact() {
        let mut workspace = sample();
        workspace.tab = Tab::Log;
        let screen = render(&workspace, 100, 60);
        let hints = row_text(&screen, 59, 100);
        assert!(hints.contains("q close"), "footer compressed: {hints:?}");
        assert!(row_text(&screen, 6, 100).contains("12:07"), "log offset");
    }

    #[test]
    fn body_overflow_is_reported_not_painted_over_the_footer() {
        let mut workspace = sample();
        workspace.stages = (0..80)
            .map(|i| stage(&format!("stage-{i}"), StageMark::Todo, ""))
            .collect();
        let screen = render(&workspace, 100, 24);
        let mut probe = Screen::new(100, 24);
        let drawn = draw(&workspace, &palette(), &mut probe);
        assert!(drawn.overflow > 0, "overflow not reported");
        let hints = row_text(&screen, 23, 100);
        assert!(hints.contains("q close"), "{hints:?}");
    }

    #[test]
    fn hints_offer_only_the_keys_that_apply() {
        // sample() selects "api", which waits on a person.
        let workspace = sample();
        let screen = render(&workspace, 120, 30);
        let waiting = row_text(&screen, 29, 120);
        assert!(waiting.contains("a answer"), "{waiting:?}");
        assert!(!waiting.contains("r retry"), "{waiting:?}");

        // A planned row with no question and no retry offers neither.
        let mut workspace = sample();
        workspace.selected = 1;
        let screen = render(&workspace, 120, 30);
        let planned = row_text(&screen, 29, 120);
        assert!(!planned.contains("a answer"), "{planned:?}");
        assert!(!planned.contains("r retry"), "{planned:?}");
        assert!(planned.contains("s say"), "{planned:?}");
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
        let screen = render(&workspace, 100, 30);
        let row = row_text(&screen, 28, 100);
        assert!(row.contains("say"), "prompt missing: {row:?}");
        assert!(row.contains("hello"), "draft missing: {row:?}");
        assert!(row.contains("ctx 4%"), "context gauge missing: {row:?}");
    }

    #[test]
    fn narrow_screens_still_draw_their_frame() {
        for (width, height) in [(40u16, 12u16), (50, 16), (60, 20), (69, 18)] {
            let screen = render(&sample(), width, height);
            assert!(
                row_text(&screen, 0, width).starts_with("aish"),
                "{width}x{height} lost its title"
            );
            let hints = row_text(&screen, height - 1, width);
            assert!(hints.contains("q close"), "{width}x{height}: {hints:?}");
            assert!(
                !row_text(&screen, height - 2, width).contains("│"),
                "{width}x{height} body ran into the footer"
            );
        }
    }

    #[test]
    fn below_seventy_columns_the_left_column_gives_way() {
        let wide = render(&sample(), 96, 40);
        assert_eq!(cell_ch(&wide, LEFT_COLUMN, 6), "│");
        let narrow = render(&sample(), 60, 40);
        assert_eq!(
            cell_ch(&narrow, 20, 6),
            "│",
            "{:?}",
            row_text(&narrow, 6, 60)
        );
        assert_ne!(
            cell_ch(&narrow, LEFT_COLUMN, 6),
            "│",
            "divider did not move left: {:?}",
            row_text(&narrow, 6, 60)
        );
    }

    #[test]
    fn the_selected_row_identifies_the_ticket_it_addresses() {
        let workspace = sample();
        assert_eq!(workspace.selected_agent().unwrap().id, "tk-api");
        let mut moved = workspace.clone();
        moved.step_selection(1);
        assert_eq!(moved.selected_agent().unwrap().id, "tk-web");
    }

    #[test]
    fn selection_clamps_at_both_ends() {
        let mut workspace = sample();
        workspace.step_selection(-10);
        assert_eq!(workspace.selected, 0);
        workspace.step_selection(999);
        assert_eq!(workspace.selected, workspace.agents.len() - 1);
    }

    #[test]
    fn the_composer_refuses_to_open_twice() {
        let mut workspace = sample();
        assert!(workspace.open_composer(Composer::Say, ""));
        assert!(
            !workspace.open_composer(Composer::Answer, "x"),
            "a second open would redirect text mid-sentence"
        );
        assert_eq!(workspace.composer, Composer::Say);
        assert_eq!(workspace.draft.as_deref(), Some(""));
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
        workspace.backspace();
        assert_eq!(workspace.draft.as_deref(), Some("中文"));
    }

    #[test]
    fn taking_the_draft_closes_the_composer() {
        let mut workspace = sample();
        workspace.open_composer(Composer::Answer, "seed");
        let (purpose, text) = workspace.take_draft();
        assert_eq!(purpose, Composer::Answer);
        assert_eq!(text, "seed");
        assert_eq!(workspace.composer, Composer::Closed);
        assert!(workspace.draft.is_none());
    }

    #[test]
    fn typing_without_a_composer_does_nothing() {
        let mut workspace = sample();
        workspace.insert_char('x');
        workspace.backspace();
        assert!(workspace.draft.is_none());
    }

    #[test]
    fn tab_rotation_wraps_both_ways() {
        assert_eq!(Tab::Log.next(), Tab::Mission);
        assert_eq!(Tab::Mission.previous(), Tab::Log);
        assert_eq!(Tab::from_digit(3), Some(Tab::Tasks));
        assert_eq!(Tab::from_digit(9), None);
        assert_eq!(Tab::from_digit(0), None);
    }

    #[test]
    fn truncate_never_splits_a_wide_glyph() {
        assert_eq!(truncate("中文字", 3), "中");
        assert_eq!(truncate("abc", 2), "ab");
        assert_eq!(truncate("abc", 10), "abc");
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
    fn a_stage_mark_falls_back_to_the_legacy_flags() {
        let done = StageLine {
            name: "x".to_string(),
            done: true,
            current: false,
            progress: String::new(),
            mark: StageMark::Todo,
        };
        assert_eq!(done.mark(), StageMark::Done);
        let now = StageLine {
            done: false,
            current: true,
            ..done.clone()
        };
        assert_eq!(now.mark(), StageMark::Now);
        let open = StageLine {
            done: false,
            current: false,
            mark: StageMark::Open,
            ..now
        };
        assert_eq!(open.mark(), StageMark::Open);
    }

    #[test]
    fn an_empty_workspace_still_draws_its_frame() {
        let workspace = Workspace::default();
        let screen = render(&workspace, 80, 24);
        assert!(row_text(&screen, 0, 80).starts_with("aish"));
        assert!(row_text(&screen, 4, 80).trim().is_empty());
        assert!(row_text(&screen, 5, 80).starts_with("─ ROLES ─"));
        assert!(row_text(&screen, 23, 80).contains("q close"));
    }
}
