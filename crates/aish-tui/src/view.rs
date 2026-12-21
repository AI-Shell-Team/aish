//! The console's layout: a pure function from [`Panel`] + size to [`Screen`].
//!
//! No clock, no I/O, no state mutation. That is what makes the golden tests
//! assert cell rows without a terminal, and what lets the motion layer
//! (`motion.rs`) re-derive the same geometry without a second copy of the
//! layout rules.
//!
//! Structure (the board layout):
//!
//! ```text
//!  ◆ aish supervisor  ⣾ planning   sessions 3/4  ▲2 needs you  auto 12  ctx ▕██▁▁▁▁▁▏18%   aish›exec  14:05
//! ┌ CHAT 2 ───────────────────────────────┐┌ AUTO 12 ──────────────────────────────┐
//! │ you   …                               ││ ✓ s2 read  ~/.kube/config  LOW  14:05 │
//! │ sup  ▌◆ s2 HIGH kubectl delete …      │├ AGENDA ───────────────────────────────┤
//! │      ▌为什么：轮换需先删旧 secret     ││ ✓ ① 备份 staging secret  s2   done     │
//! │      ▌y 批准 n 拒绝 ⏎ 详情             │├ SESSIONS 3/4 ─────────────────────────┤
//! │                                       ││ s1 aish ④ changelog    ▕██▁▁▏ 41%     │
//! │                                       │├ WATCH 5 ──────────────────────────────┤
//! │                                       ││ ● disk /  71%  ▁▂▃▄▅▆▇█  ok  13:59    │
//! └───────────────────────────────────────┘└───────────────────────────────────────┘
//!  ❯ draft_
//!  ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                [INPUT]   Ctrl+C 退出
//!
//! The bottom row is the only text this module does not own: it comes from
//! `crate::text`, which reads `shell.board.hint_*` from the active locale, so a
//! translated panel never renders a dotted key and every translation is held to
//! the same width budget at the 100-column floor (`text::tests`).
//! ```

use unicode_width::UnicodeWidthChar;

use crate::render::{visible_width, Palette, Tone};
use crate::screen::{CellStyle, Screen};
use crate::state::{
    AgendaItem, AgendaState, AutoHeading, AutoRow, CardState, Detail, Focus, Header, Panel,
    ScheduleRow, Section, SessionRow, SessionState, SideItem, Snapshot, TimelineItem, ToolCallRow,
    WatchRow, Who,
};

/// Below this width the layout only prints the fallback message.
pub const MIN_WIDTH: u16 = 80;
/// Below this height the layout only prints the fallback message.
pub const MIN_HEIGHT: u16 = 24;

/// The fallback line, shown when the terminal is below [`MIN_WIDTH`] ×
/// [`MIN_HEIGHT`].
pub const TOO_SMALL: &str = "aish supervisor needs 80×24";

/// CHAT's share of the body width, in percent.
const CHAT_SHARE: u16 = 55;
/// Narrowest SIDE column the split gives up room for (80-column floor).
const SIDE_MIN_WIDTH: u16 = 38;
/// Below this width the SIDE column uses its compact row geometry.
const COMPACT_SIDE_MAX_WIDTH: u16 = 45;
/// Task column width in a compact SIDE column.
const COMPACT_TASK_WIDTH: u16 = 4;
/// Reserve for the context meter in a compact SIDE column. The meter itself is
/// always ten cells; the roomy layout keeps two extra trailing cells, but the
/// narrow one gives them to the session state.
const COMPACT_METER_WIDTH: u16 = 10;
/// Backend column cap in a compact SIDE column, so a long worker name cannot
/// squeeze the session state label below its readable width.
const COMPACT_BACKEND_WIDTH: u16 = 4;
/// Below this width the key-hint row switches to the compact translations.
const FULL_HINT_WIDTH: u16 = 100;

/// Below this width the WATCH rows drop their trend line (§2, 100–119 columns).
const TREND_MIN_WIDTH: u16 = 120;

/// Background of a live approval card (§4).
pub const SURFACE: (u8, u8, u8) = (0x1c, 0x22, 0x2e);
/// Background of the selected approval card, and of a watch row out of range.
pub const SURFACE_WARN: (u8, u8, u8) = (0x2e, 0x26, 0x16);

/// Sparkline ramp, lowest first.
pub(crate) const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// CHAT speaker column, offset from the pane's left border.
pub(crate) const SPEAKER_X: u16 = 2;
/// CHAT message text column, offset from the pane's left border.
pub(crate) const MESSAGE_X: u16 = 8;
/// The `▌` column of a card, offset from the pane's left border.
pub(crate) const CARD_BAR_X: u16 = 7;
/// CHAT card text column, offset from the pane's left border.
pub(crate) const CARD_TEXT_X: u16 = 8;
/// Width of the `HH:MM` column at the right edge of a CHAT message row.
const AT_WIDTH: u16 = 5;

/// Minimum rows one right-hand section gets, header included.
const MIN_SECTION: u16 = 3;

/// Task column width in the SESSIONS rows.
const TASK_WIDTH: u16 = 12;
/// Right-hand columns the SESSIONS meter takes.
const METER_WIDTH: u16 = 12;

// ───────────────────────────────────────────────────────────────────────────
// Text helpers
// ───────────────────────────────────────────────────────────────────────────

/// Clip `text` to `width` display columns, never splitting a wide glyph.
pub(crate) fn truncate(text: &str, width: u16) -> String {
    let limit = usize::from(width);
    if usize::from(visible_width(text)) <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    // One column goes to the ellipsis.
    let budget = limit - 1;
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let advance = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + advance > budget {
            break;
        }
        used += advance;
        out.push(ch);
    }
    out.push('…');
    out
}

/// `text` in exactly `width` cells: padded with spaces, or clipped.
pub(crate) fn fit(text: &str, width: u16) -> String {
    let cut = truncate(text, width);
    let used = usize::from(visible_width(&cut));
    let mut out = cut;
    out.push_str(&" ".repeat(usize::from(width).saturating_sub(used)));
    out
}

/// Right-align `text` inside `width` cells.
fn fit_right(text: &str, width: u16) -> String {
    let cut = truncate(text, width);
    let used = usize::from(visible_width(&cut));
    let mut out = " ".repeat(usize::from(width).saturating_sub(used));
    out.push_str(&cut);
    out
}

/// Greedy wrap on spaces; a word wider than `width` is split between glyphs.
///
/// The split path is what makes a run of CJK text (which has no spaces at all)
/// wrap instead of being cut at the pane edge, and it never drops a character:
/// a wrapped line is a continuation, and a lost character would silently edit
/// the conversation.
pub(crate) fn wrap(text: &str, width: u16) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out: Vec<String> = Vec::new();
    for paragraph in text.split('\n') {
        out.extend(wrap_paragraph(paragraph, width));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// One paragraph, greedy on spaces, split between glyphs when a single word is
/// wider than the line.
fn wrap_paragraph(text: &str, width: u16) -> Vec<String> {
    let limit = usize::from(width);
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
            // The word alone is wider than a line: take as many glyphs as fit.
            let mut taken = 0usize;
            let mut used = 0usize;
            for ch in rest.chars() {
                let advance = UnicodeWidthChar::width(ch).unwrap_or(0);
                if used + advance > limit {
                    break;
                }
                used += advance;
                taken += 1;
            }
            if taken == 0 {
                // A single glyph wider than the whole line: emit it alone
                // rather than looping forever on an empty line.
                taken = 1;
            }
            let head: String = rest.chars().take(taken).collect();
            rest = rest.chars().skip(taken).collect();
            out.push(head);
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

/// The six-cell context meter, `▕██▁▁▁▁▏`.
pub(crate) fn ctx_bar(frac: f32, cells: u16) -> String {
    let filled = ((frac.clamp(0.0, 1.0) * f32::from(cells)).round() as u16).min(cells);
    let mut out = String::from("▕");
    out.push_str(&"█".repeat(usize::from(filled)));
    out.push_str(&"▁".repeat(usize::from(cells - filled)));
    out.push('▏');
    out
}

/// The tone a context meter paints in: hurting at 70% and above.
pub(crate) fn ctx_tone(frac: f32) -> Tone {
    if frac >= 0.7 {
        Tone::Warn
    } else {
        Tone::Accent
    }
}

/// Sparkline of the last eight samples, oldest on the left.
pub(crate) fn sparkline(history: &[f32]) -> String {
    if history.is_empty() {
        return " ".repeat(SPARK.len());
    }
    let recent: Vec<f32> = history.iter().rev().take(8).rev().copied().collect();
    let lo = recent.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = recent.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = if (hi - lo).abs() < f32::EPSILON {
        1.0
    } else {
        hi - lo
    };
    let mut out: String = " ".repeat(SPARK.len() - recent.len());
    for value in recent {
        let at = ((value - lo) / span * 7.0).round().clamp(0.0, 7.0) as usize;
        out.push(SPARK[at]);
    }
    out
}

/// A supervisor message's tone, from its leading glyph (§2.1).
pub(crate) fn message_tone(text: &str) -> Tone {
    match text.chars().next() {
        Some('✓') => Tone::Ok,
        Some('✗') => Tone::Error,
        Some('▲') => Tone::Warn,
        Some('→') | Some('↶') | Some('■') => Tone::AccentBright,
        _ => Tone::Bright,
    }
}

/// The tone of one session lifecycle, shared by the SIDE rows and the hub
/// roster so a state cannot be one colour on the board and another in the hub.
pub(crate) fn state_tone(state: SessionState) -> Tone {
    match state {
        SessionState::Running => Tone::Accent,
        SessionState::Waiting => Tone::Warn,
        SessionState::Answer => Tone::Warn,
        SessionState::Review => Tone::Cyan,
        // Live like a running turn: the worker is up and the person can talk to
        // it, which is the opposite of a settled row.
        SessionState::Listening => Tone::Accent,
        SessionState::Idle => Tone::Dim,
        SessionState::Done => Tone::Ok,
        SessionState::Failed => Tone::Error,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Geometry
// ───────────────────────────────────────────────────────────────────────────

/// One painted row of the CHAT timeline.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatRow {
    /// Speaker, on the first row of a message or card only.
    pub who: Option<Who>,
    /// The card this row belongs to, if any.
    pub card: Option<String>,
    /// Ordinal of this row inside its card, so the arrival glow can stagger.
    pub card_row: u8,
    /// Index of the timeline item this row belongs to.
    pub item: usize,
    /// The card is still pending.
    pub live: bool,
    /// The card is the CHAT selection.
    pub selected: bool,
    /// Row tone.
    pub tone: Tone,
    /// Row text.
    pub text: String,
    /// `HH:MM` for a message's first row; a card carries its own verdict time.
    pub at: Option<String>,
}

/// CHAT's rectangle, flattened rows and window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatGeom {
    /// Left border column.
    pub x0: u16,
    /// Top border row.
    pub y0: u16,
    /// Right border column.
    pub x1: u16,
    /// Bottom border row.
    pub y1: u16,
    /// Every row of the timeline, oldest first.
    pub rows: Vec<ChatRow>,
    /// Index of the first painted row.
    pub start: usize,
    /// How many rows are painted.
    pub painted: usize,
    /// The timeline is scrolled up from the bottom by this many rows.
    pub scrolled: u16,
    /// The largest meaningful scroll for this geometry. `↑` clamps against it
    /// so holding the key cannot bank a scroll larger than the timeline.
    pub max_scroll: u16,
    /// Rows hidden above the window.
    pub hidden_above: usize,
    /// The selected card is off screen, so `y`/`n` must not decide it.
    pub card_hidden: bool,
    /// The newest message: its timeline index, first painted row and the
    /// column budget one wrapped line gets. `None` when it is off screen.
    pub newest_message: Option<(usize, usize, u16)>,
}

impl ChatGeom {
    /// The painted rows, paired with their screen row.
    pub(crate) fn visible(&self) -> impl Iterator<Item = (u16, &ChatRow)> {
        let top = self.y0 + 1;
        self.rows
            .iter()
            .skip(self.start)
            .take(self.painted)
            .enumerate()
            .map(move |(offset, row)| (top + offset as u16, row))
    }

    /// The parts of the frame the state must adopt after painting.
    pub(crate) fn window(&self) -> ChatWindow {
        ChatWindow {
            total: self.rows.len(),
            scrolled: self.scrolled,
            max_scroll: self.max_scroll,
            card_hidden: self.card_hidden,
            anchor: self.rows.get(self.start).map(|row| ChatAnchor {
                text: row.text.clone(),
                card_row: row.card_row,
                index: self.start,
            }),
        }
    }
}

/// The row at the top of a painted window, so the same row can be found again
/// after the timeline is rebuilt.
///
/// The timeline is rebuilt wholesale every snapshot and the shell's notice ring
/// is capped, so a browsing window would slide under the cursor whenever a line
/// is appended — and once the ring is full, a line is also dropped from the
/// front, which a row count cannot see. Anchoring on the row itself keeps the
/// line being read exactly where it is in both cases. [`ChatAnchor::index`]
/// disambiguates repeated text: the match nearest the old position wins, so two
/// identical lines cannot swap the window between frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatAnchor {
    /// The row's text.
    pub text: String,
    /// The row's ordinal inside its card, so a specific line is anchored.
    pub card_row: u8,
    /// The row index it had, to break ties between identical lines.
    pub index: usize,
}

/// What the state learns from the frame that was actually painted.
///
/// The layout is the only thing that knows where the window ended up: a pinned
/// card offsets it, and a browsing window moves with the timeline's growth. The
/// keys act on this, not on the anchor they last wrote, so `↑` starts from the
/// row on screen and `y`/`n` answer only a card the person can see.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ChatWindow {
    /// Rows the timeline flattened to.
    pub total: usize,
    /// Scroll the frame painted, in rows up from the bottom.
    pub scrolled: u16,
    /// The largest meaningful scroll for this frame.
    pub max_scroll: u16,
    /// The selected card is not fully on screen, so it cannot be answered.
    pub card_hidden: bool,
    /// The row at the top of the window, to keep it still across a rebuild.
    pub anchor: Option<ChatAnchor>,
}

/// Which notice a CHAT title-tail segment carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailKind {
    /// The supervisor's phase sentence.
    Phase,
    /// The transient feedback line the last key produced.
    Hint,
    /// The standing "someone needs you" notice.
    Pending,
    /// How far the window is from the newest row, and the key that returns.
    Newer,
}

/// One segment of CHAT's title tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatTailSegment {
    /// What the segment says.
    pub kind: TailKind,
    /// Its text, already truncated to fit.
    pub text: String,
    /// Column it starts at.
    pub x: u16,
    /// Its width in columns.
    pub width: u16,
}

/// The CHAT title tail: one standing notice plus the off-bottom navigation
/// signal, laid out for painting.
///
/// The tail is right-aligned, so the navigation signal is added last and sits
/// at the right edge: it is the one segment a person scrolled away from the
/// newest row needs, and it must survive a phase sentence or a transient hint
/// that would otherwise fill the row. The notice is truncated to whatever room
/// is left rather than dropped, so a key's feedback still lands even when the
/// window is scrolled.
///
/// [`ChatTail::text`] is the concatenation the segments paint, trailing space
/// included, for tests and callers that only need the string;
/// [`ChatTail::segments`] says where each part landed, so the motion layer can
/// breathe the pending notice without guessing at columns and the painter can
/// give the navigation signal its own tone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChatTail {
    /// The whole right-aligned string, trailing space included.
    pub text: String,
    /// The segments, left to right.
    pub segments: Vec<ChatTailSegment>,
}

/// The narrowest a notice may be before it is dropped in favour of the
/// navigation signal alone: below this, `truncate` would leave an ellipsis and
/// no word.
const MIN_NOTICE: u16 = 8;

/// Compose CHAT's title tail for one frame.
///
/// The row count is the geometry's own `scrolled` — the number of rows between
/// the bottom of the window and the newest row — never a guessed unread count.
/// It is therefore exact for the frame the person is looking at, and it
/// disappears the moment the window reaches the newest row.
pub(crate) fn chat_tail(panel: &Panel, chat: &ChatGeom) -> ChatTail {
    let notice = chat_notice(panel);
    let nav = (chat.scrolled > 0).then(|| crate::text::chat_newer(panel.focus, chat.scrolled));
    // `tail_text` paints at `x1 - (visible_width(tail) + 1)` and only when
    // `x1 > x0 + visible_width(tail) + 3`. With the trailing space the body is
    // one column narrower than the tail, so the body budget is `x1 - x0 - 5`.
    let budget = chat.x1.saturating_sub(chat.x0).saturating_sub(5);
    let mut texts: Vec<(TailKind, String)> = Vec::new();
    match (notice, nav) {
        (Some((kind, notice)), Some(nav)) => {
            let room = budget.saturating_sub(visible_width(&nav) + 2);
            if room >= MIN_NOTICE {
                texts.push((kind, truncate(&notice, room)));
                texts.push((TailKind::Newer, nav));
            } else {
                // Not even a word fits beside the signal: the signal wins,
                // because it is the only way back to the newest row.
                texts.push((TailKind::Newer, nav));
            }
        }
        (Some((kind, notice)), None) => texts.push((kind, truncate(&notice, budget))),
        (None, Some(nav)) => texts.push((TailKind::Newer, nav)),
        (None, None) => {
            return ChatTail::default();
        }
    }
    let widths: Vec<u16> = texts.iter().map(|(_, text)| visible_width(text)).collect();
    let body: u16 =
        widths.iter().copied().sum::<u16>() + 2 * (texts.len() as u16).saturating_sub(1);
    // One trailing space, exactly as `tail_text` expects: the last glyph then
    // ends one column before the border.
    let text = format!(
        "{} ",
        texts
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("  ")
    );
    let mut x = chat.x1.saturating_sub(body + 2);
    let mut segments = Vec::with_capacity(texts.len());
    for ((kind, text), width) in texts.into_iter().zip(widths) {
        segments.push(ChatTailSegment {
            kind,
            text,
            x,
            width,
        });
        x = x.saturating_add(width + 2);
    }
    ChatTail { text, segments }
}

/// The one standing notice CHAT shows when it is not answering a key.
///
/// The order is the same one the tail has always used: a transient hint answers
/// the key that was just pressed; then the standing "someone needs you"; then
/// the phase sentence, so the pane a person is reading says the supervisor is
/// still working without them looking up at the title bar.
fn chat_notice(panel: &Panel) -> Option<(TailKind, String)> {
    let pending = panel.snapshot.pending_count();
    let phase = panel.snapshot.header.phase;
    if let Some(hint) = panel.hint.as_deref().filter(|text| !text.is_empty()) {
        Some((TailKind::Hint, format!("ⓘ {}", truncate(hint, 40))))
    } else if pending > 0 && panel.focus != Focus::Chat {
        // The wording follows the card: a watch proposal is not an approval,
        // and saying so made a board with one unanswered monitor look blocked.
        let text = match panel.snapshot.pending_kind() {
            Some(crate::state::CardKind::ProposedWatch) => crate::text::chat_watch_pending(),
            _ => crate::text::chat_pending(),
        };
        Some((TailKind::Pending, text))
    } else if phase.active() {
        Some((TailKind::Phase, format!("⣾ {}", phase.progress())))
    } else {
        None
    }
}

/// One painted row of a SIDE section: which snapshot index landed where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowSlot {
    /// Index into the section's snapshot rows.
    pub index: usize,
    /// Screen row.
    pub row: u16,
    /// Column the row's dependency arrow starts at, when it drew one.
    ///
    /// The arrow's position depends on the title's measured width, which only
    /// the painter knows. The motion layer used to recompute it as
    /// `x0 + 2 + 1 + width(n) + 1` and so recoloured three columns left of the
    /// real arrow — the title's first glyphs. The painter records where it
    /// actually put the arrow and the motion layer reads it.
    pub dep_arrow_x: Option<u16>,
}

/// A `… N more` marker in a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Marker {
    /// Rows hidden by this marker.
    pub hidden: usize,
    /// Screen row.
    pub row: u16,
}

/// One SIDE section's rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SectionGeom {
    /// The `├─ label ─┤` rule row; `None` for AUTO, whose label is the box title.
    pub rule: Option<u16>,
    /// Visible rows, in display order.
    pub slots: Vec<RowSlot>,
    /// `… N more` markers.
    pub markers: Vec<Marker>,
}

/// Where one session's rows sit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSlot {
    /// Index into `Snapshot::sessions`.
    pub index: usize,
    /// First row (id, backend, task, state, meter).
    pub row: u16,
    /// Second row (tool calls), equal to `row` when the session is idle.
    pub calls_row: u16,
    /// The session is idle: it owns a single row.
    pub single: bool,
    /// Column the state glyph / spinner starts at.
    pub state_x: u16,
    /// Column the context meter starts at.
    pub meter_x: u16,
    /// Column the tool list starts at (the `╰` marker).
    pub calls_x: u16,
    /// Column the tool list must stop before.
    pub calls_end: u16,
    /// Column each drawn tool call's verdict glyph sits at, oldest first.
    ///
    /// The painter advances by `name + 1 + 1` per call (the name, its trailing
    /// space, then the glyph), while the motion layer advanced by `name + 1` and
    /// so drifted one column left per extra call — a spinner that ended up
    /// painting over the previous call's `✓`. The painter records the real
    /// columns; the motion layer animates the glyphs where they are.
    pub tool_glyph_x: Vec<u16>,
}

/// SIDE's rectangle and row assignments.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SideGeom {
    /// Left border column.
    pub x0: u16,
    /// Top border row.
    pub y0: u16,
    /// Right border column.
    pub x1: u16,
    /// Bottom border row.
    pub y1: u16,
    /// AUTO content rows.
    pub auto: SectionGeom,
    /// AGENDA rows.
    pub agenda: SectionGeom,
    /// SESSIONS rows.
    pub sessions: SectionGeom,
    /// WATCH rows.
    pub watch: SectionGeom,
    /// Sessions placed on screen, in display order.
    pub session_slots: Vec<SessionSlot>,
    /// Every selectable row, in display order.
    pub items: Vec<SideItem>,
    /// The `u 撤销` hint is shown in the box title (assigned by `layout`).
    pub undo_hint: bool,
    /// Column the WATCH trend line starts at, when any row drew one.
    ///
    /// This used to be `x0 + 2 + 1 + 13 + 6 + 2`, which forgets the one-column
    /// gap the painter leaves before the name: the real trend line starts one
    /// column further right, so `watch_spark_x + 7` named the second-to-last
    /// cell instead of the newest one and the sample glow landed on the wrong
    /// glyph. It is derived from the same offsets the painter uses.
    pub watch_spark_x: Option<u16>,
}

/// The title bar's painted positions, for the motion layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HeaderGeom {
    /// The supervisor's state glyph, when the status segment was drawn.
    pub glyph_x: Option<u16>,
    /// The glyph the still frame draws there (`⣾`, `▲` or `●`).
    pub glyph: char,
    /// Where the phase word starts, when a phase is in flight.
    pub phase_x: Option<u16>,
    /// Where `▲N needs you` starts.
    pub needs_x: Option<u16>,
    /// Its width in columns.
    pub needs_len: u16,
    /// Where the supervisor context bar starts.
    pub ctx_bar_x: Option<u16>,
    /// Its cell count.
    pub ctx_cells: u16,
    /// Where `auto N` starts.
    pub auto_x: Option<u16>,
}

/// The whole frame's geometry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Layout {
    /// Frame width.
    pub width: u16,
    /// Frame height.
    pub height: u16,
    /// Width or height is below the minimum: only the fallback is painted.
    pub too_small: bool,
    /// CHAT pane.
    pub chat: ChatGeom,
    /// SIDE pane.
    pub side: SideGeom,
    /// Title-bar marks.
    pub header: HeaderGeom,
    /// The draft row.
    pub input_row: u16,
    /// The key-hint row.
    pub hint_row: u16,
}

/// One title-bar segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Segment {
    /// Column it starts at.
    pub x: u16,
    /// Its text.
    pub text: String,
    /// Its tone.
    pub tone: Tone,
    /// Whether it is bold.
    pub bold: bool,
}

/// The title bar, laid out for a width.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HeaderPlan {
    /// Left-hand segments, in column order.
    pub segments: Vec<Segment>,
    /// Right-hand text (`backends  clock`).
    pub right: String,
    /// Column the right-hand text starts at.
    pub right_x: u16,
    /// Marks the motion layer needs.
    pub marks: HeaderGeom,
}

/// `HH:MM` in the local timezone, the format every board timestamp uses.
///
/// One formatter for the whole panel: the shell's `clock_at` and this must
/// agree, or an incrementally appended line shows a different minute than a
/// snapshot line that arrived in the same second.
pub fn clock_at_secs(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|utc| utc.with_timezone(&chrono::Local))
        .map(|local| local.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// Lay out the title bar, dropping its optional segments until it fits (§2.1).
pub(crate) fn header_plan(snapshot: &Snapshot, width: u16) -> HeaderPlan {
    let header: &Header = &snapshot.header;
    let right = {
        let clock = if header.clock.is_empty() {
            String::new()
        } else {
            header.clock.clone()
        };
        if header.backends.is_empty() {
            clock
        } else if clock.is_empty() {
            header.backends.clone()
        } else {
            format!("{}  {}", header.backends, clock)
        }
    };
    let right_width = visible_width(&right);
    let right_x = width.saturating_sub(right_width + 1);

    let pending = snapshot.pending_count();
    // The state glyph is painted separately at `marks.glyph_x`; the label is
    // the words only, or the idle dot would be drawn twice.
    let busy_label = if header.phase.active() {
        header.phase.label()
    } else if pending > 0 {
        "waiting you"
    } else {
        "idle"
    };
    let busy_tone = if header.phase.active() {
        Tone::Cyan
    } else if pending > 0 {
        Tone::Warn
    } else {
        Tone::Dim
    };

    // Segments in priority order; the last ones are the first to go.
    let ctx = f32::from(header.ctx_percent) / 100.0;
    let proactive_label = if snapshot.proactive.mode.is_empty() {
        None
    } else {
        Some(crate::text::proactive_header_label(
            &snapshot.proactive.mode,
        ))
    };
    let mut optional: Vec<(String, Tone, bool)> = Vec::new();
    if pending > 0 {
        optional.push((format!("▲{pending} needs you"), Tone::Warn, true));
    }
    optional.push((format!("auto {}", header.auto_total), Tone::Dim, false));
    if let Some(label) = &proactive_label {
        optional.push((label.clone(), Tone::Cyan, false));
    }
    optional.push((
        format!("ctx {}{}%", ctx_bar(ctx, 6), header.ctx_percent),
        ctx_tone(ctx),
        false,
    ));
    let mut optional_short: Vec<(String, Tone, bool)> = Vec::new();
    if pending > 0 {
        optional_short.push((format!("▲{pending}"), Tone::Warn, true));
    }
    optional_short.push((format!("auto {}", header.auto_total), Tone::Dim, false));
    if let Some(label) = &proactive_label {
        optional_short.push((label.clone(), Tone::Cyan, false));
    }
    optional_short.push((format!("ctx {}%", header.ctx_percent), ctx_tone(ctx), false));

    let head = "◆ aish supervisor".to_string();
    let sessions = format!("sessions {}/{}", header.sessions_live, header.sessions_max);

    // Try the full form, then the short one, then drop trailing optional
    // segments one at a time (right to left), so the clock and the state
    // always survive.
    for variant in [&optional, &optional_short] {
        for keep in (0..=variant.len()).rev() {
            let mut x = 1 + visible_width(&head);
            let mut segments = vec![Segment {
                x: 1,
                text: head.clone(),
                tone: Tone::Bright,
                bold: true,
            }];
            x += 2;
            let glyph_x = x;
            let busy_x = glyph_x + 2;
            segments.push(Segment {
                x: busy_x,
                text: busy_label.to_string(),
                tone: busy_tone,
                bold: pending > 0 || header.phase.active(),
            });
            x = busy_x + visible_width(busy_label);
            x += 1;
            x += 3;
            segments.push(Segment {
                x,
                text: sessions.clone(),
                tone: Tone::Violet,
                bold: false,
            });
            x += visible_width(&sessions);
            let mut needs_x = None;
            let mut needs_len = 0;
            let mut ctx_bar_x = None;
            let mut ctx_cells = 0;
            let mut auto_x = None;
            for (index, (text, tone, bold)) in variant.iter().enumerate() {
                if index >= keep {
                    break;
                }
                x += 2;
                if x + visible_width(text) + 2 > right_x {
                    break;
                }
                if text.starts_with('▲') {
                    needs_x = Some(x);
                    needs_len = visible_width(text);
                } else if text.starts_with("auto") {
                    auto_x = Some(x);
                } else if text.starts_with("ctx") {
                    ctx_bar_x = Some(x + 4);
                    ctx_cells = 6;
                }
                segments.push(Segment {
                    x,
                    text: text.clone(),
                    tone: *tone,
                    bold: *bold,
                });
                x += visible_width(text);
            }
            let fits = segments
                .last()
                .is_none_or(|segment| segment.x + visible_width(&segment.text) < right_x);
            if !fits {
                continue;
            }
            return HeaderPlan {
                segments,
                right,
                right_x,
                marks: HeaderGeom {
                    glyph_x: Some(glyph_x),
                    glyph: if header.phase.active() {
                        '⣾'
                    } else if pending > 0 {
                        '▲'
                    } else {
                        '●'
                    },
                    phase_x: header.phase.active().then_some(busy_x),
                    needs_x,
                    needs_len,
                    ctx_bar_x,
                    ctx_cells,
                    auto_x,
                },
            };
        }
    }

    HeaderPlan {
        segments: vec![
            Segment {
                x: 1,
                text: head,
                tone: Tone::Bright,
                bold: true,
            },
            Segment {
                x: 20,
                text: sessions,
                tone: Tone::Violet,
                bold: false,
            },
        ],
        right,
        right_x,
        marks: HeaderGeom::default(),
    }
}

/// A section's visible slice.
struct Window {
    start: usize,
    shown: usize,
    before: usize,
    after: usize,
}

/// Pick the visible slice of `total` rows in `budget` rows, keeping a summary
/// row when rows are hidden (§2.1: `… N more`).
fn window(total: usize, budget: usize, selected: Option<usize>) -> Window {
    if total <= budget || budget == 0 {
        return Window {
            start: 0,
            shown: total.min(budget),
            before: 0,
            after: total.saturating_sub(budget),
        };
    }
    // One row is always the trailing summary.
    let mut capacity = budget.saturating_sub(1).max(1);
    let selected = selected.unwrap_or(0).min(total - 1);
    let mut start = 0usize;
    if selected >= capacity {
        // The selection is off the bottom: scroll to it, which costs a second
        // summary row for what moved above.
        capacity = capacity.saturating_sub(1).max(1);
        start = (selected + 1).saturating_sub(capacity);
    }
    start = start.min(total.saturating_sub(capacity));
    let shown = capacity.min(total - start);
    Window {
        start,
        shown,
        before: start,
        after: total - start - shown,
    }
}

/// Assign screen rows to one section's snapshot rows.
fn section_rows(
    top: u16,
    bottom: u16,
    total: usize,
    selected: Option<usize>,
) -> (Vec<RowSlot>, Vec<Marker>) {
    let budget = usize::from(bottom.saturating_sub(top));
    if budget == 0 || total == 0 {
        return (Vec::new(), Vec::new());
    }
    let window = window(total, budget, selected);
    let mut slots = Vec::new();
    let mut markers = Vec::new();
    let mut row = top;
    if window.before > 0 {
        markers.push(Marker {
            hidden: window.before,
            row,
        });
        row += 1;
    }
    for index in window.start..window.start + window.shown {
        if row >= bottom {
            break;
        }
        slots.push(RowSlot {
            index,
            row,
            dep_arrow_x: None,
        });
        row += 1;
    }
    if window.after > 0 && row < bottom {
        markers.push(Marker {
            hidden: window.after,
            row,
        });
    }
    (slots, markers)
}

/// The column where CHAT ends and SIDE begins.
///
/// At the 80-column floor the 55% share would leave SIDE too narrow for its
/// own rows, so the split reserves [`SIDE_MIN_WIDTH`] columns for SIDE and
/// gives the rest to CHAT.
fn split_x(width: u16) -> u16 {
    (width * CHAT_SHARE / 100).min(width.saturating_sub(SIDE_MIN_WIDTH))
}

/// Compute every visible row of the frame. Shared by [`draw`] and the motion
/// layer, so both agree on where each row sits.
pub(crate) fn layout(panel: &Panel, width: u16, height: u16) -> Layout {
    let too_small = width < MIN_WIDTH || height < MIN_HEIGHT;
    let input_row = height.saturating_sub(2);
    let hint_row = height.saturating_sub(1);
    let empty_chat = ChatGeom {
        x0: 0,
        y0: 0,
        x1: width.saturating_sub(1),
        y1: 0,
        rows: Vec::new(),
        start: 0,
        painted: 0,
        scrolled: 0,
        max_scroll: 0,
        hidden_above: 0,
        card_hidden: false,
        newest_message: None,
    };
    let empty_side = SideGeom {
        x0: 0,
        y0: 0,
        x1: width.saturating_sub(1),
        y1: 0,
        auto: SectionGeom::default(),
        agenda: SectionGeom::default(),
        sessions: SectionGeom::default(),
        watch: SectionGeom::default(),
        session_slots: Vec::new(),
        items: Vec::new(),
        undo_hint: false,
        watch_spark_x: None,
    };
    if too_small {
        return Layout {
            width,
            height,
            too_small,
            chat: empty_chat,
            side: empty_side,
            header: HeaderGeom::default(),
            input_row,
            hint_row,
        };
    }

    let body_top = 1;
    let body_bottom = height.saturating_sub(3);
    let split = split_x(width);
    let chat = chat_geometry(panel, 0, body_top, split.saturating_sub(1), body_bottom);
    let side = side_geometry(panel, split, body_top, width.saturating_sub(1), body_bottom);
    let header = header_plan(&panel.snapshot, width).marks;
    Layout {
        width,
        height,
        too_small,
        chat,
        side,
        header,
        input_row,
        hint_row,
    }
}

/// Every selectable SIDE row, in display order.
///
/// Derived from the geometry the section layout computes, so a key never moves
/// the selection onto a row that is not on screen or misses one that is.
pub fn side_items(panel: &Panel, width: u16, height: u16) -> Vec<SideItem> {
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        return Vec::new();
    }
    // The right column starts where CHAT ends; the row assignment only needs
    // the column bounds, so no chat rows are flattened here.
    let split = split_x(width);
    side_geometry(
        panel,
        split,
        1,
        width.saturating_sub(1),
        height.saturating_sub(3),
    )
    .items
}

/// Flatten the CHAT timeline into painted rows and pick the window (§2.2).
fn chat_geometry(panel: &Panel, x0: u16, y0: u16, x1: u16, y1: u16) -> ChatGeom {
    let text_width = x1.saturating_sub(x0 + CARD_TEXT_X);
    let message_width = x1.saturating_sub(x0 + MESSAGE_X);
    let mut rows: Vec<ChatRow> = Vec::new();
    // (card id, first painted row, one-past-last painted row)
    let mut cards: Vec<(String, usize, usize)> = Vec::new();
    // (timeline index, first painted row) of the newest message.
    let mut newest_message: Option<(usize, usize)> = None;

    for (item_index, item) in panel.snapshot.timeline.iter().enumerate() {
        match item {
            TimelineItem::Message { who, text, at } => {
                let tone = message_tone(text);
                let first = rows.len();
                // The arrival time is kept: a timeline with no times cannot be
                // read against a log, a screenshot or a colleague's report, and
                // only the approval cards used to carry one. The wrap width
                // leaves room for the `HH:MM` column at the pane's right edge.
                for (offset, line) in wrap(text, message_width.saturating_sub(AT_WIDTH + 1))
                    .into_iter()
                    .enumerate()
                {
                    rows.push(ChatRow {
                        who: (offset == 0).then_some(*who),
                        card: None,
                        card_row: 0,
                        item: item_index,
                        live: false,
                        selected: false,
                        tone,
                        text: line,
                        at: (offset == 0).then(|| at.clone()),
                    });
                }
                newest_message = Some((item_index, first));
            }
            TimelineItem::Card(card) => {
                let first = rows.len();
                let live = card.state.pending();
                let selected = live && panel.card_sel.as_deref() == Some(card.id.as_str());
                let mut push = |text: String, tone: Tone| {
                    rows.push(ChatRow {
                        who: None,
                        card: Some(card.id.clone()),
                        card_row: rows.len().saturating_sub(first).min(255) as u8,
                        item: item_index,
                        live,
                        selected,
                        tone,
                        text,
                        at: None,
                    });
                };
                let head_tone = if live { Tone::Warn } else { Tone::Dim };
                for line in wrap(&card.headline(), text_width) {
                    push(line, head_tone);
                }
                for line in wrap(&card.why, text_width) {
                    push(line, Tone::Dim);
                }
                let (verdict, tone) = if live {
                    (card.keys(), Tone::AccentBright)
                } else if card.state == CardState::Submitted {
                    // The person answered; the shell has not reported the verdict
                    // yet. Claiming `✓ 已批准` here would be a lie until the next
                    // snapshot, and printing the key list again would invite the
                    // second press the local adoption exists to refuse.
                    (format!("… {}", crate::text::card_submitted()), Tone::Dim)
                } else {
                    let approved = card.state == CardState::Approved;
                    let glyph = if approved { '✓' } else { '✗' };
                    (
                        format!("{glyph} {} · {}", card.state.verdict(card.kind), card.at),
                        if approved { Tone::Ok } else { Tone::Error },
                    )
                };
                for line in wrap(&verdict, text_width) {
                    push(line, tone);
                }
                if let Some(row) = rows.get_mut(first) {
                    row.who = Some(Who::Sup);
                }
                cards.push((card.id.clone(), first, rows.len()));
            }
        }
    }

    let view = usize::from(y1.saturating_sub(y0 + 1));
    let total = rows.len();
    let max_scroll = total.saturating_sub(view);
    // A pinned card is the one thing that may move a window the person did not
    // scroll: `[`/`]` and entering CHAT ask for the card, so it is brought into
    // view. A card merely arriving never sets the pin, and a hand scroll clears
    // it, so neither can move the rows someone is reading (§2.2).
    let pinned = panel.card_pin && !panel.free_scroll;
    let mut scroll = if panel.free_scroll {
        // The timeline is rebuilt wholesale every snapshot, so the scroll the
        // state holds is measured against a row list that may have grown at the
        // end or dropped from the front. Re-find the row that was at the top of
        // the painted window and hold it there; without this the line being read
        // slides up by one for every line that arrives.
        panel
            .chat_anchor
            .as_ref()
            .and_then(|anchor| {
                // The match nearest the old index wins, so two identical lines
                // cannot swap the window between frames.
                rows.iter()
                    .enumerate()
                    .filter(|(_, row)| row.text == anchor.text && row.card_row == anchor.card_row)
                    .min_by_key(|(index, _)| index.abs_diff(anchor.index))
                    .map(|(index, _)| index)
            })
            .map_or_else(
                || usize::from(panel.chat_scroll).min(max_scroll),
                |top| total.saturating_sub(top).saturating_sub(view),
            )
    } else if pinned {
        // Following the end, but the selected card must be readable: a card
        // whose third row (`y 批准 n 拒绝`) is off screen cannot be answered.
        // Scroll the smallest amount that brings the whole card into view; a
        // card taller than the window keeps its head at the top.
        panel
            .card_sel
            .as_ref()
            .and_then(|id| cards.iter().find(|(card, _, _)| card == id))
            .map_or(0, |(_, first, last)| {
                let top = total.saturating_sub(view);
                let card_height = last.saturating_sub(*first);
                if card_height >= view || *first < top {
                    // Taller than the window, or its head above the fold: line
                    // the head up with the top of the window.
                    top.saturating_sub(*first)
                } else {
                    // Otherwise it ends above the fold and is already visible.
                    0
                }
            })
    } else {
        0
    };
    scroll = scroll.min(max_scroll);
    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(view);

    // `y`/`n` answer only what the person can see: if the card's own head is
    // outside the window, approving it would act on rows that are not there.
    // A card that is merely taller than the window still shows its head, so it
    // stays answerable — refusing forever would be worse than a short scroll.
    let card_hidden = panel
        .card_sel
        .as_ref()
        .and_then(|id| cards.iter().find(|(card, _, _)| card == id))
        .is_some_and(|(_, first, _)| *first < start || *first >= end);

    ChatGeom {
        x0,
        y0,
        x1,
        y1,
        rows,
        start,
        painted: end.saturating_sub(start),
        scrolled: u16::try_from(scroll).unwrap_or(u16::MAX),
        max_scroll: u16::try_from(max_scroll).unwrap_or(u16::MAX),
        hidden_above: start,
        card_hidden,
        newest_message: newest_message
            .filter(|(_, first)| *first >= start && *first < end)
            .map(|(item, first)| (item, first, message_width)),
    }
}

/// The three right-hand blocks and the watch block, in rows.
///
/// WATCH is fixed at its item count plus the rule; an empty list still keeps
/// one content row for its hint, because a rule on the bottom border has no
/// row to draw into. The rest splits 3:4:4 for AUTO / AGENDA / SESSIONS. Every
/// block keeps [`MIN_SECTION`] rows, and if the pane is too short for all four
/// minimums the surplus comes out of the fixed WATCH block — never out of a
/// section, because a section with no row cannot be read at all.
fn side_blocks(inner: u16, watch_len: usize) -> (u16, u16, u16, u16) {
    if inner == 0 {
        return (0, 0, 0, 0);
    }
    // AGENDA and SESSIONS each own a rule row on top of their minimum.
    let floor = MIN_SECTION * 3 + 2;
    let watch = (watch_len.max(1) as u16)
        .saturating_add(1)
        .min(inner.saturating_sub(floor))
        .max(1);
    let rest = inner.saturating_sub(watch);
    if rest < MIN_SECTION * 3 {
        // Too short for three readable sections: split what is there evenly so
        // no section is zero rows, and let each draw its `… N more` marker.
        let auto = rest / 3;
        let agenda = rest / 3;
        return (auto, agenda, rest - auto - agenda, watch);
    }
    let mut auto = (rest * 3 / 11).max(MIN_SECTION);
    let mut agenda = (rest * 4 / 11).max(MIN_SECTION);
    let mut sessions = rest.saturating_sub(auto + agenda).max(MIN_SECTION);
    // The `max` floors can overshoot: take the surplus back from the largest
    // block so the three always sum to exactly `rest`.
    while auto + agenda + sessions > rest {
        if sessions >= auto && sessions >= agenda && sessions > 1 {
            sessions -= 1;
        } else if agenda >= auto && agenda > 1 {
            agenda -= 1;
        } else if auto > 1 {
            auto -= 1;
        } else {
            break;
        }
    }
    sessions += rest.saturating_sub(auto + agenda + sessions);
    (auto, agenda, sessions, watch)
}

/// A window over the session rows, honouring their variable heights.
///
/// Same contract as [`window`], but a session may own one row or two, so the
/// visible slice is chosen by accumulated height instead of by count. The
/// selection is always inside the slice when it fits, which is what keeps
/// `↓` from walking the cursor off the bottom of the pane.
struct SessionPick {
    start: usize,
    shown: usize,
    before: usize,
    after: usize,
}

fn session_window(needs: &[u16], budget: usize, selected: Option<usize>) -> SessionPick {
    let total = needs.len();
    let height = |range: std::ops::Range<usize>| -> usize {
        range
            .filter_map(|index| needs.get(index))
            .map(|n| usize::from(*n))
            .sum()
    };
    if total == 0 || budget == 0 {
        return SessionPick {
            start: 0,
            shown: 0,
            before: 0,
            after: total,
        };
    }
    let selected = selected.unwrap_or(0).min(total - 1);
    // Grow the window around the selection: first down, then up, so the cursor
    // stays visible and the pane fills from the top when the selection is near
    // it.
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
    // A `… N more` marker costs one row whenever rows are hidden, so shrink
    // the slice (never past the selection) until slice + markers fit.
    loop {
        let before = start;
        let after = total - end;
        let used = height(start..end);
        let markers = usize::from(before > 0) + usize::from(after > 0);
        if used + markers <= budget {
            break;
        }
        // Prefer dropping the far end so the cursor does not jump.
        if end > selected + 1 {
            end -= 1;
        } else if start < selected {
            start += 1;
        } else {
            break;
        }
    }
    SessionPick {
        start,
        shown: end - start,
        before: start,
        after: total - end,
    }
}

/// Snapshot index of the selected row in one section, in display order.
fn selected_in(snapshot: &Snapshot, section: Section, selected_id: Option<&str>) -> Option<usize> {
    let id = selected_id?;
    let index = match section {
        // Headings are not selectable, so they never match an id.
        Section::Auto => snapshot.auto.iter().position(|row| row.id() == Some(id))?,
        Section::Agenda => snapshot.agenda.iter().position(|item| item.id == id)?,
        Section::Sessions => snapshot.sessions.iter().position(|row| row.id == id)?,
        Section::Watch => snapshot.watch.iter().position(|item| item.id == id)?,
    };
    Some(index)
}

/// Task column width for a SIDE pane of the given rectangle.
///
/// An 80-column terminal leaves the right column narrow enough that the full
/// task column would squeeze the session state and meter off the row, so the
/// task column shrinks to keep the state readable.
fn side_task_width(x0: u16, x1: u16) -> u16 {
    let pane = x1.saturating_sub(x0).saturating_add(1);
    if pane < COMPACT_SIDE_MAX_WIDTH {
        COMPACT_TASK_WIDTH
    } else {
        TASK_WIDTH
    }
}

/// Width available to a session's backend name.
fn side_backend_width(x0: u16, x1: u16, backend: &str) -> u16 {
    let pane = x1.saturating_sub(x0).saturating_add(1);
    let width = visible_width(backend);
    if pane < COMPACT_SIDE_MAX_WIDTH {
        width.min(COMPACT_BACKEND_WIDTH)
    } else {
        width
    }
}

/// Right-edge reserve for the SESSIONS context meter.
fn side_meter_width(x0: u16, x1: u16) -> u16 {
    let pane = x1.saturating_sub(x0).saturating_add(1);
    if pane < COMPACT_SIDE_MAX_WIDTH {
        COMPACT_METER_WIDTH
    } else {
        METER_WIDTH
    }
}

/// Flatten the right-hand stack into rows (§2.1).
fn side_geometry(panel: &Panel, x0: u16, y0: u16, x1: u16, y1: u16) -> SideGeom {
    let snapshot = &panel.snapshot;
    let inner_top = y0 + 1;
    // `y1` is the bottom border, so content stops one row before it; the
    // section helpers take an exclusive bottom, which is `y1` itself.
    let inner_bottom = y1;
    let inner = inner_bottom.saturating_sub(inner_top);
    let (auto_h, agenda_h, _, watch_h) = side_blocks(inner, snapshot.watch.len());

    let auto_top = inner_top;
    let auto_end = auto_top + auto_h;
    let agenda_rule = auto_end;
    let agenda_top = agenda_rule + 1;
    let agenda_end = agenda_top + agenda_h.saturating_sub(1);
    let sessions_rule = agenda_end;
    let sessions_top = sessions_rule + 1;
    let watch_rule = y1.saturating_sub(watch_h).max(sessions_top);
    let sessions_end = watch_rule;
    let watch_top = watch_rule + 1;

    let selected_id = panel.side_sel.as_deref();
    let auto_sel = selected_in(snapshot, Section::Auto, selected_id);
    // AUTO is already in display order (future work first, newest verdict
    // first within its half), so it is not reversed here: reversing would put
    // the verdicts heading above the schedule heading.
    let (auto_slots, auto_markers) =
        section_rows(auto_top, auto_end, snapshot.auto.len(), auto_sel);

    let (agenda_slots, agenda_markers) = section_rows(
        agenda_top,
        agenda_end,
        snapshot.agenda.len(),
        selected_in(snapshot, Section::Agenda, selected_id),
    );
    // Record where each row's dependency arrow lands, so the motion layer
    // animates the arrow instead of recomputing a column that is wrong by the
    // whole width of the title.
    let agenda_slots: Vec<RowSlot> = agenda_slots
        .into_iter()
        .map(|slot| RowSlot {
            dep_arrow_x: snapshot
                .agenda
                .get(slot.index)
                .and_then(|item| dep_arrow_column(x0, x1, item)),
            ..slot
        })
        .collect();

    // Sessions take one or two rows each, so they get their own pass: a plain
    // `section_rows` window would assume a fixed row height. The selection must
    // stay reachable — a session the keyboard can select but the pane never
    // draws is a dead end (§3).
    let needs: Vec<u16> = snapshot
        .sessions
        .iter()
        .map(|session| {
            // An idle session, or one with no calls to list, owns a single row.
            if !session.state.active() || session.tools.is_empty() {
                1
            } else {
                2
            }
        })
        .collect();
    let budget = usize::from(sessions_end.saturating_sub(sessions_top));
    let pick = session_window(
        &needs,
        budget,
        selected_in(snapshot, Section::Sessions, selected_id),
    );
    let mut session_slots: Vec<SessionSlot> = Vec::new();
    let mut session_markers: Vec<Marker> = Vec::new();
    let mut row = sessions_top;
    if pick.before > 0 {
        session_markers.push(Marker {
            hidden: pick.before,
            row,
        });
        row += 1;
    }
    for (index, (session, need)) in snapshot
        .sessions
        .iter()
        .zip(&needs)
        .enumerate()
        .skip(pick.start)
        .take(pick.shown)
    {
        let single = *need == 1;
        let task_width = side_task_width(x0, x1);
        let state_x = x0
            + 2
            + visible_width(&session.id)
            + 1
            + side_backend_width(x0, x1, &session.backend)
            + 2
            + task_width
            + 1;
        session_slots.push(SessionSlot {
            index,
            row,
            calls_row: row + u16::from(!single),
            single,
            state_x,
            meter_x: x1.saturating_sub(side_meter_width(x0, x1)),
            calls_x: x0 + 4,
            calls_end: x1.saturating_sub(1),
            tool_glyph_x: tool_glyph_columns(x0 + 4, &session.tools),
        });
        row += *need;
    }
    if pick.after > 0 && row < sessions_end {
        session_markers.push(Marker {
            hidden: pick.after,
            row,
        });
    }
    let sessions_slots: Vec<RowSlot> = session_slots
        .iter()
        .map(|slot| RowSlot {
            index: slot.index,
            row: slot.row,
            dep_arrow_x: None,
        })
        .collect();

    let (watch_slots, watch_markers) = section_rows(
        watch_top,
        inner_bottom,
        snapshot.watch.len(),
        selected_in(snapshot, Section::Watch, selected_id),
    );

    // Every selectable row, in the order the sections are stacked.
    //
    // Drawn from the snapshot, not from the visible slots: a row that does not
    // fit yet must still be reachable, or `↓` could never scroll it into view
    // and a long AUTO list would hide its newest verdicts for good.
    let mut items: Vec<SideItem> = Vec::new();
    for row in &snapshot.auto {
        // A heading is a rule, not a row: it has no id, so the keyboard
        // cannot land on it.
        if let Some(id) = row.id() {
            items.push(SideItem {
                section: Section::Auto,
                id: id.to_string(),
            });
        }
    }
    for item in &snapshot.agenda {
        items.push(SideItem {
            section: Section::Agenda,
            id: item.id.clone(),
        });
    }
    for session in &snapshot.sessions {
        items.push(SideItem {
            section: Section::Sessions,
            id: session.id.clone(),
        });
    }
    for item in &snapshot.watch {
        items.push(SideItem {
            section: Section::Watch,
            id: item.id.clone(),
        });
    }

    SideGeom {
        x0,
        y0,
        x1,
        y1,
        auto: SectionGeom {
            rule: None,
            slots: auto_slots,
            markers: auto_markers,
        },
        agenda: SectionGeom {
            rule: Some(agenda_rule),
            slots: agenda_slots,
            markers: agenda_markers,
        },
        sessions: SectionGeom {
            rule: Some(sessions_rule),
            slots: sessions_slots,
            markers: session_markers,
        },
        watch: SectionGeom {
            rule: Some(watch_rule),
            slots: watch_slots,
            markers: watch_markers,
        },
        session_slots,
        items,
        undo_hint: false,
        // WATCH rows lay the trend line out at a fixed offset from the pane's
        // left border: glyph at `x0 + 2`, then a gap, the name in 13 columns,
        // the value in 6, and a gap before the trend line. The previous
        // `x0 + 2 + 1 + 13 + 6 + 2` omitted the gap before the name, so the
        // anchor named the column one left of the real trend line.
        watch_spark_x: Some(watch_spark_column(x0)),
    }
}

/// Column the WATCH trend line starts at, for a pane whose left border is `x0`.
///
/// One source for the painter and the motion layer: `watch_row` draws the glyph
/// at `x0 + 2`, then `fit(name, 13)` at `x + 1`, then `fit_right(value, 6)`,
/// then the sparkline at `x + 2`.
pub(crate) fn watch_spark_column(x0: u16) -> u16 {
    x0 + 2 + 1 + 1 + 13 + 6 + 2
}

/// `text` with its first `columns` display columns dropped.
///
/// Used by the input row's horizontal scroll. A wide glyph is dropped whole
/// rather than split, because half a glyph would shift everything after it.
fn skip_columns(text: &str, columns: u16) -> String {
    if columns == 0 {
        return text.to_string();
    }
    let mut skipped = 0u16;
    let mut out = String::new();
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if skipped < columns {
            skipped += width;
            continue;
        }
        out.push(ch);
    }
    out
}

/// `text` clipped to `columns` display columns, never splitting a wide glyph.
fn take_columns(text: &str, columns: u16) -> String {
    let mut used = 0u16;
    let mut out = String::new();
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if used + width > columns {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

/// Column an AGENDA row's dependency arrow starts at, when it draws one.
///
/// One source for the painter and the motion layer. The arrow sits two columns
/// past the end of the clipped title, and the title starts after the state
/// glyph, the ordinal and an optional `[priority]` tag. The motion layer used
/// to recompute this as `x0 + 2 + 1 + width(n) + 1`, which names the columns
/// just after the ordinal — so the handoff scan recoloured the title's first
/// glyphs instead of the arrow.
pub(crate) fn dep_arrow_column(x0: u16, x1: u16, item: &AgendaItem) -> Option<u16> {
    if item.dep.is_empty() || item.state == AgendaState::Done {
        return None;
    }
    let session_width = if item.session.is_empty() { 0 } else { 5 };
    let tail_width = match item.state {
        AgendaState::Run => 10,
        AgendaState::Done => 4,
        _ => 0,
    };
    // Glyph at `x0 + 2`, then the ordinal at `x + 1`, then `[p]` at `x + 1`.
    let mut x = x0 + 2 + 1 + visible_width(&item.n) + 1;
    if item.priority > 0 {
        x += 1 + visible_width(&format!("[{}]", item.priority));
    }
    let title_limit = x1.saturating_sub(tail_width + session_width + 3);
    let start = x + 1;
    let title = if title_limit <= start {
        String::new()
    } else {
        truncate(&item.title, title_limit - start)
    };
    Some(start + visible_width(&title) + 2)
}

/// The column each drawn tool call's verdict glyph sits at, oldest first.
///
/// One source for the painter and the motion layer. `session_row` walks the row
/// as `╰ ` at `calls_x`, then per call a ` · ` separator (from the second call
/// on), the name plus one trailing space, and the glyph — so each call advances
/// by `width(name) + 2`. The motion layer used to advance by `width(name) + 1`
/// and so landed one column left per extra call.
pub(crate) fn tool_glyph_columns(calls_x: u16, tools: &[ToolCallRow]) -> Vec<u16> {
    let recent: Vec<&ToolCallRow> = tools.iter().rev().take(3).rev().collect();
    let mut x = calls_x + 2;
    let mut out = Vec::with_capacity(recent.len());
    for (index, call) in recent.iter().enumerate() {
        if index > 0 {
            x += 3;
        }
        x += visible_width(&call.name) + 1;
        out.push(x);
        x += 1;
    }
    out
}
// ───────────────────────────────────────────────────────────────────────────
// Painting
// ───────────────────────────────────────────────────────────────────────────

/// One span's cell style: the row's tone as the floor, its own markdown
/// emphasis on top.
///
/// The row tone comes from [`crate::hub::RowKind`] — a tool result is green or
/// red whatever its text says. The span style then adds only what it must:
/// bold, italic, and a colour where the markdown itself named one (inline code
/// and quotes). With colour off, a span still bolds so the markdown stays
/// legible on a monochrome terminal.
fn span_style(
    base: &CellStyle,
    style: aish_md_render::MdStyle,
    _row_bold: bool,
    _mono: bool,
    dim: Option<(u8, u8, u8)>,
) -> CellStyle {
    use aish_md_render::MdStyle;
    let mut out = base.clone();
    match style {
        MdStyle::Plain => {}
        MdStyle::Bold => out.bold = true,
        MdStyle::Italic => out.italic = true,
        MdStyle::Code => out.bold = true,
        MdStyle::CodeBlock => {}
        MdStyle::Heading(_) => {
            out.bold = true;
        }
        MdStyle::Quote => {
            out.italic = true;
        }
        MdStyle::Link(_) => {}
        // De-emphasised within its row: a link's destination, and the clock in
        // a tool card's gutter. `aish-shell` has always honoured this; here it
        // fell through, so a dim span painted in the row's own tone. With no
        // palette (`mono`) there is no dimmer colour to move to and the row
        // tone stands.
        MdStyle::Dim => {
            if let Some(rgb) = dim {
                out.fg = Some(rgb);
                out.bold = false;
            }
        }
    }
    out
}

/// The painters' shared context: the grid, the palette and whether colour is
/// on.
///
/// Bundled rather than passed as three arguments to every row painter: the
/// signature of a painter then names only the rows it draws, which is what a
/// reader needs.
struct Paint<'a> {
    screen: &'a mut Screen,
    palette: Palette,
    mono: bool,
}

/// One pane's rectangle, inclusive of its border cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl Rect {
    /// The pane this rectangle's borders enclose.
    fn new(x0: u16, y0: u16, x1: u16, y1: u16) -> Self {
        Self { x0, y0, x1, y1 }
    }

    fn width(&self) -> u16 {
        self.x1.saturating_sub(self.x0)
    }
}

impl Paint<'_> {
    /// A style of one tone.
    fn style(&self, tone: Tone) -> CellStyle {
        if self.mono {
            CellStyle::default()
        } else {
            tone.style(&self.palette)
        }
    }

    /// A style of one tone on a row background. Without colour a selection is
    /// bold instead, and the row keeps its glyph (`▌`, `◆`, `▲`) to say so.
    fn on(&self, tone: Tone, bg: Option<(u8, u8, u8)>) -> CellStyle {
        if self.mono {
            let mut style = CellStyle::default();
            if bg.is_some() {
                style = style.bolded();
            }
            style
        } else {
            let mut style = tone.style(&self.palette);
            style.bg = bg;
            style
        }
    }

    fn text(&mut self, x: u16, y: u16, text: &str, style: CellStyle) {
        self.screen.put(x, y, text, &style);
    }

    /// Text in one tone; returns the column just past it.
    fn tone_at(&mut self, x: u16, y: u16, text: &str, style: CellStyle) -> u16 {
        self.screen.put(x, y, text, &style);
        x.saturating_add(visible_width(text))
    }

    /// Text clipped at `limit`; returns the column just past it.
    fn clipped(&mut self, x: u16, y: u16, text: &str, style: CellStyle, limit: u16) -> u16 {
        if limit <= x {
            return x;
        }
        let clipped = truncate(text, limit - x);
        self.screen.put(x, y, &clipped, &style);
        x.saturating_add(visible_width(&clipped))
    }

    /// Whether the WATCH rows draw their eight-cell trend line.
    fn wants_trend(&self) -> bool {
        self.screen.width() >= TREND_MIN_WIDTH
    }

    /// Fill a row's background.
    fn fill(&mut self, x0: u16, x1: u16, y: u16, bg: Option<(u8, u8, u8)>) {
        let Some(bg) = bg else { return };
        let style = if self.mono {
            CellStyle::default().bolded()
        } else {
            CellStyle {
                bg: Some(bg),
                ..CellStyle::default()
            }
        };
        self.screen
            .fill_row(x0, y, x1.saturating_sub(x0), ' ', &style);
    }

    /// A pane frame: `┌ label ─── tail ┐`.
    fn frame(&mut self, rect: Rect, title: &str, focused: bool, tail: &str) {
        if rect.x1 <= rect.x0 || rect.y1 <= rect.y0 {
            return;
        }
        let border = self.style(if focused { Tone::Accent } else { Tone::Chrome });
        let fill = "─".repeat(usize::from(rect.width().saturating_sub(1)));
        self.text(rect.x0, rect.y0, &format!("┌{fill}┐"), border.clone());
        self.text(rect.x0, rect.y1, &format!("└{fill}┘"), border.clone());
        for row in (rect.y0 + 1)..rect.y1 {
            self.text(rect.x0, row, "│", border.clone());
            self.text(rect.x1, row, "│", border.clone());
        }
        let label = format!(" {title} ");
        let label_style = if focused || self.mono {
            self.style(Tone::Bright).bolded()
        } else {
            self.style(Tone::Dim).bolded()
        };
        self.clipped(rect.x0 + 1, rect.y0, &label, label_style, rect.x1);
        self.tail_text(rect, rect.y0, tail);
    }

    /// A section rule inside a pane: `├─ LABEL ─── tail ┤`.
    fn rule(&mut self, rect: Rect, y: u16, title: &str, focused: bool, tail: &str) {
        if rect.x1 <= rect.x0 {
            return;
        }
        let border = self.style(if focused { Tone::Accent } else { Tone::Chrome });
        let fill = "─".repeat(usize::from(rect.x1 - rect.x0 - 1));
        self.text(rect.x0, y, &format!("├{fill}┤"), border);
        let label = format!(" {title} ");
        let label_style = if focused || self.mono {
            self.style(Tone::Bright).bolded()
        } else {
            self.style(Tone::Dim)
        };
        self.clipped(rect.x0 + 1, y, &label, label_style, rect.x1);
        self.tail_text(rect, y, tail);
    }

    /// A right-aligned tail string on a frame or rule row, when it fits.
    fn tail_text(&mut self, rect: Rect, y: u16, tail: &str) {
        if tail.is_empty() {
            return;
        }
        let width = visible_width(tail) + 1;
        if rect.x1 > rect.x0 + width + 2 {
            self.text(rect.x1 - width, y, tail, self.style(Tone::Dim));
        }
    }
}

/// Paint the whole console into `screen` (§2).
///
/// The two footer rows are never compressed: a clipped footer hides the key
/// that gets the user out.
pub fn draw(panel: &Panel, palette: &Palette, screen: &mut Screen) {
    draw_with(panel, palette, screen, coloured());
}

/// Paint the console, with colour forced on or off.
///
/// `draw` decides this from the environment; tests pass it explicitly, because
/// a golden frame must not depend on the terminal the test runs in.
pub(crate) fn draw_with(panel: &Panel, palette: &Palette, screen: &mut Screen, colour: bool) {
    screen.clear();
    let width = screen.width();
    let height = screen.height();
    let mut paint = Paint {
        screen,
        palette: *palette,
        mono: !colour,
    };

    // The hub is a screen, not an overlay on the console: painting the console
    // first would show its frames through the hub's blank rows, and a person
    // reading the roster would be reading two layouts at once. It also has its
    // own minimum size, so it must be dispatched before the console's.
    if let Some(hub) = &panel.hub {
        // The dialog composer lives on the hub's own screen, so the panel has
        // to reach it here: `draw_with` returns after this and the console's
        // input row never runs.
        paint.hub_with_composer(hub, &panel.snapshot, panel.hint.as_deref(), Some(panel));
        return;
    }

    if width < MIN_WIDTH || height < MIN_HEIGHT {
        paint.text(0, 0, TOO_SMALL, paint.style(Tone::Error));
        return;
    }

    let geom = layout(panel, width, height);
    paint.title_bar(panel, &geom);
    paint.chat(panel, &geom);
    paint.side(panel, &geom);
    paint.input_row(panel);
    paint.hints(panel);

    if panel.proactive_panel.is_some() {
        paint.proactive(panel);
    } else if let Some(detail) = &panel.detail {
        paint.detail(detail, panel.detail_scroll);
    } else if panel.help {
        paint.help();
    }
}

/// The AGENDA progress bar: a real fill when the shell knows one, an idle
/// cursor otherwise (§5: the cursor is what moves while progress is unknown).
pub(crate) fn progress_bar(progress: Option<f32>, cells: u16) -> String {
    match progress {
        Some(frac) => {
            let filled = ((frac.clamp(0.0, 1.0) * f32::from(cells)).round() as u16).min(cells);
            let mut out = "━".repeat(usize::from(filled));
            out.push_str(&"╌".repeat(usize::from(cells - filled)));
            out
        }
        None => {
            let mut out = "━".repeat(3);
            out.push_str(&"╌".repeat(usize::from(cells.saturating_sub(3))));
            out
        }
    }
}

/// The keys, as the `?` overlay shows them.
///
/// One row per pane, in the order the panes take focus. Read from the locale on
/// every frame rather than frozen at startup: `set_locale` can change while the
/// panel is open, and a help table that kept the previous language would be the
/// one place a person looks to learn the keys.
fn help_rows() -> Vec<(String, String)> {
    [
        ("shell.board.help_key_tab", "shell.board.help_tab"),
        // Global chords lead the table: at 80x24 the lower rows scroll, and a
        // person looking for the proactive panel must not have to find it by
        // scrolling past three pane descriptions first.
        (
            "shell.board.proactive_help_key",
            "shell.board.proactive_help",
        ),
        ("shell.board.help_key_hub", "shell.board.help_hub"),
        ("shell.board.help_key_input", "shell.board.help_input"),
        ("shell.board.help_key_chat", "shell.board.help_chat"),
        ("shell.board.help_key_side", "shell.board.help_side"),
        // `a` answers a `◆ 等回答` row or accepts a `◆ 待验收` one.
        ("shell.board.help_key_answer", "shell.board.help_answer"),
        ("shell.board.help_key_overlay", "shell.board.help_overlay"),
        ("shell.board.help_key_any", "shell.board.help_any"),
    ]
    .into_iter()
    .map(|(key, value)| (aish_i18n::t(key), aish_i18n::t(value)))
    .collect()
}

/// Whether colour is on: `NO_COLOR` (§4) drops every colour and lets the
/// glyphs carry the meaning instead.
pub(crate) fn coloured() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

impl Paint<'_> {
    /// The title bar (§2.1): supervisor state, session count, needs-you, the
    /// automatic count, the supervisor's own context meter, the backend ladder
    /// and the clock.
    fn title_bar(&mut self, panel: &Panel, geom: &Layout) {
        let plan = header_plan(&panel.snapshot, geom.width);
        for segment in &plan.segments {
            let mut style = self.style(segment.tone);
            if segment.bold {
                style = style.bolded();
            }
            self.text(segment.x, 0, &segment.text, style);
        }
        // The state glyph sits between the name and the status text; the
        // motion layer repaints it every frame.
        if let Some(x) = plan.marks.glyph_x {
            let style = if panel.snapshot.header.phase.active() {
                self.style(Tone::Cyan)
            } else if panel.snapshot.pending_count() > 0 {
                self.style(Tone::Warn).bolded()
            } else {
                self.style(Tone::Dim)
            };
            self.text(x, 0, &plan.marks.glyph.to_string(), style);
        }
        if !plan.right.is_empty() {
            self.text(plan.right_x, 0, &plan.right, self.style(Tone::Chrome));
        }
    }

    /// CHAT: the timeline and its cards (§2.2).
    fn chat(&mut self, panel: &Panel, geom: &Layout) {
        let chat = &geom.chat;
        let pending = panel.snapshot.pending_count();
        let title = if pending > 0 {
            format!("CHAT {pending}")
        } else {
            "CHAT".to_string()
        };
        let rect = Rect::new(chat.x0, chat.y0, chat.x1, chat.y1);
        self.frame(rect, &title, panel.focus == Focus::Chat, "");
        // One tail, composed by `chat_tail`: a standing notice (hint, pending,
        // phase) plus the exact off-bottom navigation signal. The signal is
        // added last and sits at the right edge, so a phase sentence or a
        // transient hint can never swallow the way back to the newest row. It
        // is painted in Accent — the same tone as the focus border — so it
        // reads as an action rather than as more status text.
        let tail = chat_tail(panel, chat);
        let last = tail.segments.len().saturating_sub(1);
        for (index, segment) in tail.segments.iter().enumerate() {
            let tone = match segment.kind {
                TailKind::Newer => Tone::Accent,
                _ => Tone::Dim,
            };
            // The last segment keeps one blank column before the border, the
            // same gap `tail_text` leaves: without it the final glyph would
            // overwrite the frame's corner.
            let text = if index == last {
                format!("{} ", segment.text)
            } else {
                segment.text.clone()
            };
            self.text(segment.x, chat.y0, &text, self.style(tone));
        }

        let bar_x = chat.x0 + CARD_BAR_X;
        let text_x = chat.x0 + CARD_TEXT_X;
        let message_x = chat.x0 + MESSAGE_X;
        let speaker_x = chat.x0 + SPEAKER_X;

        // An empty board says so with a short start guide: a blank pane reads
        // as "still loading" and hides the keys that make the board useful.
        if panel.snapshot.timeline.is_empty() {
            let x = chat.x0 + 3;
            let width = chat.x1.saturating_sub(x + 1).max(4);
            let bottom = chat.y1.saturating_sub(1);
            let mut y = chat.y0 + 2;
            if y < bottom {
                self.clipped(
                    x,
                    y,
                    &crate::text::empty_chat_title(),
                    self.style(Tone::Bright).bolded(),
                    chat.x1.saturating_sub(1),
                );
                y = y.saturating_add(2);
            }
            for line in [
                crate::text::empty_chat_hint(),
                crate::text::empty_chat_proactive(),
                crate::text::empty_chat_keys(),
            ] {
                for part in wrap(&line, width) {
                    if y >= bottom {
                        break;
                    }
                    self.clipped(
                        x,
                        y,
                        &part,
                        self.style(Tone::Chrome),
                        chat.x1.saturating_sub(1),
                    );
                    y = y.saturating_add(1);
                }
                y = y.saturating_add(1);
            }
        }

        for (y, row) in chat.visible() {
            let bg = match (&row.card, row.live) {
                (Some(_), true) => Some(if row.selected { SURFACE_WARN } else { SURFACE }),
                _ => None,
            };
            self.fill(chat.x0 + 1, chat.x1, y, bg);
            // The selected card's caret, on its first row only. The selection
            // used to be `SURFACE_WARN` against `SURFACE` — two backgrounds
            // `NO_COLOR` cannot show, and `on()` bolds both, so the selected
            // card was indistinguishable from the other pending ones on a
            // monochrome terminal.
            //
            // It sits in the gap between the speaker label and the `▌` bar
            // (`SPEAKER_X + 3` .. `CARD_BAR_X`), which is blank on every card
            // row: a caret at the pane's left edge would overwrite `sup`.
            if row.selected && row.card_row == 0 {
                self.text(
                    bar_x.saturating_sub(2),
                    y,
                    "❯",
                    self.on(Tone::Warn, bg).bolded(),
                );
            }
            if let Some(who) = row.who {
                let tone = match who {
                    Who::You => Tone::Bright,
                    Who::Sup => Tone::Cyan,
                };
                let mut style = self.on(tone, bg);
                if who == Who::You {
                    style = style.bolded();
                }
                self.text(speaker_x, y, who.label(), style);
            }
            if row.card.is_some() {
                let bar_tone = if row.live { Tone::Warn } else { Tone::Chrome };
                self.text(bar_x, y, "▌", self.on(bar_tone, bg));
                self.clipped(text_x, y, &row.text, self.on(row.tone, bg), chat.x1);
            } else {
                // The wrap already left the `HH:MM` column free, so the time
                // cannot collide with the words it sits beside.
                let limit = row
                    .at
                    .as_ref()
                    .map_or(chat.x1, |_| chat.x1.saturating_sub(AT_WIDTH + 1));
                self.clipped(message_x, y, &row.text, self.on(row.tone, bg), limit);
                if let Some(at) = &row.at {
                    self.text(
                        chat.x1.saturating_sub(AT_WIDTH),
                        y,
                        at,
                        self.style(Tone::Chrome),
                    );
                }
            }
        }
    }

    /// SIDE: AUTO, AGENDA, SESSIONS and WATCH stacked (§2.1).
    fn side(&mut self, panel: &Panel, geom: &Layout) {
        let side = &geom.side;
        let snapshot = &panel.snapshot;
        let focused = panel.focus == Focus::Side;
        let rect = Rect::new(side.x0, side.y0, side.x1, side.y1);
        // `AUTO 12` used to be `auto_total.max(auto.len())`: `auto_total` is the
        // number of approvals the supervisor granted on its own, while the column
        // lists scheduled work. With no timers registered the pane read
        // `AUTO 12` above the text "还没有定时任务。", which contradicts itself.
        // The title now names both numbers.
        let scheduled = snapshot
            .auto
            .iter()
            .filter(|row| matches!(row, AutoRow::Schedule(_)))
            .count();
        let title = format!(
            "AUTO · {} 定时 · {} 已自动批准",
            scheduled, snapshot.header.auto_total
        );
        self.frame(rect, &title, focused, "");
        // An empty column says what would fill it: a blank pane reads as "still
        // loading", and the one thing that goes here is something a person has
        // to ask for — a schedule.
        if snapshot.auto.is_empty() {
            self.clipped(
                side.x0 + 2,
                side.y0 + 1,
                &crate::text::empty_auto(),
                self.style(Tone::Dim),
                side.x1,
            );
        }

        self.markers(side, &side.auto.markers);
        for slot in &side.auto.slots {
            match snapshot.auto.get(slot.index) {
                Some(AutoRow::Heading(heading)) => {
                    self.auto_heading(rect, *heading, slot.row, focused);
                }
                Some(AutoRow::Schedule(row)) => {
                    self.schedule_row(panel, side, row, slot.row);
                }
                None => {}
            }
        }

        if let Some(rule) = side.agenda.rule {
            // A tail only when rows are actually hidden: an always-present `+0`
            // is noise, and the whole point is to explain a gap the person
            // otherwise reads as data loss.
            let hidden = if snapshot.agenda_hidden > 0 {
                format!("+{} 已完成 ", snapshot.agenda_hidden)
            } else {
                String::new()
            };
            self.rule(rect, rule, "AGENDA", focused, &hidden);
        }
        self.markers(side, &side.agenda.markers);
        for slot in &side.agenda.slots {
            if let Some(item) = snapshot.agenda.get(slot.index) {
                self.agenda_row(panel, side, item, slot.row);
            }
        }
        if snapshot.agenda.is_empty() {
            if let Some(rule) = side.agenda.rule {
                let bottom = side.sessions.rule.unwrap_or(side.y1);
                if rule.saturating_add(1) < bottom {
                    self.clipped(
                        side.x0 + 3,
                        rule + 1,
                        &crate::text::empty_agenda(),
                        self.style(Tone::Dim),
                        side.x1.saturating_sub(1),
                    );
                }
            }
        }

        // The title bar's `sessions N/M` and this rule counted different things:
        // the header uses `header.sessions_live` (the shell counts every session
        // that is not idle, `aish-shell/src/app.rs`), while this rule counted
        // `state.active()` on the spot. On the golden board that read
        // `sessions 3/4` on the top row and `SESSIONS 2/4` here. One source now,
        // with the pane's own breakdown in the tail so the difference between
        // "not idle" and "needs you" is visible instead of contradictory.
        let live = snapshot.header.sessions_live;
        let waiting = snapshot
            .sessions
            .iter()
            .filter(|row| row.state.needs_person())
            .count();
        if let Some(rule) = side.sessions.rule {
            self.rule(
                rect,
                rule,
                &format!("SESSIONS {live}/{}", snapshot.header.sessions_max),
                focused,
                &if waiting > 0 {
                    format!("{waiting} 待你处理 ")
                } else {
                    String::new()
                },
            );
        }
        self.markers(side, &side.sessions.markers);
        for slot in &side.session_slots {
            if let Some(session) = snapshot.sessions.get(slot.index) {
                self.session_row(panel, side, session, slot);
            }
        }
        if snapshot.sessions.is_empty() {
            if let Some(rule) = side.sessions.rule {
                let bottom = side.watch.rule.unwrap_or(side.y1);
                if rule.saturating_add(1) < bottom {
                    self.clipped(
                        side.x0 + 3,
                        rule + 1,
                        &crate::text::empty_sessions(),
                        self.style(Tone::Dim),
                        side.x1.saturating_sub(1),
                    );
                }
            }
        }

        if let Some(rule) = side.watch.rule {
            self.rule(
                rect,
                rule,
                &format!("WATCH {}", snapshot.watch.len()),
                focused,
                "",
            );
        }
        self.markers(side, &side.watch.markers);
        for slot in &side.watch.slots {
            if let Some(item) = snapshot.watch.get(slot.index) {
                self.watch_row(panel, side, item, slot.row);
            }
        }
        if snapshot.watch.is_empty() {
            if let Some(rule) = side.watch.rule {
                if rule.saturating_add(1) < side.y1 {
                    self.clipped(
                        side.x0 + 3,
                        rule + 1,
                        &crate::text::empty_watch(),
                        self.style(Tone::Dim),
                        side.x1.saturating_sub(1),
                    );
                }
            }
        }
    }

    /// The `… N more` markers of one section.
    fn markers(&mut self, side: &SideGeom, markers: &[Marker]) {
        for marker in markers {
            let text = format!("… {} more", marker.hidden);
            self.clipped(
                side.x0 + 2,
                marker.row,
                &text,
                self.style(Tone::Dim),
                side.x1,
            );
        }
    }

    /// The row background for a selectable SIDE row.
    fn row_bg(&self, panel: &Panel, id: &str) -> Option<(u8, u8, u8)> {
        let selected = panel.focus == Focus::Side && panel.side_sel.as_deref() == Some(id);
        selected.then_some(SURFACE)
    }

    /// The selection caret for a selectable SIDE row, in the column the row
    /// fill leaves blank.
    ///
    /// The selection used to be the background colour alone, which `NO_COLOR`
    /// throws away: [`Self::on`] bolds every row that carries a background, so
    /// under `NO_COLOR` a selected row and an unselected one were both bold and
    /// the selection vanished. The hub roster already marks its cursor with
    /// `❯ ` (`hub` paint, `if is_selected { "❯ " } else { "  " }`); this is the
    /// same convention, so a selection is legible with colour off and the two
    /// screens no longer disagree about how a cursor looks.
    fn row_mark(&mut self, panel: &Panel, id: &str, side: &SideGeom, y: u16) {
        if panel.focus == Focus::Side && panel.side_sel.as_deref() == Some(id) {
            let bg = self.row_bg(panel, id);
            self.text(side.x0 + 1, y, "❯", self.on(Tone::Accent, bg).bolded());
        }
    }

    /// The AUTO column's sub-heading: a rule with its label, not a row.
    ///
    /// A heading is what tells "what will run next" apart from "what the
    /// supervisor already decided" inside one column. It has no id, so it is
    /// never selectable and never claims a key.
    fn auto_heading(&mut self, rect: Rect, heading: AutoHeading, y: u16, focused: bool) {
        // The heading is a divider inside the pane, so it is drawn dimmer than
        // a section rule: the four outer sections are the frame's structure,
        // and this is a caption within one of them.
        let _ = focused;
        let border = self.style(Tone::Chrome);
        let fill = "─".repeat(usize::from(rect.x1.saturating_sub(rect.x0 + 1)));
        self.text(rect.x0 + 1, y, &fill, border);
        self.clipped(
            rect.x0 + 2,
            y,
            &format!(" {} ", heading.label()),
            self.style(Tone::Dim),
            rect.x1,
        );
    }

    /// AUTO, one scheduled task: `◷ goal  every 30m  check CI      in 12s  s2`.
    ///
    /// The countdown sits before the session so the two facts a person scans
    /// for — how soon, and where — are at the row's right edge, where the
    /// verdict rows also keep their clock.
    fn schedule_row(&mut self, panel: &Panel, side: &SideGeom, row: &ScheduleRow, y: u16) {
        let bg = self.row_bg(panel, &row.id);
        self.fill(side.x0 + 1, side.x1, y, bg);
        self.row_mark(panel, &row.id, side, y);
        // A timer is pending work, not a verdict: the glyph is the clock, and
        // it never borrows ✓/✗ — those mean "a decision was reached".
        let mut x = self.tone_at(side.x0 + 2, y, "◷", self.on(Tone::Cyan, bg));
        x = self.tone_at(x + 1, y, row.kind.label(), self.on(Tone::Accent, bg));
        // A one-shot names a clock, not a period: `at 17:00` and `every 30m`
        // are different promises, and a row that said `every 17:00` would
        // read as a timer that fires at five o'clock every hour.
        let cadence = if row.once {
            format!("at {}", row.period)
        } else {
            format!("every {}", row.period)
        };
        x = self.tone_at(x + 1, y, &cadence, self.on(Tone::Dim, bg));
        // `countdown()` already says `due` for a fire that is imminent, so the
        // prefix is only added when there is a countdown to prefix: "in due"
        // is not a sentence.
        let tail = match (row.due_in, row.session.is_empty()) {
            (0, true) => row.countdown(),
            (0, false) => format!("{}  {}", row.countdown(), row.session),
            (_, true) => format!("in {}", row.countdown()),
            (_, false) => format!("in {}  {}", row.countdown(), row.session),
        };
        let tail_x = side.x1.saturating_sub(visible_width(&tail) + 1);
        let task_limit = tail_x.saturating_sub(1);
        let task = truncate(&row.task, task_limit.saturating_sub(x + 1));
        self.clipped(x + 1, y, &task, self.on(Tone::Bright, bg), task_limit);
        self.clipped(tail_x, y, &tail, self.on(Tone::Dim, bg), side.x1);
    }

    /// AGENDA, one line: `▶ ② 轮换 staging token   s2  ━━━╌╌╌╌╌`.
    fn agenda_row(&mut self, panel: &Panel, side: &SideGeom, item: &AgendaItem, y: u16) {
        let bg = self.row_bg(panel, &item.id);
        self.fill(side.x0 + 1, side.x1, y, bg);
        self.row_mark(panel, &item.id, side, y);
        let tone = match item.state {
            AgendaState::Done => Tone::Ok,
            AgendaState::Run => Tone::Accent,
            AgendaState::Wait => Tone::Dim,
            AgendaState::Fail => Tone::Error,
        };
        let mut x = self.tone_at(
            side.x0 + 2,
            y,
            &item.state.glyph().to_string(),
            self.on(tone, bg),
        );
        x = self.tone_at(x + 1, y, &item.n, self.on(Tone::Bright, bg));
        // `[N]` before the title, only when somebody ranked the row: priority
        // zero is the default and drawing it would just repeat on every line.
        if item.priority > 0 {
            x = self.tone_at(
                x + 1,
                y,
                &format!("[{}]", item.priority),
                self.on(Tone::Warn, bg),
            );
        }
        // Right-hand columns: the session at `x1 - 15`, the state or the cursor
        // from `x1 - 10` (the prototype's geometry).
        let session_width = if item.session.is_empty() { 0 } else { 5 };
        let tail_width = match item.state {
            AgendaState::Run => 10,
            AgendaState::Done => 4,
            _ => 0,
        };
        let title_limit = side.x1.saturating_sub(tail_width + session_width + 3);
        let title_tone = if item.state == AgendaState::Done {
            Tone::Dim
        } else {
            Tone::Bright
        };
        x = self.clipped(x + 1, y, &item.title, self.on(title_tone, bg), title_limit);
        if let Some(arrow_x) = dep_arrow_column(side.x0, side.x1, item) {
            let arrow = if item.dep_met { "╰→ " } else { "← " };
            let tone = if item.dep_met { Tone::Ok } else { Tone::Chrome };
            self.clipped(
                arrow_x,
                y,
                &format!("{arrow}{}", item.dep),
                self.on(tone, bg),
                side.x1.saturating_sub(session_width + tail_width),
            );
        }
        let session_x = side.x1.saturating_sub(15);
        if !item.session.is_empty() && x < session_x {
            self.text(session_x, y, &item.session, self.on(Tone::Violet, bg));
        }
        match item.state {
            AgendaState::Run => {
                let progress = progress_bar(item.progress, 8);
                self.text(side.x1 - 10, y, &progress, self.on(Tone::Accent, bg));
            }
            AgendaState::Done => {
                self.text(side.x1 - 5, y, "done", self.on(Tone::Ok, bg));
            }
            _ => {}
        }
    }

    /// SESSIONS: one session's rows (§2.1).
    fn session_row(
        &mut self,
        panel: &Panel,
        side: &SideGeom,
        session: &SessionRow,
        slot: &SessionSlot,
    ) {
        let bg = self.row_bg(panel, &session.id);
        self.fill(side.x0 + 1, side.x1, slot.row, bg);
        self.row_mark(panel, &session.id, side, slot.row);
        if !slot.single {
            self.fill(side.x0 + 1, side.x1, slot.calls_row, bg);
            self.row_mark(panel, &session.id, side, slot.calls_row);
        }
        let mut x = self.tone_at(
            side.x0 + 2,
            slot.row,
            &session.id,
            self.on(Tone::Violet, bg).bolded(),
        );
        let backend_width = side_backend_width(side.x0, side.x1, &session.backend);
        let backend = fit(&session.backend, backend_width);
        x = self.tone_at(x + 1, slot.row, &backend, self.on(Tone::Violet, bg));
        self.tone_at(
            x + 2,
            slot.row,
            &fit(&session.task, side_task_width(side.x0, side.x1)),
            self.on(Tone::Bright, bg),
        );
        let state_end = slot.meter_x.saturating_sub(1);
        match session.state {
            SessionState::Running => {
                // A running session with no tool in flight is waiting on the
                // model, which is a real state and not a missing one.
                let label = if session.tool.is_empty() {
                    "thinking"
                } else {
                    session.tool.as_str()
                };
                self.text(slot.state_x, slot.row, "⣾", self.on(Tone::Accent, bg));
                self.clipped(
                    slot.state_x + 2,
                    slot.row,
                    label,
                    self.on(Tone::AccentBright, bg),
                    state_end,
                );
            }
            SessionState::Waiting => {
                // The shell puts the parked action in `tool`, so the row can say
                // *what* is waiting instead of only that something is. An empty
                // name means the supervisor knows it is parked but not on what;
                // the plain label is then the honest text.
                self.clipped(
                    slot.state_x,
                    slot.row,
                    &session.state_label(),
                    self.on(Tone::Warn, bg),
                    state_end,
                );
            }
            SessionState::Answer => {
                // The worker ended its turn on a question: a typed answer
                // resumes it, so the row says so instead of the approval words
                // whose key would refuse it.
                self.clipped(
                    slot.state_x,
                    slot.row,
                    &session.state_label(),
                    self.on(Tone::Warn, bg),
                    state_end,
                );
            }
            SessionState::Review => {
                // Finished work nobody accepted: the report asked a question
                // (is this done?), not an approval. Same glyph as a wait so the
                // column scans as "person needed", different words — and the
                // ticket, because "待验收" alone does not say which work is
                // waiting.
                self.clipped(
                    slot.state_x,
                    slot.row,
                    &session.state_label(),
                    self.on(Tone::Cyan, bg),
                    state_end,
                );
            }
            SessionState::Listening => {
                // A worker that answered and is still up: the row says what the
                // person can do next, because the state itself is invisible —
                // nothing is running and nothing is owed.
                self.clipped(
                    slot.state_x,
                    slot.row,
                    &session.state_label(),
                    self.on(Tone::Accent, bg),
                    state_end,
                );
            }
            SessionState::Idle => {
                let label = if session.idle.is_empty() {
                    "idle".to_string()
                } else {
                    format!("idle {}", session.idle)
                };
                self.clipped(
                    slot.state_x,
                    slot.row,
                    &label,
                    self.on(Tone::Dim, bg),
                    state_end,
                );
            }
            // A settled session keeps its row so history stays answerable, but
            // it is drawn as over: `done`/`failed` carry their own tone and
            // their own glyph, which survive a terminal without colour.
            SessionState::Done => {
                self.clipped(
                    slot.state_x,
                    slot.row,
                    "✓ done",
                    self.on(Tone::Ok, bg),
                    state_end,
                );
            }
            SessionState::Failed => {
                self.clipped(
                    slot.state_x,
                    slot.row,
                    "✗ failed",
                    self.on(Tone::Error, bg),
                    state_end,
                );
            }
        }
        let meter = format!(
            "{}{:>3}%",
            ctx_bar(session.ctx_percent, 4),
            (session.ctx_percent * 100.0).round() as u16
        );
        self.text(
            slot.meter_x,
            slot.row,
            &meter,
            self.on(ctx_tone(session.ctx_percent), bg),
        );

        if slot.single {
            return;
        }
        let mut x = self.tone_at(
            slot.calls_x,
            slot.calls_row,
            "╰ ",
            self.on(Tone::Chrome, bg),
        );
        let recent: Vec<&ToolCallRow> = session.tools.iter().rev().take(3).rev().collect();
        // Older calls are dropped from the row, so say how many: a silent
        // truncation reads as "that was all of them". The hub inspector already
        // prints `… 前面 N 步` for the same reason.
        let hidden = session.tools.len().saturating_sub(recent.len());
        for (index, call) in recent.iter().enumerate() {
            if index > 0 {
                x = self.tone_at(x, slot.calls_row, " · ", self.on(Tone::Chrome, bg));
            }
            let name_tone = if call.ok.is_none() {
                Tone::Bright
            } else {
                Tone::Dim
            };
            x = self.tone_at(
                x,
                slot.calls_row,
                &format!("{} ", call.name),
                self.on(name_tone, bg),
            );
            let (glyph, tone) = match call.ok {
                None => ("⠋", Tone::Accent),
                Some(true) => ("✓", Tone::Ok),
                Some(false) => ("✗", Tone::Error),
            };
            x = self.tone_at(x, slot.calls_row, glyph, self.on(tone, bg));
            if x >= slot.calls_end {
                break;
            }
        }
        if hidden > 0 {
            let tail = format!(" +{hidden}");
            if x + visible_width(&tail) < slot.calls_end {
                self.text(x, slot.calls_row, &tail, self.on(Tone::Chrome, bg));
            }
        }
    }

    /// WATCH, one line: `● disk /  71%  ▁▂▃▄▅▆▇█  ok  13:59` (§2.1).
    fn watch_row(&mut self, panel: &Panel, side: &SideGeom, item: &WatchRow, y: u16) {
        let bg = if item.bad {
            Some(SURFACE_WARN)
        } else {
            self.row_bg(panel, &item.id)
        };
        self.fill(side.x0 + 1, side.x1, y, bg);
        self.row_mark(panel, &item.id, side, y);
        let (glyph, tone) = if item.bad {
            ("▲", Tone::Error)
        } else {
            ("●", Tone::Ok)
        };
        let mut x = self.tone_at(side.x0 + 2, y, glyph, self.on(tone, bg));
        x = self.tone_at(x + 1, y, &fit(&item.name, 13), self.on(Tone::Bright, bg));
        let value_tone = if item.bad { Tone::Error } else { Tone::Bright };
        x = self.tone_at(x, y, &fit_right(&item.value, 6), self.on(value_tone, bg));
        let verdict_tone = if item.bad { Tone::Error } else { Tone::Ok };
        let verdict = if item.bad { "bad" } else { "ok" };
        if item.bad && !item.note.is_empty() {
            // The note used to take the whole rest of the row and return, which
            // dropped the `bad` verdict, the sample time and the trend line on
            // exactly the row that most needed them: a breach with no time is a
            // breach nobody can correlate with anything. The note is clipped to
            // the space left before the verdict, and both the verdict and the
            // time stay.
            let at_x = side.x1.saturating_sub(6);
            let verdict_x = at_x.saturating_sub(5);
            self.clipped(
                x + 2,
                y,
                &item.note,
                self.on(Tone::Error, bg),
                verdict_x.saturating_sub(1),
            );
            self.text(verdict_x, y, verdict, self.on(verdict_tone, bg));
            if side.x1 > side.x0 + 7 {
                self.text(at_x, y, &item.at, self.on(Tone::Dim, bg));
            }
            return;
        }
        if self.wants_trend() {
            let spark = sparkline(&item.history);
            x = self.tone_at(
                watch_spark_column(side.x0),
                y,
                &spark,
                self.on(Tone::Accent, bg),
            );
        } else {
            x += 1;
        }
        self.tone_at(x + 2, y, verdict, self.on(verdict_tone, bg));
        if side.x1 > side.x0 + 7 {
            self.text(side.x1 - 6, y, &item.at, self.on(Tone::Dim, bg));
        }
    }

    /// The input row: `❯ ` then the draft and the cursor (§2.1).
    ///
    /// A draft longer than the row scrolls horizontally instead of being cut at
    /// the right edge: `Screen::put` drops what does not fit, so a long message
    /// used to end mid-word with the cursor invisible, and the person had no way
    /// to see what they had typed past the edge.
    fn input_row(&mut self, panel: &Panel) {
        let y = self.screen.height().saturating_sub(2);
        let focused = panel.focus == Focus::Input;
        let prompt_tone = if focused { Tone::Accent } else { Tone::Dim };
        self.text(1, y, "❯ ", self.style(prompt_tone));
        let (before, at, after) = panel.draft_at_cursor();
        let text_style = self.style(Tone::Bright);
        // Columns the draft may use: from after the prompt to one before the
        // right edge.
        let room = self.screen.width().saturating_sub(4);
        let cursor_col =
            visible_width(&before) + visible_width(at.map(String::from).as_deref().unwrap_or(" "));
        // Keep a few columns past the cursor so the word being typed is not
        // flush against the edge; the row scrolls left as the cursor advances.
        let margin = 4u16.min(room / 4);
        let scroll = cursor_col.saturating_add(margin).saturating_sub(room);
        let mut x = 3u16;
        let before_visible = skip_columns(&before, scroll);
        self.text(x, y, &before_visible, text_style.clone());
        x = x.saturating_add(visible_width(&before_visible));
        if focused {
            // The cursor is a filled cell: the glyph under it, inverted. Without
            // colour it is a bold cell instead, which every terminal shows.
            let under = at
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| " ".to_string());
            let style = if self.mono {
                text_style.clone().bolded()
            } else {
                CellStyle::both((0x10, 0x13, 0x1a), self.palette.bright)
            };
            self.text(x, y, &under, style);
            x = x.saturating_add(visible_width(&under).max(1));
        } else if let Some(ch) = at {
            let ch = ch.to_string();
            self.text(x, y, &ch, text_style.clone());
            x = x.saturating_add(visible_width(&ch));
        }
        // The rest of the draft, clipped at the edge.
        let used = x.saturating_sub(3);
        let tail = take_columns(&after, room.saturating_sub(used));
        self.text(x, y, &tail, text_style);
    }

    /// The key-hint row: the keys for the focused pane, the focus tag and the
    /// way out (§3).
    ///
    /// The right-hand block carries the two keys that work from every pane —
    /// the hub chord and the exit — so neither has to be squeezed into a pane's
    /// own key list. `hint_chat` already fills its 100-column budget in the
    /// narrowest supported terminal, so appending the chord there would have
    /// truncated a real key.
    fn hints(&mut self, panel: &Panel) {
        let y = self.screen.height().saturating_sub(1);
        let width = self.screen.width();
        let exit = aish_i18n::t("shell.board.exit_hint");
        let exit_width = visible_width(&exit);
        let hub = crate::text::hub_chord();
        let hub_width = visible_width(&hub);
        let proactive = crate::text::proactive_chord();
        let proactive_width = visible_width(&proactive);
        let tag = format!("[{}]", panel.focus.tag());
        let tag_width = visible_width(&tag);
        // Right block: `Ctrl+P 主动助手  ^S Hub  [FOCUS]  Ctrl+C exit`.
        // The proactive chord needs a descriptive label, not a bare `^P`; below
        // the full-hint width it moves to the help overlay and empty state so
        // the compact pane keys keep their 80-column budget.
        let exit_x = width.saturating_sub(exit_width + 1);
        let tag_x = exit_x.saturating_sub(tag_width + 2);
        let hub_x = tag_x.saturating_sub(hub_width + 2);
        let proactive_x = hub_x.saturating_sub(proactive_width + 2);
        // The armed confirmation outranks the pane's key list: it names the
        // one session a second press would act on, and a delete outranks a stop
        // because it is the one that cannot be undone. An armed unschedule
        // belongs here too: it is the one confirmation whose window used to
        // never close, so the row has to say what the second `x` would cancel.
        let armed = panel
            .confirm_delete
            .as_deref()
            .map(crate::text::confirm_delete)
            .or_else(|| panel.confirm_stop.as_deref().map(crate::text::confirm_stop))
            .or_else(|| {
                panel
                    .confirm_unschedule
                    .as_deref()
                    .map(crate::text::confirm_unschedule)
            });
        // The hint must stop before the right block: a hint that runs under it
        // reads as one garbled key list, and the tag is how the user knows
        // which pane `y`/`x`/`u` would act on. The proactive chord is shown
        // whenever the pane hint still fits beside it; a roomy screen keeps the
        // full hint, a cramped one falls back to the compact hint instead of
        // clipping a real key mid-word.
        let full = crate::text::hint(panel.focus);
        let narrow = crate::text::hint_narrow(panel.focus);
        let fits = |text: &str, right_x: u16| visible_width(text) <= right_x.saturating_sub(2);
        let (hint, limit, show_proactive) = if let Some(line) = &armed {
            if fits(line, proactive_x) {
                (line.clone(), proactive_x.saturating_sub(1), true)
            } else {
                (line.clone(), hub_x.saturating_sub(1), false)
            }
        } else if width >= FULL_HINT_WIDTH && fits(&full, proactive_x) {
            (full, proactive_x.saturating_sub(1), true)
        } else if fits(&narrow, proactive_x) {
            (narrow, proactive_x.saturating_sub(1), true)
        } else if width >= FULL_HINT_WIDTH && fits(&full, hub_x) {
            (full, hub_x.saturating_sub(1), false)
        } else {
            (narrow, hub_x.saturating_sub(1), false)
        };
        let mut style = self.style(if armed.is_some() {
            Tone::Warn
        } else {
            Tone::Chrome
        });
        if armed.is_some() {
            style = style.bolded();
        }
        self.clipped(1, y, &hint, style, limit);

        if show_proactive {
            self.text(proactive_x, y, &proactive, self.style(Tone::Cyan));
        }
        self.text(hub_x, y, &hub, self.style(Tone::Chrome));
        self.text(tag_x, y, &tag, self.style(Tone::Accent).bolded());
        self.text(exit_x, y, &exit, self.style(Tone::Dim));
    }

    /// The Agent Hub: a roster on the left, the selected agent's inspector on
    /// the right (the hub surface).
    ///
    /// Narrow terminals get one column and `Tab` swaps it: the reference's
    /// "narrow is not a shrunken wide screen" rule. The painter reads the
    /// layout decision from [`crate::hub::split`], so the key handler and the
    /// frame can never disagree about which mode is on screen.
    /// The hub's screens, with the dialog composer when one is open.
    ///
    /// The hub owns the whole screen, so its input row has to be drawn here:
    /// `draw_with` returns after painting the hub, and the console's own input
    /// row never runs. Without this a composer that is open has nowhere to
    /// appear and the person types into nothing.
    fn hub_with_composer(
        &mut self,
        hub: &crate::hub::Hub,
        snapshot: &Snapshot,
        hint: Option<&str>,
        composer: Option<&Panel>,
    ) {
        let width = self.screen.width();
        let height = self.screen.height();
        if width < crate::hub::MIN_WIDTH || height < crate::hub::MIN_HEIGHT {
            self.text(0, 0, crate::hub::TOO_SMALL, self.style(Tone::Error));
            return;
        }
        let split = crate::hub::split(width);
        // A composer takes a row of its own, so the frame ends one row earlier
        // when one is open; otherwise it would overpaint the bottom border and
        // the composer would sit on the frame's line.
        let composing = composer.is_some_and(|panel| panel.conversing.is_some())
            && hub.screen == crate::hub::HubScreen::Dialog;
        // The two footer rows are the hub's own: the console's input row and
        // key hints are behind the overlay and must not show through.
        let bottom = if composing {
            height.saturating_sub(3)
        } else {
            height.saturating_sub(2)
        };
        let top = 1;

        // The frame: one box in split mode, one in narrow mode. The title says
        // which agent the inspector belongs to, so a narrow screen still knows
        // what it is looking at.
        let title = match (hub.screen, split) {
            // The dialog names the agent and says what the screen is, so a
            // person who lands in it by a key they do not remember still knows
            // they are reading a conversation rather than the agent's record.
            (crate::hub::HubScreen::Dialog, _) => match hub.selected(snapshot) {
                Some(row) => format!("{} · {}", aish_i18n::t("shell.board.hub_dialog"), row.id),
                None => aish_i18n::t("shell.board.hub_dialog"),
            },
            (crate::hub::HubScreen::Detail, _) => match hub.selected(snapshot) {
                Some(row) => format!("Agent Hub · {}", row.id),
                None => "Agent Hub".to_string(),
            },
            (crate::hub::HubScreen::Roster, true) => "Agent Hub".to_string(),
            (crate::hub::HubScreen::Roster, false) => match hub.selected(snapshot) {
                Some(row) => format!("Agent Hub · {}", row.id),
                None => "Agent Hub".to_string(),
            },
        };
        let rect = Rect::new(0, 0, width.saturating_sub(1), bottom);
        self.frame(rect, &title, false, "");
        // The tail is drawn one cell clear of the right border and needs the
        // title's own width plus a gap to its left, so that is the budget the
        // summary has to fit; a summary that does not fit is shortened rather
        // than dropped, because a title that says nothing about the roster
        // beside it is worse than a terse one.
        let title_width = visible_width(&format!("┌ {title} "));
        let budget = rect
            .x1
            .saturating_sub(rect.x0)
            .saturating_sub(title_width as u16)
            .saturating_sub(4);
        let summary = hub.summary_fitting(snapshot, budget);
        self.tail_text(rect, 0, &format!("{summary} "));

        let entries = hub.entries(snapshot);
        let selected = hub.selected_index(snapshot);
        match hub.screen {
            // The dialog takes the whole frame: the roster and the divider
            // belong to a screen that is not up.
            crate::hub::HubScreen::Dialog | crate::hub::HubScreen::Detail => {
                self.hub_inspector(hub, snapshot, rect, top, bottom);
            }
            crate::hub::HubScreen::Roster if split => {
                let roster_w = crate::hub::roster_width(width);
                let roster = Rect::new(0, top, roster_w.saturating_sub(1), bottom);
                self.hub_roster(hub, &entries, selected, roster, top, bottom);
                let detail = Rect::new(
                    roster_w.saturating_sub(1),
                    top,
                    width.saturating_sub(1),
                    bottom,
                );
                self.hub_inspector(hub, snapshot, detail, top, bottom);
            }
            crate::hub::HubScreen::Roster if hub.narrow_detail => {
                self.hub_inspector(hub, snapshot, rect, top, bottom);
            }
            crate::hub::HubScreen::Roster => {
                self.hub_roster(hub, &entries, selected, rect, top, bottom);
            }
        }

        let hint_row = height.saturating_sub(1);
        // The composer takes the row above the hints, and only in the dialog:
        // that is the one screen where a person writes to the agent rather than
        // reading it. `bottom` already left that row free.
        if let (Some(panel), crate::hub::HubScreen::Dialog) = (composer, hub.screen) {
            if let Some(id) = panel.conversing.as_deref() {
                self.hub_composer(
                    id,
                    &panel.draft,
                    panel.cursor,
                    height.saturating_sub(2),
                    width,
                );
            }
        }
        // A delete outranks a stop: it is the confirmation that cannot be
        // taken back, so it is the one the person must be reading.
        let armed = hub
            .confirm_delete
            .as_deref()
            .map(crate::text::confirm_delete)
            .or_else(|| hub.confirm_stop.as_deref().map(crate::text::confirm_stop));
        if let Some(armed) = armed {
            self.clipped(
                1,
                hint_row,
                &armed,
                self.style(Tone::Warn).bolded(),
                width.saturating_sub(1),
            );
        } else if let Some(hint) = hint {
            self.clipped(
                1,
                hint_row,
                &format!("ⓘ {}", truncate(hint, 80)),
                self.style(Tone::Accent),
                width.saturating_sub(1),
            );
        } else if composing {
            // The composer owns the keyboard, so the scroll keys the hub hint
            // names are now characters. Naming the two keys that still mean
            // something is the difference between a hint and a lie.
            self.clipped(
                1,
                hint_row,
                &aish_i18n::t("shell.board.hub_hint_composing"),
                self.style(Tone::Chrome),
                width.saturating_sub(1),
            );
        } else {
            // A live dialog says the agent is waiting for a message and names the
            // key; a finished one does not, because `i` would do nothing there.
            let text = match (hub.screen, hub.selected(snapshot)) {
                (crate::hub::HubScreen::Dialog, Some(row)) => crate::hub::dialog_hints(row.state),
                _ => crate::hub::hints(split, hub.screen, hub.narrow_detail),
            };
            self.clipped(
                1,
                hint_row,
                &text,
                self.style(Tone::Chrome),
                width.saturating_sub(1),
            );
        }
    }

    /// The dialog's composer row: who it is addressed to, and what is typed.
    ///
    /// Names the agent, because a composer that does not say where the words
    /// are going is the same defect the hub's title exists to prevent.
    fn hub_composer(&mut self, id: &str, draft: &str, cursor: usize, y: u16, width: u16) {
        let label = format!("❯ {id} ");
        self.clipped(
            1,
            y,
            &label,
            self.style(Tone::Accent).bolded(),
            width.saturating_sub(1),
        );
        let x = 1u16.saturating_add(visible_width(&label));
        // The draft scrolls with the cursor, like the console's own row: a long
        // message must not push its own cursor off the right edge.
        let room = width.saturating_sub(x).saturating_sub(2);
        let before: String = draft.chars().take(cursor).collect();
        let after: String = draft.chars().skip(cursor).collect();
        let cursor_col = visible_width(&before);
        let margin = 4u16.min(room / 4);
        let scroll = cursor_col.saturating_add(margin).saturating_sub(room);
        let shown = format!("{}{}", skip_columns(&before, scroll), after);
        self.clipped(
            x,
            y,
            &shown,
            self.style(Tone::Bright),
            width.saturating_sub(1),
        );
    }

    /// The roster column: one entry per agent, windowed around the cursor.
    fn hub_roster(
        &mut self,
        hub: &crate::hub::Hub,
        entries: &[crate::hub::Entry<'_>],
        selected: Option<usize>,
        rect: Rect,
        top: u16,
        bottom: u16,
    ) {
        let text_x = rect.x0 + 2;
        let text_end = rect.x1.saturating_sub(1);
        // The filter line, when the person is typing one, replaces the first
        // body row: a filter that is not visible is a filter nobody trusts.
        let mut row = top;
        if hub.filtering || !hub.filter.is_empty() {
            let caret = if hub.filtering { "▏" } else { "" };
            self.clipped(
                text_x,
                row,
                &format!("/{}{caret}", hub.filter),
                self.style(Tone::Accent).bolded(),
                text_end,
            );
            row += 1;
        }
        if entries.is_empty() {
            self.clipped(
                text_x,
                row,
                &if hub.filter.is_empty() {
                    aish_i18n::t("shell.board.no_agents_yet")
                } else {
                    aish_i18n::t("shell.board.no_agents_match")
                },
                self.style(Tone::Dim),
                text_end,
            );
            return;
        }
        let needs: Vec<u16> = entries
            .iter()
            .map(|row| crate::hub::entry_rows(row))
            .collect();
        let budget = usize::from(bottom.saturating_sub(row));
        let pick = crate::hub::window(&needs, budget, selected);
        if pick.before > 0 {
            self.clipped(
                text_x,
                row,
                &format!("… {} more", pick.before),
                self.style(Tone::Dim),
                text_end,
            );
            row += 1;
        }
        for (offset, entry) in entries.iter().skip(pick.start).take(pick.shown).enumerate() {
            let index = pick.start + offset;
            let is_selected = selected == Some(index);
            let bg = is_selected.then_some(SURFACE);
            self.fill(rect.x0 + 1, rect.x1, row, bg);
            let mut x = self.tone_at(
                text_x,
                row,
                if is_selected { "❯ " } else { "  " },
                self.on(Tone::Accent, bg),
            );
            x = self.tone_at(
                x,
                row,
                &crate::hub::state_glyph(entry.state).to_string(),
                self.on(state_tone(entry.state), bg),
            );
            x = self.tone_at(x + 1, row, &entry.id, self.on(Tone::Violet, bg).bolded());
            // The task starts at the same column on every row, so a roster can
            // be scanned by task: ids and backends vary in length, and with
            // each row's task starting wherever the one before it ended there
            // is no column to read down.
            //
            // The id and the backend both live inside the fixed column, which
            // is what keeps the task aligned: drawing the backend after it
            // would push the task right by exactly the backend's width.
            let task_x = text_x.saturating_add(crate::hub::TASK_COLUMN);
            let backend = if entry.backend.is_empty() {
                String::new()
            } else {
                format!(" {}", entry.backend)
            };
            // An id or backend wider than the column keeps its own width
            // rather than being cut: the task moves right on that row alone,
            // which is better than an id nobody can read.
            let mut x = x.max(task_x);
            if !backend.is_empty() && x < task_x {
                x = self.clipped(
                    x,
                    row,
                    &backend,
                    self.on(Tone::Violet, bg),
                    task_x.saturating_sub(1),
                );
            }
            if !entry.task.is_empty() && task_x < text_end {
                self.clipped(
                    task_x,
                    row,
                    &entry.task,
                    self.on(Tone::Bright, bg),
                    text_end,
                );
            }
            row += 1;
            if crate::hub::entry_rows(entry) > 1 && row < bottom {
                self.fill(rect.x0 + 1, rect.x1, row, bg);
                let calls: Vec<String> = entry
                    .tools
                    .iter()
                    .rev()
                    .take(3)
                    .rev()
                    .map(|call| {
                        let glyph = match call.ok {
                            None => '⠋',
                            Some(true) => '✓',
                            Some(false) => '✗',
                        };
                        format!("{} {glyph}", call.name)
                    })
                    .collect();
                self.clipped(
                    rect.x0 + 4,
                    row,
                    &format!("╰ {}", calls.join(" · ")),
                    self.on(Tone::Dim, bg),
                    text_end,
                );
                row += 1;
            }
            if row >= bottom {
                break;
            }
        }
        let hidden = pick.after;
        if hidden > 0 && row < bottom {
            self.clipped(
                text_x,
                row,
                &format!("… {hidden} more"),
                self.style(Tone::Dim),
                text_end,
            );
        }
    }

    /// The inspector column: the selected agent's sections, wrapped and
    /// windowed so long content scrolls instead of being cut.
    fn hub_inspector(
        &mut self,
        hub: &crate::hub::Hub,
        snapshot: &Snapshot,
        rect: Rect,
        top: u16,
        bottom: u16,
    ) {
        let selected = hub.selected(snapshot);
        let showing_selected = hub.output_id.as_deref() == hub.selected.as_deref();
        let output: &[String] = if showing_selected { &hub.output } else { &[] };
        let blocks: &[aish_core::OutputBlock] = if showing_selected { &hub.blocks } else { &[] };
        // The dialog is the same transcript with the metadata sections dropped
        // and the roster's column gone, so it needs its own width: measuring
        // it as an inspector would wrap the conversation a third narrower than
        // the screen allows.
        let dialog = hub.screen == crate::hub::HubScreen::Dialog;
        let text_width = if dialog {
            crate::hub::dialog_text_width(self.screen.width())
        } else {
            crate::hub::inspector_text_width(self.screen.width())
        };
        let rows = if dialog {
            crate::hub::dialog(selected, blocks, output, text_width, &hub.expanded)
        } else {
            crate::hub::inspector(
                selected,
                blocks,
                output,
                text_width,
                &hub.expanded,
                hub.result.as_ref(),
            )
        };
        // A vertical divider, so the two columns read as two panes.
        if rect.x0 > 0 {
            for row in top..bottom {
                self.text(rect.x0, row, "│", self.style(Tone::Chrome));
            }
            self.text(
                rect.x0,
                top.saturating_sub(1),
                "┬",
                self.style(Tone::Chrome),
            );
        }
        let text_x = rect.x0 + 2;
        let text_end = rect.x1.saturating_sub(1);
        // The same wrapping the key handler measures its scroll bound against:
        // a `PgDn` that banks rows the painter never draws is a dead key.
        let laid = crate::hub::lay_out(&rows, text_width);
        let body_rows = usize::from(bottom.saturating_sub(top));
        let total = laid.len();
        // Overflow reserves the last body row for the `↓ N more` marker: a
        // marker drawn over a content row would hide the very line it says is
        // there, which is how a `PgDn` that reaches the bottom loses its last
        // row.
        let content_rows = crate::hub::content_rows(total, body_rows);
        let scroll = usize::from(hub.scroll).min(total.saturating_sub(content_rows));
        for (index, row) in laid.iter().skip(scroll).take(content_rows).enumerate() {
            let y = top + index as u16;
            let (tone, bold) = match row.kind {
                crate::hub::RowKind::Heading => (Tone::Cyan, true),
                crate::hub::RowKind::Body => (Tone::Bright, false),
                crate::hub::RowKind::Dim => (Tone::Dim, false),
                crate::hub::RowKind::Thinking => (Tone::Dim, false),
                // The person's own words: bright like body text, not dimmed
                // like the model's reasoning — the two are opposite sides of
                // the conversation and must not read alike.
                crate::hub::RowKind::User => (Tone::Bright, false),
                crate::hub::RowKind::Tool => (Tone::Accent, false),
                crate::hub::RowKind::ToolResult { ok } => match ok {
                    Some(false) => (Tone::Error, false),
                    Some(true) => (Tone::Ok, false),
                    None => (Tone::Dim, false),
                },
                // The card's completion row: green on success, red on failure,
                // dim when the worker never reported an outcome.
                crate::hub::RowKind::ToolEnd { ok } => match ok {
                    Some(false) => (Tone::Error, false),
                    Some(true) => (Tone::Ok, false),
                    None => (Tone::Dim, false),
                },
                crate::hub::RowKind::Code => (Tone::Coral, false),
                crate::hub::RowKind::Blank => continue,
            };
            let base = self.style(tone);
            let base = if bold { base.bolded() } else { base };
            // Truncate each span to what still fits, then hand the run to the
            // screen: cuts fall on cell boundaries, never mid-glyph, and the
            // row-level tone is the floor a span's own emphasis sits on.
            let limit = usize::from(text_end.saturating_sub(text_x + row.x));
            let mut used = 0usize;
            let mut painted: Vec<(String, CellStyle)> = Vec::new();
            for span in &row.spans {
                if used >= limit {
                    break;
                }
                let cut = truncate(&span.text, u16::try_from(limit - used).unwrap_or(u16::MAX));
                used += visible_width(&cut) as usize;
                let dim = if self.mono {
                    None
                } else {
                    Some(self.palette.dim)
                };
                painted.push((
                    cut,
                    span_style(&base, span.style.clone(), bold, self.mono, dim),
                ));
            }
            self.screen.put_spans(text_x + row.x, y, &painted);
        }
        if content_rows < body_rows {
            let more = total.saturating_sub(scroll + content_rows);
            if more > 0 {
                self.text(
                    text_x,
                    bottom.saturating_sub(1),
                    &format!("↓ {more} more"),
                    self.style(Tone::Dim),
                );
            }
        }
    }

    /// Fill and frame a centered overlay panel.
    fn overlay_box(&mut self, x0: u16, y0: u16, x1: u16, y1: u16, title: &str) {
        let bw = x1.saturating_sub(x0).saturating_add(1);
        let surface = if self.mono {
            CellStyle::default().bolded()
        } else {
            CellStyle {
                bg: Some(SURFACE),
                ..CellStyle::default()
            }
        };
        for row in y0..=y1 {
            self.screen.fill_row(x0, row, bw, ' ', &surface);
        }
        let border = self.style(Tone::Accent);
        let fill = "─".repeat(usize::from(bw.saturating_sub(2)));
        self.text(x0, y0, &format!("╭{fill}╮"), border.clone());
        self.text(x0, y1, &format!("╰{fill}╯"), border.clone());
        for row in (y0 + 1)..y1 {
            self.text(x0, row, "│", border.clone());
            self.text(x1, row, "│", border.clone());
        }
        let title = format!(" {title} ");
        self.text(x0 + 2, y0, &title, self.style(Tone::Bright).bolded());
    }

    /// The detail overlay, 70% × 60% of the screen (§3).
    fn detail(&mut self, detail: &Detail, scroll: u16) {
        let width = self.screen.width();
        let height = self.screen.height();
        let bw = width * 7 / 10;
        let bh = height * 6 / 10;
        if bw < 20 || bh < 6 {
            return;
        }
        let x0 = (width - bw) / 2;
        let y0 = (height - bh) / 2;
        let x1 = x0 + bw - 1;
        let y1 = y0 + bh - 1;
        self.overlay_box(x0, y0, x1, y1, &detail.title);

        // Lay the rows out first, then window them: a detail exists to show a
        // whole command or a whole rationale, so a value wraps instead of being
        // cut. Long content scrolls rather than disappearing.
        let key_x = x0 + 3;
        let value_x = x0 + 16;
        let value_width = x1.saturating_sub(2 + value_x).max(4);
        // One entry per screen row; each row is the cells to paint on it.
        let mut laid: Vec<Vec<(u16, String, bool)>> = Vec::new();
        for line in &detail.lines {
            for (index, part) in wrap(&line.value, value_width).into_iter().enumerate() {
                let mut row: Vec<(u16, String, bool)> = Vec::new();
                if index == 0 {
                    row.push((key_x, line.key.clone(), true));
                }
                row.push((value_x, part, line.dim));
                laid.push(row);
            }
        }
        let body_top = y0 + 2;
        let body_rows = usize::from(bh.saturating_sub(4));
        let total = laid.len();
        let scroll = usize::from(scroll).min(total.saturating_sub(body_rows));
        for (index, row) in laid.iter().skip(scroll).take(body_rows).enumerate() {
            let y = body_top + index as u16;
            for (x, text, dim) in row {
                let tone = if *dim { Tone::Dim } else { Tone::Bright };
                self.clipped(*x, y, text, self.style(tone), x1 - 2);
            }
        }
        let footer = if total > body_rows {
            format!(
                "Esc 关闭   ↑↓ 滚动 · 还有 {} 行",
                total.saturating_sub(body_rows)
            )
        } else {
            "Esc 关闭".to_string()
        };
        self.text(x0 + 3, y1 - 1, &footer, self.style(Tone::Chrome));
    }

    /// The help overlay: the key table in the same frame as a detail overlay.
    fn help(&mut self) {
        let detail = Detail::new(
            aish_i18n::t("shell.board.help_title"),
            help_rows()
                .into_iter()
                .map(|(k, v)| (k, v, false))
                .collect(),
        );
        self.detail(&detail, 0);
    }

    /// The proactive panel: summary, attention budgets and a bounded recent
    /// decision log, with feedback key hints and the transient note.
    fn proactive(&mut self, panel: &Panel) {
        let width = self.screen.width();
        let height = self.screen.height();
        let (bw, bh) = if width < FULL_HINT_WIDTH {
            (width.saturating_sub(4), height.saturating_sub(2))
        } else {
            (width * 85 / 100, height * 80 / 100)
        };
        if bw < 24 || bh < 10 {
            return;
        }
        let x0 = (width - bw) / 2;
        let y0 = (height - bh) / 2;
        let x1 = x0 + bw - 1;
        let y1 = y0 + bh - 1;
        self.overlay_box(x0, y0, x1, y1, &crate::text::proactive_title());

        let text_x = x0 + 3;
        let text_end = x1.saturating_sub(2);
        let text_width = text_end.saturating_sub(text_x).max(4);
        let proactive = &panel.snapshot.proactive;
        let selected = panel.selected_proactive_index();

        let mode = if proactive.mode.is_empty() {
            crate::text::proactive_none()
        } else {
            crate::text::proactive_mode_label(&proactive.mode)
        };
        let enabled_categories: Vec<String> = proactive
            .categories_enabled
            .iter()
            .map(|category| crate::text::proactive_category_label(category))
            .collect();
        let muted_categories: Vec<String> = proactive
            .muted_categories
            .iter()
            .map(|category| crate::text::proactive_category_label(category))
            .collect();
        let mut summary_src: Vec<(String, Tone, bool)> = vec![
            (
                format!("{}: {mode}", crate::text::proactive_mode()),
                Tone::Bright,
                false,
            ),
            (
                format!(
                    "{}: {}",
                    crate::text::proactive_enabled_categories(),
                    proactive_list(&enabled_categories)
                ),
                Tone::Bright,
                false,
            ),
        ];
        if !muted_categories.is_empty() {
            summary_src.push((
                format!(
                    "{}: {}",
                    crate::text::proactive_muted_categories(),
                    proactive_list(&muted_categories)
                ),
                Tone::Dim,
                false,
            ));
        }
        if proactive.pending_slow + proactive.pending_digest + proactive.followups > 0 {
            summary_src.push((
                format!(
                    "{}: {}",
                    crate::text::proactive_pending(),
                    crate::text::proactive_pending_value(proactive)
                ),
                Tone::Dim,
                false,
            ));
        }
        let mut summary_lines: Vec<ProactiveLine> = Vec::new();
        for (text, tone, bold) in summary_src {
            push_proactive_lines(&text, text_width, tone, bold, &mut summary_lines);
        }

        let recent = proactive.recent();
        let body_top = y0 + 2;
        let hint_text = crate::text::proactive_hint();
        let mut hint_lines: Vec<ProactiveLine> = Vec::new();
        if visible_width(&hint_text) <= text_width {
            hint_lines.push(ProactiveLine {
                text: hint_text,
                tone: Tone::Chrome,
                bold: false,
            });
        } else {
            push_proactive_lines(&hint_text, text_width, Tone::Chrome, false, &mut hint_lines);
        }
        let hint_rows = u16::try_from(hint_lines.len()).unwrap_or(u16::MAX).max(1);
        let status_row = y1.saturating_sub(1);
        let keys_top = status_row.saturating_sub(hint_rows);
        let body_rows = usize::from(keys_top.saturating_sub(body_top));
        // A one-line orientation belongs on a roomy screen, not at 80x24 where
        // the attention rows and the selected decision already fill the body.
        let mut intro_lines: Vec<ProactiveLine> = Vec::new();
        if body_rows >= 18 {
            push_proactive_lines(
                &crate::text::proactive_intro(),
                text_width,
                Tone::Chrome,
                false,
                &mut intro_lines,
            );
        }
        let intro_shown = intro_lines.len().min(body_rows.saturating_sub(4));
        for (index, line) in intro_lines.iter().take(intro_shown).enumerate() {
            self.clipped(
                text_x,
                body_top + index as u16,
                &line.text,
                self.style(line.tone),
                text_end,
            );
        }
        let summary_top = body_top + intro_shown as u16;
        let content_rows = body_rows.saturating_sub(intro_shown);
        // Reserve four rows for the recent header and the selected decision
        // (up to three lines); a four-category policy needs nine summary lines,
        // so halving the body would push the enabled category off 80x24.
        let summary_budget = content_rows.saturating_sub(4);
        let summary_shown = summary_lines.len().min(summary_budget);
        for (index, line) in summary_lines.iter().take(summary_shown).enumerate() {
            let y = summary_top + index as u16;
            let style = if line.bold {
                self.style(line.tone).bolded()
            } else {
                self.style(line.tone)
            };
            self.clipped(text_x, y, &line.text, style, text_end);
        }

        let remaining = content_rows.saturating_sub(summary_shown);
        if remaining > 0 {
            let recent_top = summary_top + summary_shown as u16;
            let header = if recent.is_empty() {
                crate::text::proactive_recent()
            } else {
                format!("{} ({})", crate::text::proactive_recent(), recent.len())
            };
            self.clipped(
                text_x,
                recent_top,
                &header,
                self.style(Tone::Accent).bolded(),
                text_end,
            );
            let decision_budget = remaining.saturating_sub(1);
            if decision_budget > 0 {
                if recent.is_empty() {
                    let mut empty_lines: Vec<ProactiveLine> = Vec::new();
                    push_proactive_lines(
                        &crate::text::proactive_no_decisions(),
                        text_width,
                        Tone::Bright,
                        true,
                        &mut empty_lines,
                    );
                    push_proactive_lines(
                        &crate::text::proactive_empty_hint(),
                        text_width,
                        Tone::Dim,
                        false,
                        &mut empty_lines,
                    );
                    for (index, line) in empty_lines.iter().take(decision_budget).enumerate() {
                        let style = if line.bold {
                            self.style(line.tone).bolded()
                        } else {
                            self.style(line.tone)
                        };
                        self.clipped(
                            text_x,
                            recent_top + 1 + index as u16,
                            &line.text,
                            style,
                            text_end,
                        );
                    }
                } else {
                    let mut decisions: Vec<Vec<ProactiveLine>> = Vec::with_capacity(recent.len());
                    for (index, decision) in recent.iter().enumerate() {
                        let is_selected = selected == Some(index);
                        let prefix = if is_selected { "❯ " } else { "  " };
                        let text =
                            format!("{prefix}{}", crate::text::proactive_decision_line(decision));
                        let tone = if is_selected {
                            Tone::Bright
                        } else if !decision.suppressed_by.is_empty() || decision.silent {
                            Tone::Dim
                        } else {
                            Tone::Bright
                        };
                        let mut lines = Vec::new();
                        push_proactive_lines(&text, text_width, tone, is_selected, &mut lines);
                        if decision.suppressed_by.is_empty() && !decision.why.is_empty() {
                            let why = format!("  {}", crate::text::proactive_why(decision));
                            push_proactive_lines(&why, text_width, Tone::Dim, false, &mut lines);
                        }
                        decisions.push(lines);
                    }
                    let heights: Vec<usize> = decisions.iter().map(Vec::len).collect();
                    let (start, end) = proactive_window(&heights, decision_budget, selected);
                    let mut row = recent_top + 1;
                    'outer: for decision in
                        decisions.iter().skip(start).take(end.saturating_sub(start))
                    {
                        for line in decision {
                            if row >= keys_top {
                                break 'outer;
                            }
                            let style = if line.bold {
                                self.style(line.tone).bolded()
                            } else {
                                self.style(line.tone)
                            };
                            self.clipped(text_x, row, &line.text, style, text_end);
                            row += 1;
                        }
                    }
                }
            }
        }

        for (index, line) in hint_lines.iter().enumerate() {
            self.clipped(
                text_x,
                keys_top + index as u16,
                &line.text,
                self.style(Tone::Chrome),
                text_end,
            );
        }
        if let Some(hint) = panel.hint.as_deref().filter(|text| !text.is_empty()) {
            self.clipped(
                text_x,
                status_row,
                &format!("ⓘ {hint}"),
                self.style(Tone::Dim),
                text_end,
            );
        }
    }
}

/// One wrapped proactive-panel line.
struct ProactiveLine {
    text: String,
    tone: Tone,
    bold: bool,
}

/// Wrap one string into the proactive panel's line buffer.
fn push_proactive_lines(
    text: &str,
    width: u16,
    tone: Tone,
    bold: bool,
    out: &mut Vec<ProactiveLine>,
) {
    for part in wrap(text, width) {
        out.push(ProactiveLine {
            text: part,
            tone,
            bold,
        });
    }
}

/// A comma list, or the panel's placeholder when empty.
fn proactive_list(items: &[String]) -> String {
    if items.is_empty() {
        crate::text::proactive_none()
    } else {
        items.join(", ")
    }
}

/// Pick the decision window that keeps the selected row visible.
fn proactive_window(heights: &[usize], budget: usize, selected: Option<usize>) -> (usize, usize) {
    let total = heights.len();
    if total == 0 || budget == 0 {
        return (0, 0);
    }
    let selected = selected.unwrap_or(total - 1).min(total - 1);
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = heights.get(selected).copied().unwrap_or(0);
    while end < total && used + heights[end] <= budget {
        used += heights[end];
        end += 1;
    }
    while start > 0 && used + heights[start - 1] <= budget {
        used += heights[start - 1];
        start -= 1;
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    /// A dim span takes the palette's dim colour and drops the row's bold.
    ///
    /// This is what makes a tool card's clock quieter than the tool name beside
    /// it; the row tone is the accent, and the clock must not be drawn in it.
    #[test]
    fn a_dim_span_drops_to_the_palette_dim_and_loses_bold() {
        let dim = (0x9a, 0xa3, 0xad);
        let base = CellStyle::fg((0x10, 0x20, 0x30)).bolded();
        let styled = span_style(&base, aish_md_render::MdStyle::Dim, true, false, Some(dim));
        assert_eq!(styled.fg, Some(dim), "the dim span moves to the dim colour");
        assert!(!styled.bold, "and is not bold");
    }

    /// Without a palette there is no dimmer colour, so the row tone stands.
    #[test]
    fn a_dim_span_without_a_palette_keeps_the_row_tone() {
        let base = CellStyle::fg((0x10, 0x20, 0x30)).bolded();
        let styled = span_style(&base, aish_md_render::MdStyle::Dim, true, true, None);
        assert_eq!(styled.fg, Some((0x10, 0x20, 0x30)));
        assert!(styled.bold, "mono keeps the row's own emphasis");
    }

    /// The other span styles are unaffected by the dim parameter.
    #[test]
    fn a_plain_span_still_inherits_the_row_tone() {
        let base = CellStyle::fg((0x10, 0x20, 0x30));
        let styled = span_style(
            &base,
            aish_md_render::MdStyle::Plain,
            false,
            false,
            Some((1, 2, 3)),
        );
        assert_eq!(styled.fg, Some((0x10, 0x20, 0x30)));
    }
    use super::*;
    use crate::state::{
        AgendaItem, AgendaState, AutoHeading, AutoRow, CardKind, CardState, DecisionCard, Detail,
        Focus, Header, Phase, ScheduleKind, ScheduleRow, SessionRow, SessionState, Snapshot,
        TimelineItem, ToolCallRow, WatchRow, Who,
    };

    /// The text of every row, trailing blanks trimmed.
    fn rows(screen: &Screen) -> Vec<String> {
        (0..screen.height())
            .map(|y| {
                let mut line = String::new();
                for cell in screen.cells_row(y) {
                    if cell.is_continuation() {
                        continue;
                    }
                    if cell.ch.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(&cell.ch);
                    }
                }
                line.trim_end().to_string()
            })
            .collect()
    }

    /// Render one frame with colour on, independent of the environment.
    fn render(panel: &Panel, width: u16, height: u16) -> Vec<String> {
        pin_locale();
        let mut screen = Screen::new(width, height);
        draw_with(panel, &Palette::default(), &mut screen, true);
        rows(&screen)
    }

    /// Pin the render language for this test thread.
    ///
    /// The hint row and the help overlay are translated, so a golden frame
    /// would otherwise depend on the runner's `LANG` — green on a Chinese
    /// desktop, red on CI. One `set_locale` per thread, because the manager is
    /// thread-local and re-parsing the YAML on every key press would make the
    /// suite crawl.
    fn pin_locale() {
        thread_local! {
            static PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        PINNED.with(|pinned| {
            if !pinned.replace(true) {
                aish_i18n::set_locale("zh-CN");
            }
        });
    }

    fn card(id: &str, kind: CardKind, state: CardState, what: &str, why: &str) -> TimelineItem {
        TimelineItem::Card(DecisionCard {
            id: id.to_string(),
            kind,
            ticket: "s2".to_string(),
            risk: if kind == CardKind::DangerousTool {
                "HIGH".to_string()
            } else {
                String::new()
            },
            what: what.to_string(),
            why: why.to_string(),
            state,
            at: "14:05".to_string(),
            proactive_signal: None,
        })
    }

    /// The board the design document draws in §2, as data.
    fn board() -> Panel {
        let mut panel = Panel {
            focus: Focus::Input,
            ..Panel::default()
        };
        panel.apply_snapshot(Snapshot {
            header: Header {
                phase: Phase::Planning,
                sessions_live: 3,
                sessions_max: 4,
                needs_you: 2,
                auto_total: 12,
                ctx_percent: 18,
                backends: "claude›aish›exec".to_string(),
                clock: "14:05".to_string(),
            },
            timeline: vec![
                TimelineItem::Message {
                    who: Who::You,
                    text: "把 staging 的 token 轮换了，prod 先别动".to_string(),
                    at: "14:04".to_string(),
                },
                TimelineItem::Message {
                    who: Who::Sup,
                    text: "拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康".to_string(),
                    at: "14:04".to_string(),
                },
                TimelineItem::Message {
                    who: Who::Sup,
                    text: "✓ s1 refactor parser 完成：改 4 个文件，测试 38/38".to_string(),
                    at: "14:04".to_string(),
                },
                card(
                    "d1",
                    CardKind::DangerousTool,
                    CardState::Pending,
                    "kubectl delete secret api-key -n stg",
                    "为什么：轮换需先删旧 secret；已备份到 /tmp/bk",
                ),
                card(
                    "d2",
                    CardKind::ProposedWatch,
                    CardState::Pending,
                    "prod token 有效期 < 7 天",
                    "依据：你说过“prod 先别动”",
                ),
            ],
            auto: vec![],
            agenda: vec![
                AgendaItem {
                    id: "g1".to_string(),
                    n: "①".to_string(),
                    title: "备份 staging secret".to_string(),
                    session: "s2".to_string(),
                    state: AgendaState::Done,
                    dep: String::new(),
                    dep_met: false,
                    progress: Some(1.0),
                    priority: 0,
                },
                AgendaItem {
                    id: "g2".to_string(),
                    n: "②".to_string(),
                    title: "轮换 staging token".to_string(),
                    session: "s2".to_string(),
                    state: AgendaState::Run,
                    dep: "①".to_string(),
                    dep_met: true,
                    progress: None,
                    priority: 0,
                },
                AgendaItem {
                    id: "g3".to_string(),
                    n: "③".to_string(),
                    title: "验证服务健康".to_string(),
                    session: String::new(),
                    state: AgendaState::Wait,
                    dep: "②".to_string(),
                    dep_met: false,
                    progress: None,
                    priority: 0,
                },
                AgendaItem {
                    id: "g4".to_string(),
                    n: "④".to_string(),
                    title: "更新 CHANGELOG".to_string(),
                    session: "s1".to_string(),
                    state: AgendaState::Wait,
                    dep: "s1 结果卡".to_string(),
                    dep_met: false,
                    progress: None,
                    priority: 0,
                },
            ],
            agenda_hidden: 0,
            sessions: vec![
                SessionRow {
                    id: "s1".to_string(),
                    backend: "aish".to_string(),
                    task: "④ changelog".to_string(),
                    state: SessionState::Running,
                    ctx_percent: 0.41,
                    tools: vec![
                        ToolCallRow {
                            name: "read_file".to_string(),
                            ok: Some(true),
                            at: "14:05".to_string(),
                        },
                        ToolCallRow {
                            name: "grep".to_string(),
                            ok: Some(true),
                            at: "14:05".to_string(),
                        },
                        ToolCallRow {
                            name: "edit_file".to_string(),
                            ok: None,
                            at: "14:05".to_string(),
                        },
                    ],
                    tool: "edit_file".to_string(),
                    idle: String::new(),
                },
                SessionRow {
                    id: "s2".to_string(),
                    backend: "aish".to_string(),
                    task: "② rotate".to_string(),
                    state: SessionState::Waiting,
                    ctx_percent: 0.12,
                    tools: Vec::new(),
                    tool: String::new(),
                    idle: String::new(),
                },
                SessionRow {
                    id: "s3".to_string(),
                    backend: "aish".to_string(),
                    task: "—".to_string(),
                    state: SessionState::Idle,
                    ctx_percent: 0.0,
                    tools: Vec::new(),
                    tool: String::new(),
                    idle: "4m".to_string(),
                },
            ],
            watch: vec![
                WatchRow {
                    id: "w1".to_string(),
                    name: "disk /".to_string(),
                    value: "71%".to_string(),
                    history: vec![40.0, 45.0, 48.0, 55.0, 58.0, 62.0, 66.0, 71.0],
                    bad: false,
                    note: String::new(),
                    at: "13:59".to_string(),
                },
                WatchRow {
                    id: "w2".to_string(),
                    name: "load 1m".to_string(),
                    value: "0.8".to_string(),
                    history: vec![0.6, 0.4, 0.9, 0.7, 0.5, 0.7, 0.6, 0.8],
                    bad: false,
                    note: String::new(),
                    at: "14:05".to_string(),
                },
                WatchRow {
                    id: "w3".to_string(),
                    name: "mem free".to_string(),
                    value: "34%".to_string(),
                    history: vec![36.0, 36.0, 34.0, 34.0, 36.0, 36.0, 34.0, 34.0],
                    bad: false,
                    note: String::new(),
                    at: "14:05".to_string(),
                },
                WatchRow {
                    id: "w4".to_string(),
                    name: "units failed".to_string(),
                    value: "1".to_string(),
                    history: vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
                    bad: true,
                    note: "nginx.service →已排入议程".to_string(),
                    at: "14:05".to_string(),
                },
                WatchRow {
                    id: "w5".to_string(),
                    name: "cmd fail".to_string(),
                    value: "8%".to_string(),
                    history: vec![2.0, 3.0, 6.0, 2.0, 2.0, 1.0, 12.0, 8.0],
                    bad: false,
                    note: String::new(),
                    at: "14:04".to_string(),
                },
            ],
            proactive: Default::default(),
        });
        panel
    }

    fn decided() -> Panel {
        let mut panel = board();
        panel.snapshot.timeline.retain(|item| match item {
            TimelineItem::Card(card) => card.id != "d1",
            _ => true,
        });
        panel.snapshot.timeline.insert(
            3,
            card(
                "d1",
                CardKind::DangerousTool,
                CardState::Approved,
                "kubectl delete secret api-key -n stg",
                "为什么：轮换需先删旧 secret；已备份到 /tmp/bk",
            ),
        );
        panel.reanchor();
        panel
    }

    fn chat_focus() -> Panel {
        let mut panel = board();
        panel.focus_chat();
        panel
    }

    /// A CHAT timeline long enough to scroll in a 30-row frame, with the
    /// newest line at the bottom.
    ///
    /// The timeline is messages only: a pending card would pin the window to
    /// itself on entry, and these fixtures need a window that follows the end.
    fn long_chat() -> Panel {
        let mut panel = board();
        panel.snapshot.timeline = (0..40)
            .map(|index| TimelineItem::Message {
                who: Who::Sup,
                text: format!("line {index} of a conversation longer than the pane"),
                at: "14:05".to_string(),
            })
            .collect();
        panel.card_sel = None;
        panel.focus_chat();
        let max = layout(&panel, 120, 30).chat.max_scroll;
        assert!(max > 0, "the fixture must exceed the CHAT viewport");
        panel
    }

    fn side_focus() -> Panel {
        let mut panel = board();
        panel.focus = Focus::Side;
        panel.side_sel = Some("w4".to_string());
        panel.set_side_items(side_items(&panel, 120, 30));
        panel
    }

    fn composer() -> Panel {
        let mut panel = board();
        panel.draft = "让 s3 去看下 nginx".to_string();
        panel.cursor = panel.char_len();
        panel
    }

    fn detail_overlay() -> Panel {
        let mut panel = board();
        panel.detail = Some(Detail::new(
            "审批详情",
            vec![
                ("会话".to_string(), "s2".to_string(), false),
                (
                    "动作".to_string(),
                    "kubectl delete secret api-key -n stg".to_string(),
                    false,
                ),
                ("风险".to_string(), "HIGH".to_string(), false),
                (
                    "理由".to_string(),
                    "为什么：轮换需先删旧 secret；已备份到 /tmp/bk".to_string(),
                    true,
                ),
            ],
        ));
        panel
    }

    fn watch_bad() -> Panel {
        let mut panel = board();
        // The fourth watch row is out of range and carries the supervisor's
        // note; keep only it plus a healthy neighbour so the row is provably
        // the breached one.
        panel.snapshot.watch.truncate(2);
        panel.snapshot.watch.push(WatchRow {
            id: "w4".to_string(),
            name: "units failed".to_string(),
            value: "1".to_string(),
            history: vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
            bad: true,
            note: "nginx.service →已排入议程".to_string(),
            at: "14:05".to_string(),
        });
        panel
    }

    const BOARD_140X40: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%                              claude›aish›exec  14:05",
    "┌ CHAT 2 ─────────────────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ──────────────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动                        14:04││ 还没有定时任务 · /schedule 添加                             │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康                 14:04││                                                             │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38             14:04││                                                             │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg                      ││                                                             │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk                       ││                                                             │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                                ││                                                             │",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                                   ││                                                             │",
    "│      ▌依据：你说过“prod 先别动”                                           │├ AGENDA ─────────────────────────────────────────────────────┤",
    "│      ▌y 启用监视 n 忽略                                                   ││ ✓ ① 备份 staging secret                      s2        done │",
    "│                                                                           ││ ▶ ② 轮换 staging token  ╰→ ①                 s2   ━━━╌╌╌╌╌  │",
    "│                                                                           ││ ○ ③ 验证服务健康  ← ②                                       │",
    "│                                                                           ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡              s1             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           │├ SESSIONS 3/4 ───────────────────────────────────1 待你处理 ─┤",
    "│                                                                           ││ s1 aish  ④ changelog  ⣾ edit_file               ▕██▁▁▏ 41%  │",
    "│                                                                           ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋                      │",
    "│                                                                           ││ s2 aish  ② rotate     ◆ 等审批                  ▕▁▁▁▁▏ 12%  │",
    "│                                                                           ││ s3 aish  —            idle 4m                   ▕▁▁▁▁▏  0%  │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           ││                                                             │",
    "│                                                                           │├ WATCH 5 ────────────────────────────────────────────────────┤",
    "│                                                                           ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok                   13:59 │",
    "│                                                                           ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok                   14:05 │",
    "│                                                                           ││ ● mem free        34%  ██▁▁██▁▁  ok                   14:05 │",
    "│                                                                           ││ ▲ units failed      1  nginx.service →已排入议程 bad  14:05 │",
    "│                                                                           ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok                   14:04 │",
    "└───────────────────────────────────────────────────────────────────────────┘└─────────────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                                      Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const BOARD_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const BOARD_100X24: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12       claude›aish›exec  14:05",
    "┌ CHAT 2 ───────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动  14:04││ 还没有定时任务 · /schedule 添加           │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③    14:04││                                           │",
    "│       验证健康                                      ││                                           │",
    "│ sup   ✓ s1 refactor parser 完成：改 4          14:04│├ AGENDA ───────────────────────────────────┤",
    "│       个文件，测试 38/38                            ││ ✓ ① 备份 staging secret    s2        done │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg││ ▶ ② 轮换 staging token  ╰→…s2   ━━━╌╌╌╌╌  │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk ││ … 2 more                                  │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                          │├ SESSIONS 3/4 ─────────────────1 待你处理 ─┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天             ││ s1 aish  ④ changelog  ⣾ edit… ▕██▁▁▏ 41%  │",
    "│      ▌依据：你说过“prod 先别动”                     ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋    │",
    "│      ▌y 启用监视 n 忽略                             ││ s2 aish  ② rotate     ◆ 等审… ▕▁▁▁▁▏ 12%  │",
    "│                                                     ││ s3 aish  —            idle 4m ▕▁▁▁▁▏  0%  │",
    "│                                                     ││                                           │",
    "│                                                     │├ WATCH 5 ──────────────────────────────────┤",
    "│                                                     ││ ● disk /          71%   ok          13:59 │",
    "│                                                     ││ ● load 1m         0.8   ok          14:05 │",
    "│                                                     ││ ● mem free        34%   ok          14:05 │",
    "│                                                     ││ ▲ units failed      1  nginx.… bad  14:05 │",
    "│                                                     ││ ● cmd fail         8%   ok          14:04 │",
    "└─────────────────────────────────────────────────────┘└───────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助              Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const BOARD_79X30: &[&str] = &[
        "aish supervisor needs 80×24",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
    ];
    const DECIDED_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲1 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 1 ──────────────────────────────────────◇ 要不要启用监控 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup  ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌✓ 已批准 · 14:05                                         │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup❯ ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const CHAT_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ─────────────────────────────────────⣾ 正在规划下一步… ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ↑↓ 滚动 [ ] 审批卡 y 批准 n 拒绝 ⏎ 详情 End/G 回底 Tab → 右栏 Esc         Ctrl+P 主动助手  ^S Hub  [CHAT]  Ctrl+C 退出",
];
    const SIDE_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││❯▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ↑↓ 条目  PgUp/Dn 换段  x 停/取消定时  d 删会话  ⏎ 详情  Tab → 输入        Ctrl+P 主动助手  ^S Hub  [SIDE]  Ctrl+C 退出",
];
    const COMPOSER_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 5 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯ 让 s3 去看下 nginx",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const DETAIL_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮╭─ 审批详情 ───────────────────────────────────────────────────────────────────────╮                 │",
    "│      ▌y 批准 n  │                                                                                  │─────────────────┤",
    "│ sup  ▌◇ watch? p│  会话         s2                                                                 │  s2        done │",
    "│      ▌依据：你说│  动作         kubectl delete secret api-key -n stg                               │  s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视│  风险         HIGH                                                               │                 │",
    "│                 │  理由         为什么：轮换需先删旧 secret；已备份到 /tmp/bk                      │  s1             │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │─────1 待你处理 ─┤",
    "│                 │                                                                                  │     ▕██▁▁▏ 41%  │",
    "│                 │                                                                                  │le ⠋             │",
    "│                 │                                                                                  │     ▕▁▁▁▁▏ 12%  │",
    "│                 │                                                                                  │     ▕▁▁▁▁▏  0%  │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │                 │",
    "│                 │                                                                                  │─────────────────┤",
    "│                 │  Esc 关闭                                                                        │k          13:59 │",
    "│                 ╰──────────────────────────────────────────────────────────────────────────────────╯k          14:05 │",
    "│                                                                ││ ● mem free        34%  ██▁▁██▁▁  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "│                                                                ││ ● cmd fail         8%  ▂▂▄▂▂▁█▅  ok          14:04 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];
    const WATCH_120X30: &[&str] = &[
    " ◆ aish supervisor  ⣾ planning    sessions 3/4  ▲2 needs you  auto 12  ctx ▕█▁▁▁▁▁▏18%          claude›aish›exec  14:05",
    "┌ CHAT 2 ──────────────────────────────────────────▲ 有待你审批 ─┐┌ AUTO · 0 定时 · 12 已自动批准 ─────────────────────┐",
    "│ you   把 staging 的 token 轮换了，prod 先别动             14:04││ 还没有定时任务 · /schedule 添加                    │",
    "│ sup   拆成 3 步派给 s2：① 备份 → ② 轮换 → ③ 验证健康      14:04││                                                    │",
    "│ sup   ✓ s1 refactor parser 完成：改 4 个文件，测试 38/38  14:04││                                                    │",
    "│ sup❯ ▌◆ s2 HIGH kubectl delete secret api-key -n stg           ││                                                    │",
    "│      ▌为什么：轮换需先删旧 secret；已备份到 /tmp/bk            ││                                                    │",
    "│      ▌y 批准 n 拒绝 ⏎ 详情                                     │├ AGENDA ────────────────────────────────────────────┤",
    "│ sup  ▌◇ watch? prod token 有效期 < 7 天                        ││ ✓ ① 备份 staging secret             s2        done │",
    "│      ▌依据：你说过“prod 先别动”                                ││ ▶ ② 轮换 staging token  ╰→ ①        s2   ━━━╌╌╌╌╌  │",
    "│      ▌y 启用监视 n 忽略                                        ││ ○ ③ 验证服务健康  ← ②                              │",
    "│                                                                ││ ○ ④ 更新 CHANGELOG  ← s1 结果卡     s1             │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ SESSIONS 3/4 ──────────────────────────1 待你处理 ─┤",
    "│                                                                ││ s1 aish  ④ changelog  ⣾ edit_file      ▕██▁▁▏ 41%  │",
    "│                                                                ││   ╰ read_file ✓ · grep ✓ · edit_file ⠋             │",
    "│                                                                ││ s2 aish  ② rotate     ◆ 等审批         ▕▁▁▁▁▏ 12%  │",
    "│                                                                ││ s3 aish  —            idle 4m          ▕▁▁▁▁▏  0%  │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                ││                                                    │",
    "│                                                                │├ WATCH 3 ───────────────────────────────────────────┤",
    "│                                                                ││ ● disk /          71%  ▁▂▃▄▅▆▇█  ok          13:59 │",
    "│                                                                ││ ● load 1m         0.8  ▄▁█▅▂▅▄▇  ok          14:05 │",
    "│                                                                ││ ▲ units failed      1  nginx.service →… bad  14:05 │",
    "└────────────────────────────────────────────────────────────────┘└────────────────────────────────────────────────────┘",
    " ❯",
    " ⏎ 发给 supervisor   Tab → CHAT   ? 帮助                                  Ctrl+P 主动助手  ^S Hub  [INPUT]  Ctrl+C 退出",
];

    /// Compare one frame against its golden rows, reporting the first row that
    /// differs so a failure names the row instead of dumping the screen.
    fn assert_frame(name: &str, panel: &Panel, width: u16, height: u16, expected: &[&str]) {
        let got = render(panel, width, height);
        let dump: String = got
            .iter()
            .map(|row| {
                format!(
                    "\n    \"{}\",",
                    row.replace('\\', "\\\\").replace('"', "\\\"")
                )
            })
            .collect();
        assert_eq!(
            got.len(),
            expected.len(),
            "{name}: expected {} rows, got {}{dump}",
            expected.len(),
            got.len()
        );
        for (index, (want, have)) in expected.iter().zip(got.iter()).enumerate() {
            assert_eq!(want, have, "{name}: row {index} differs.{dump}");
        }
    }

    #[test]
    fn an_idle_supervisor_draws_one_state_glyph() {
        // The glyph is painted separately from the label, so the idle label must
        // not carry its own: two dots read as two supervisors.
        let mut panel = board();
        let mut header = panel.snapshot.header.clone();
        header.phase = Phase::Idle;
        header.needs_you = 0;
        panel.snapshot.header = header;
        panel
            .snapshot
            .timeline
            .retain(|item| !matches!(item, TimelineItem::Card(_)));
        let row = &render(&panel, 120, 30)[0];
        assert!(row.contains("● idle"), "row: {row}");
        assert!(!row.contains("● ●"), "the idle dot was drawn twice: {row}");
    }

    #[test]
    fn board_140x40_golden() {
        assert_frame("board 140x40", &board(), 140, 40, BOARD_140X40);
    }

    #[test]
    fn board_120x30_golden() {
        assert_frame("board 120x30", &board(), 120, 30, BOARD_120X30);
    }

    #[test]
    fn board_100x24_golden() {
        assert_frame("board 100x24", &board(), 100, 24, BOARD_100X24);
    }

    #[test]
    fn board_below_minimum_falls_back() {
        assert_frame("board 79x30", &board(), 79, 30, BOARD_79X30);
        // The fallback is one line; everything below it is blank.
        assert_eq!(BOARD_79X30[0], TOO_SMALL);
        assert!(BOARD_79X30[1..].iter().all(|row| row.is_empty()));
        let short = render(&board(), 80, 23);
        assert_eq!(short[0], TOO_SMALL);
        assert!(short[1..].iter().all(|row| row.is_empty()));
    }

    #[test]
    fn board_80x24_renders_without_fallback() {
        let rows = render(&board(), 80, 24);
        let text = rows.join("\n");
        assert!(!text.contains(TOO_SMALL), "{text}");
        assert!(
            rows[0].contains("aish supervisor"),
            "the header fits: {text}"
        );
        for expected in ["CHAT", "AUTO", "AGENDA", "SESSIONS", "WATCH"] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(
            text.contains(&aish_i18n::t("shell.board.hint_input_narrow")),
            "the compact input hint is drawn without truncation: {text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.hub_chord")),
            "the hub chord stays visible: {text}"
        );
    }

    #[test]
    fn every_pane_hint_fits_at_80x24_in_every_locale() {
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            for (focus, key) in [
                (Focus::Input, "shell.board.hint_input_narrow"),
                (Focus::Chat, "shell.board.hint_chat_narrow"),
                (Focus::Side, "shell.board.hint_side_narrow"),
            ] {
                let mut panel = board();
                panel.focus = focus;
                let rows = render(&panel, 80, 24);
                let hint = aish_i18n::t(key);
                let drawn = rows.last().expect("a hint row");
                assert!(
                    drawn.contains(&hint),
                    "{locale} {key} was clipped: {hint:?} not in {drawn:?}"
                );
            }
        }
        aish_i18n::set_locale("zh-CN");
    }

    #[test]
    fn a_decided_card_keeps_its_place() {
        assert_frame("decided 120x30", &decided(), 120, 30, DECIDED_120X30);
    }

    #[test]
    fn chat_focus_drops_the_title_hint() {
        assert_frame("chat 120x30", &chat_focus(), 120, 30, CHAT_120X30);
    }

    #[test]
    fn side_focus_selects_the_breached_watch_row() {
        assert_frame("side 120x30", &side_focus(), 120, 30, SIDE_120X30);
    }

    #[test]
    fn the_composer_draws_the_draft_with_a_cursor() {
        assert_frame("composer 120x30", &composer(), 120, 30, COMPOSER_120X30);
    }

    #[test]
    fn the_detail_overlay_covers_the_body() {
        assert_frame("detail 120x30", &detail_overlay(), 120, 30, DETAIL_120X30);
    }

    #[test]
    fn a_breached_watch_row_shows_the_action_taken() {
        assert_frame("watch 120x30", &watch_bad(), 120, 30, WATCH_120X30);
    }

    /// A scheduled task is future work, not a verdict: the row must say what
    /// will run, how often, and how soon, and must not borrow the ✓/✗ glyphs.
    #[test]
    fn a_scheduled_task_reads_as_future_work() {
        let mut panel = board();
        panel.snapshot.auto = vec![
            AutoRow::Heading(AutoHeading::Schedule),
            AutoRow::Schedule(ScheduleRow {
                id: "tm-1".to_string(),
                task: "check the CI".to_string(),
                kind: ScheduleKind::Goal,
                period: "30m".to_string(),
                due_in: 90,
                session: "s2".to_string(),

                once: false,
            }),
            AutoRow::Schedule(ScheduleRow {
                id: "tm-2".to_string(),
                task: "cargo test".to_string(),
                kind: ScheduleKind::Command,
                period: "2h".to_string(),
                due_in: 0,
                session: String::new(),

                once: false,
            }),
        ];
        let rows = render(&panel, 120, 30);
        let side: Vec<&String> = rows
            .iter()
            .filter(|row| row.contains("◷") || row.contains("SCHEDULE"))
            .collect();
        assert!(
            side.iter().any(|row| row.contains("SCHEDULE")),
            "the schedule heading is missing: {side:?}"
        );
        assert!(
            side.iter().any(|row| row.contains("goal")
                && row.contains("every 30m")
                && row.contains("in 1m")),
            "the goal row must name its kind, period and countdown: {side:?}"
        );
        assert!(
            side.iter()
                .any(|row| row.contains("cmd") && row.contains("every 2h") && row.contains("due")),
            "a due command row says `due`, not `0s`: {side:?}"
        );
        // A timer has decided nothing, so it never wears a verdict glyph. Only
        // the SIDE pane is checked: CHAT's own `✓` lines share the frame, and
        // the split is where the two panes meet.
        let side_x = 120 * 55 / 100;
        for row in &side {
            if !row.contains('◷') {
                continue;
            }
            let pane: String = row.chars().skip(side_x as usize).collect();
            assert!(
                !pane.contains('✓'),
                "a timer must not read as approved: {row}"
            );
            assert!(
                !pane.contains('✗'),
                "a timer must not read as denied: {row}"
            );
        }
    }

    /// An empty column explains itself instead of reading as "still loading".
    #[test]
    fn an_empty_auto_column_says_so() {
        let mut panel = board();
        panel.snapshot.auto.clear();
        let rows = render(&panel, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("还没有定时任务")),
            "an empty AUTO column must explain what would fill it"
        );
    }

    #[test]
    fn only_the_focused_pane_uses_the_accent_border() {
        let palette = Palette::default();
        let mut screen = Screen::new(120, 30);
        draw_with(&board(), &palette, &mut screen, true);
        // CHAT's top-left corner and SIDE's top-left corner.
        let chat = screen.cell(0, 1).unwrap().fg;
        let side = screen.cell(split_of(120), 1).unwrap().fg;
        assert_eq!(chat, Some(palette.chrome), "CHAT is not focused");
        assert_eq!(side, Some(palette.chrome), "SIDE is not focused");

        let mut chat_focused = Screen::new(120, 30);
        draw_with(&chat_focus(), &palette, &mut chat_focused, true);
        assert_eq!(
            chat_focused.cell(0, 1).unwrap().fg,
            Some(palette.accent),
            "the focused CHAT border must be Accent"
        );

        let mut side_focused = Screen::new(120, 30);
        draw_with(&side_focus(), &palette, &mut side_focused, true);
        assert_eq!(
            side_focused.cell(split_of(120), 1).unwrap().fg,
            Some(palette.accent),
            "the focused SIDE border must be Accent"
        );
    }

    /// The title bar and the SESSIONS rule must count sessions the same way.
    ///
    /// They did not: the header read `header.sessions_live` while the rule
    /// counted `state.active()` on the spot, so the golden board showed
    /// `sessions 3/4` on the top row and `SESSIONS 2/4` below it.
    #[test]
    fn the_header_and_the_sessions_rule_agree() {
        let rows = render(&board(), 120, 30);
        let header = &rows[0];
        let rule = rows
            .iter()
            .find(|row| row.contains("SESSIONS "))
            .expect("a SESSIONS rule");
        let header_count = header
            .split("sessions ")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .expect("the header's session count");
        assert!(
            rule.contains(&format!("SESSIONS {header_count}/")),
            "the header says {header_count} but the rule says {rule:?}"
        );
    }

    /// `AUTO` must not claim a number the column contradicts.
    ///
    /// `auto_total` counts approvals the supervisor granted on its own; the
    /// column lists scheduled work. With no timers the pane read `AUTO 12` above
    /// the text "还没有定时任务。".
    #[test]
    fn the_auto_title_names_both_of_its_numbers() {
        let rows = render(&board(), 120, 30);
        let title = rows
            .iter()
            .find(|row| row.contains("AUTO"))
            .expect("an AUTO title");
        assert!(title.contains("0 定时"), "no timers registered: {title:?}");
        assert!(
            title.contains("12 已自动批准"),
            "the automatic approvals are named separately: {title:?}"
        );
    }

    /// A breached WATCH row keeps its verdict and its time.
    ///
    /// The note used to take the rest of the row and return, dropping `bad` and
    /// `HH:MM` on exactly the row that most needs them: a breach with no time
    /// cannot be correlated with anything.
    #[test]
    fn a_breached_watch_row_keeps_its_verdict_and_time() {
        let rows = render(&watch_bad(), 120, 30);
        let row = rows
            .iter()
            .find(|row| row.contains("units failed"))
            .expect("the breached row");
        assert!(
            row.contains("bad"),
            "the verdict survives the note: {row:?}"
        );
        assert!(
            row.contains("14:05"),
            "the sample time survives the note: {row:?}"
        );
        assert!(
            row.contains("nginx"),
            "the note is still there, clipped: {row:?}"
        );
    }

    /// A CHAT message carries its arrival time.
    ///
    /// Only the approval cards used to, so a timeline could not be read against
    /// a log or a screenshot.
    #[test]
    fn a_chat_message_carries_its_time() {
        let rows = render(&board(), 120, 30);
        let row = rows
            .iter()
            .find(|row| row.contains("把 staging 的 token 轮换了"))
            .expect("the first message");
        assert!(row.contains("14:04"), "the message is timed: {row:?}");
    }

    /// A draft longer than the row scrolls instead of being cut off.
    ///
    /// `Screen::put` drops what does not fit, so a long message used to end
    /// mid-word with the cursor invisible.
    #[test]
    fn a_long_draft_scrolls_rather_than_being_cut() {
        let mut panel = board();
        let long: String = "x".repeat(200);
        for ch in long.chars() {
            panel.insert_char(ch);
        }
        let rows = render(&panel, 120, 30);
        let input = &rows[rows.len() - 2];
        // The cursor is at the end, so the row must show the tail, not the head.
        assert!(
            input.contains("xxxx"),
            "the visible part is the draft: {input:?}"
        );
        assert!(
            input.trim_end().ends_with('x') || input.contains("xxxxx"),
            "the tail of the draft must be visible: {input:?}"
        );
        // And nothing was written past the right edge.
        assert!(
            visible_width(input) <= 120,
            "the row stays inside the grid: {} cells",
            visible_width(input)
        );
    }

    /// Hidden tool calls are counted, not silently dropped.
    #[test]
    fn hidden_tool_calls_are_counted() {
        let mut panel = board();
        let session = panel
            .snapshot
            .sessions
            .iter_mut()
            .find(|row| row.id == "s1")
            .expect("s1");
        for index in 0..3 {
            session.tools.push(crate::state::ToolCallRow {
                name: format!("extra_{index}"),
                ok: Some(true),
                at: "14:05".to_string(),
            });
        }
        let rows = render(&panel, 120, 30);
        // Only the newest three calls are drawn, so the row shows the `extra_*`
        // ones and must count the three that fell off the front.
        let row = rows
            .iter()
            .find(|row| row.contains("extra_"))
            .expect("the tool row");
        assert!(
            row.contains("+3"),
            "the three hidden calls are counted: {row:?}"
        );
    }

    #[test]
    fn the_hint_row_names_the_focus() {
        for (focus, tag) in [
            (Focus::Input, "[INPUT]"),
            (Focus::Chat, "[CHAT]"),
            (Focus::Side, "[SIDE]"),
        ] {
            let mut panel = board();
            panel.focus = focus;
            let rows = render(&panel, 120, 30);
            let hints = rows.last().expect("a hint row");
            assert!(hints.contains(tag), "{tag} missing from {hints:?}");
            assert!(hints.contains("Ctrl+C 退出"));
        }
    }

    /// The hub chord must appear in every pane's hint row.
    ///
    /// `^S`/`Alt+A` opens the Agent Hub from any pane, but it was in no hint and
    /// no help line, so it was only usable by someone who already knew it.
    #[test]
    fn the_hint_row_names_the_hub_chord_in_every_pane() {
        for focus in [Focus::Input, Focus::Chat, Focus::Side] {
            let mut panel = board();
            panel.focus = focus;
            let rows = render(&panel, 120, 30);
            let hints = rows.last().expect("a hint row");
            assert!(hints.contains("^S Hub"), "{focus:?} hint: {hints:?}");
        }
    }

    /// An armed unschedule must name itself on the hint row.
    ///
    /// It was the one confirmation the hint row never showed, and its window
    /// never closed — so nothing on screen said an `x` was armed, and a stray
    /// `x` minutes later cancelled the timer.
    #[test]
    fn the_hint_row_names_the_armed_unschedule() {
        let mut panel = board();
        panel.focus = Focus::Side;
        panel.confirm_unschedule = Some("tm-1".to_string());
        let rows = render(&panel, 120, 30);
        let hints = rows.last().expect("a hint row");
        assert!(hints.contains("取消定时任务 tm-1"), "{hints:?}");
        assert!(hints.contains("x 确认"), "{hints:?}");
        assert!(hints.contains("Esc 取消"), "{hints:?}");
    }

    /// The selection must survive `NO_COLOR`.
    ///
    /// The selection used to be a background colour alone, and `on()` bolds
    /// every row that carries one — so with colour off a selected row and an
    /// unselected one were both bold and the cursor was invisible. The caret is
    /// a glyph, so it reads the same either way.
    #[test]
    fn the_selection_caret_survives_without_colour() {
        let mut panel = board();
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        for colour in [true, false] {
            let mut screen = Screen::new(120, 30);
            draw_with(&panel, &Palette::default(), &mut screen, colour);
            let rows = rows(&screen);
            let sessions = rows
                .iter()
                .find(|row| row.contains("s1 aish"))
                .unwrap_or_else(|| panic!("no s1 row in {rows:?}"));
            assert!(
                sessions.contains('❯'),
                "colour={colour}: the SIDE cursor is missing from {sessions:?}"
            );
        }
        // And the same for the selected CHAT card.
        let mut panel = board();
        panel.focus_chat();
        for colour in [true, false] {
            let mut screen = Screen::new(120, 30);
            draw_with(&panel, &Palette::default(), &mut screen, colour);
            let rows = rows(&screen);
            let card = rows
                .iter()
                .find(|row| row.contains("kubectl delete secret"))
                .unwrap_or_else(|| panic!("no card row in {rows:?}"));
            assert!(
                card.contains('❯'),
                "colour={colour}: the CHAT cursor is missing from {card:?}"
            );
        }
    }

    #[test]
    fn without_colour_the_frame_has_no_foregrounds() {
        let mut screen = Screen::new(120, 30);
        draw_with(&board(), &Palette::default(), &mut screen, false);
        for y in 0..screen.height() {
            for cell in screen.cells_row(y) {
                assert!(cell.fg.is_none(), "row {y} still paints a colour");
                assert!(cell.bg.is_none() || cell.bold);
            }
        }
    }

    /// The column the SIDE pane starts at, as the layout splits the width.
    fn split_of(width: u16) -> u16 {
        width * CHAT_SHARE / 100
    }

    #[test]
    fn wrap_never_loses_a_character() {
        // A word longer than the line used to be cut *with* an ellipsis, which
        // silently dropped the text after it. Every glyph must survive.
        let long = "abcdefghijklmnopqrstuvwxyz0123456789";
        let lines = wrap(long, 10);
        assert_eq!(lines.concat(), long, "wrapping dropped characters");
        assert!(lines.iter().all(|line| visible_width(line) <= 10));

        // CJK has no spaces at all, so it is the case that matters.
        let cjk = "把staging的token轮换了prod先别动";
        let lines = wrap(cjk, 8);
        assert_eq!(lines.concat(), cjk, "CJK wrapping dropped characters");
        assert!(lines.iter().all(|line| visible_width(line) <= 8));
    }

    #[test]
    fn wrap_keeps_explicit_newlines_as_breaks() {
        let lines = wrap("one\ntwo", 20);
        assert_eq!(lines, vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn a_scrolled_chat_reports_its_bound() {
        let mut panel = board();
        let view = |panel: &Panel| layout(panel, 120, 30).chat;
        let first = view(&panel);
        assert_eq!(
            first.max_scroll as usize,
            first
                .rows
                .len()
                .saturating_sub(usize::from(first.y1.saturating_sub(first.y0 + 1)))
        );
        panel.chat_scroll = u16::MAX;
        panel.free_scroll = true;
        let clamped = view(&panel);
        assert_eq!(clamped.scrolled, clamped.max_scroll, "scroll is clamped");
    }

    /// The off-bottom signal counts the rows the window really left behind, so
    /// it is exact rather than a guess, and it disappears at the bottom.
    #[test]
    fn the_navigation_signal_counts_the_real_offbottom_rows() {
        let mut panel = long_chat();
        let tail = |panel: &Panel| chat_tail(panel, &layout(panel, 120, 30).chat);
        assert!(
            !tail(&panel).text.contains('↓'),
            "a window at the newest row offers nothing to jump to: {:?}",
            tail(&panel).text
        );
        panel.chat_scroll = 5;
        panel.free_scroll = true;
        let geom = layout(&panel, 120, 30).chat;
        assert!(geom.scrolled > 0, "the fixture must actually scroll");
        let scrolled = chat_tail(&panel, &geom);
        assert_eq!(
            scrolled
                .segments
                .iter()
                .find(|segment| segment.kind == TailKind::Newer)
                .map(|segment| segment.text.clone()),
            Some(crate::text::chat_newer(Focus::Chat, geom.scrolled)),
            "{scrolled:?}"
        );
        assert!(
            scrolled
                .segments
                .iter()
                .find(|segment| segment.kind == TailKind::Newer)
                .is_some_and(|segment| segment.text.contains(&geom.scrolled.to_string())),
            "the count is the geometry's own, not a guess: {scrolled:?}"
        );
        // `End` returns; there is nothing newer, so the signal is gone.
        panel.follow_chat();
        assert!(
            !tail(&panel).text.contains('↓'),
            "returning to the bottom must drop the signal"
        );
    }

    /// The navigation signal names the key that actually works for the focus:
    /// `End` edits the draft in INPUT and does nothing in SIDE, so a tail that
    /// told everyone "End" would point at a dead key.
    #[test]
    fn the_navigation_signal_names_the_key_that_works_there() {
        let mut panel = long_chat();
        panel.chat_scroll = 3;
        panel.free_scroll = true;
        let signal = |focus: Focus| {
            let mut panel = panel.clone();
            panel.focus = focus;
            let tail = chat_tail(&panel, &layout(&panel, 120, 30).chat);
            tail.segments
                .iter()
                .find(|segment| segment.kind == TailKind::Newer)
                .map(|segment| segment.text.clone())
                .expect("a scrolled window always offers a way back")
        };
        assert!(signal(Focus::Chat).contains("End/G"));
        // INPUT's arrows scroll CHAT only while the draft is empty; `End` there
        // moves the draft cursor, so it is not named.
        let input = signal(Focus::Input);
        assert!(input.contains("↓/PgDn"), "{input:?}");
        assert!(
            !input.contains("End"),
            "INPUT's End edits the draft: {input:?}"
        );
        // SIDE has no scroll keys at all: the way back is to reach CHAT first.
        let side = signal(Focus::Side);
        assert!(side.contains("Shift+Tab"), "{side:?}");
        assert!(!side.contains("End"), "SIDE has no End: {side:?}");
    }

    /// A phase sentence or a key's feedback must not swallow the way back: the
    /// signal is appended, and the notice is cut to whatever room is left.
    #[test]
    fn a_phase_or_hint_never_hides_the_navigation_signal() {
        let mut panel = long_chat();
        panel.chat_scroll = 4;
        panel.free_scroll = true;
        // The board's snapshot is planning, so the phase notice is standing.
        let with_phase = chat_tail(&panel, &layout(&panel, 120, 30).chat);
        assert!(
            with_phase
                .segments
                .iter()
                .any(|segment| segment.kind == TailKind::Phase),
            "the phase sentence is still shown beside the signal: {with_phase:?}"
        );
        let nav = with_phase
            .segments
            .iter()
            .find(|segment| segment.kind == TailKind::Newer)
            .expect("the signal survives a phase sentence");
        assert_eq!(with_phase.text.trim_end(), {
            let phase = with_phase
                .segments
                .iter()
                .find(|segment| segment.kind == TailKind::Phase)
                .expect("phase");
            format!("{}  {}", phase.text, nav.text)
        });

        // Now a transient hint on top of a scrolled window.
        panel.say("已批准 s2 的 kubectl delete secret");
        let with_hint = chat_tail(&panel, &layout(&panel, 120, 30).chat);
        assert!(
            with_hint
                .segments
                .iter()
                .any(|segment| segment.kind == TailKind::Hint),
            "the key's feedback still lands: {with_hint:?}"
        );
        assert!(
            with_hint
                .segments
                .iter()
                .any(|segment| segment.kind == TailKind::Newer),
            "and the signal is still there: {with_hint:?}"
        );
    }

    /// At the narrowest pane the tail keeps the signal and gives up the notice,
    /// because the notice is status and the signal is the only way back.
    #[test]
    fn a_too_narrow_tail_keeps_the_way_back() {
        let mut panel = long_chat();
        panel.chat_scroll = 2;
        panel.free_scroll = true;
        let chat = ChatGeom {
            x0: 0,
            y0: 1,
            x1: 28,
            y1: 20,
            ..layout(&panel, 120, 30).chat
        };
        let tail = chat_tail(&panel, &chat);
        assert!(
            tail.segments
                .iter()
                .any(|segment| segment.kind == TailKind::Newer),
            "a cramped pane must still offer the way back: {tail:?}"
        );
        assert!(
            visible_width(&tail.text) + 4 < chat.x1 - chat.x0,
            "and the tail must still fit the frame: {:?}",
            tail.text
        );
    }

    /// A decided card still sits in the timeline, so the signal must count
    /// geometry rows, not unread events: after `End` it is simply gone.
    #[test]
    fn reaching_the_bottom_clears_the_signal_in_one_key() {
        let mut panel = long_chat();
        panel.chat_scroll = u16::MAX;
        panel.free_scroll = true;
        let before = chat_tail(&panel, &layout(&panel, 120, 30).chat);
        assert!(before.text.contains('↓'), "scrolled: {:?}", before.text);
        panel.follow_chat();
        let after = chat_tail(&panel, &layout(&panel, 120, 30).chat);
        assert!(
            !after
                .segments
                .iter()
                .any(|segment| segment.kind == TailKind::Newer),
            "one key back to the end clears it: {after:?}"
        );
    }

    /// A browsing window must not drift when the timeline appends: the row
    /// being read stays at the same screen row. The layout compensates by the
    /// growth, measured from the previous frame's row count.
    #[test]
    fn appending_a_line_does_not_move_the_row_being_read() {
        let mut panel = long_chat();
        panel.chat_scroll = 6;
        panel.free_scroll = true;
        let before = layout(&panel, 120, 30).chat;
        panel.sync_chat(&before.window());
        let top_before = before.start;
        let total_before = before.rows.len();

        // Two lines arrive at the end.
        for index in 0..2 {
            panel.snapshot.timeline.push(TimelineItem::Message {
                who: Who::Sup,
                text: format!("appended {index}"),
                at: "14:06".to_string(),
            });
        }
        let after = layout(&panel, 120, 30).chat;
        assert_eq!(
            after.rows.len(),
            total_before + 2,
            "the fixture must actually grow"
        );
        assert_eq!(
            after.start, top_before,
            "the top of the window must not move when lines are appended"
        );
        assert_eq!(
            after.scrolled,
            before.scrolled + 2,
            "the scroll absorbs the growth instead of the view"
        );
    }

    /// The shell's notice ring is capped, so appending one line also drops one
    /// from the front and the row count does not change. A count cannot see
    /// that; the anchor can, and it keeps the line being read still.
    #[test]
    fn a_capped_ring_does_not_drift_the_row_being_read() {
        let mut panel = long_chat();
        panel.chat_scroll = 6;
        panel.free_scroll = true;
        let before = layout(&panel, 120, 30).chat;
        panel.sync_chat(&before.window());
        let top_before = before.start;
        let anchored = before.rows[before.start].text.clone();
        let total_before = before.rows.len();

        // One line arrives at the end and one drops off the front: the total is
        // unchanged, exactly as the capped ring behaves.
        panel.snapshot.timeline.remove(0);
        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: "appended".to_string(),
            at: "14:06".to_string(),
        });
        let after = layout(&panel, 120, 30).chat;
        assert_eq!(after.rows.len(), total_before, "the count cannot see it");
        // The anchored row is still the first one painted: its index shifted
        // down by the row dropped in front of it, and so did the window, so the
        // line sits on the same screen row.
        assert_eq!(
            after.rows[after.start].text, anchored,
            "the anchored row must still be at the top of the window"
        );
        assert_eq!(
            after.start,
            top_before - 1,
            "the window follows the dropped row so the content does not move"
        );
    }

    /// Following the end is not browsing: an appended line keeps the window at
    /// the newest row rather than banking a scroll that freezes it.
    #[test]
    fn following_the_end_stays_at_the_newest_row() {
        let mut panel = long_chat();
        let before = layout(&panel, 120, 30).chat;
        assert_eq!(before.scrolled, 0, "the fixture follows the end");
        panel.sync_chat(&before.window());
        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: "appended".to_string(),
            at: "14:06".to_string(),
        });
        let after = layout(&panel, 120, 30).chat;
        assert_eq!(after.scrolled, 0, "the live end must stay pinned");
        assert!(
            after.start > before.start,
            "the newest row is still the last one painted"
        );
    }

    /// A card arriving must not move the window: only `[`/`]` and entering CHAT
    /// pin it. A browsing person keeps the row they are reading.
    #[test]
    fn a_card_arriving_does_not_move_a_browsing_window() {
        let mut panel = long_chat();
        // No pending card yet, so the arrival is the one that gets selected.
        panel
            .snapshot
            .timeline
            .retain(|item| !matches!(item, TimelineItem::Card(card) if card.state.pending()));
        panel.card_sel = None;
        panel.chat_scroll = 6;
        panel.free_scroll = true;
        panel.card_pin = false;
        let before = layout(&panel, 120, 30).chat;
        panel.sync_chat(&before.window());
        let top_before = before.start;

        // A pending card arrives and re-anchors the selection onto it.
        panel.snapshot.timeline.push(card(
            "new",
            CardKind::DangerousTool,
            CardState::Pending,
            "rm -rf /",
            "why",
        ));
        panel.reanchor_cards();
        assert_eq!(panel.card_sel.as_deref(), Some("new"));
        assert!(!panel.card_pin, "a card arriving must not pin the view");

        let after = layout(&panel, 120, 30).chat;
        assert_eq!(
            after.start, top_before,
            "the browsing window must not jump to the new card"
        );
    }

    /// `[`/`]` (and entering CHAT) pin the selection, so the card is brought
    /// into view even when it is above the fold.
    #[test]
    fn asking_for_a_card_scrolls_it_into_view() {
        let mut panel = long_chat();
        // A card at the very top, far above a window following the end.
        panel.snapshot.timeline.insert(
            0,
            card(
                "old",
                CardKind::DangerousTool,
                CardState::Pending,
                "kubectl delete secret",
                "why",
            ),
        );
        panel.card_sel = Some("old".to_string());
        panel.card_pin = true;
        let geom = layout(&panel, 120, 30).chat;
        assert!(geom.scrolled > 0, "the pinned card must scroll into view");
        let card_top = geom
            .rows
            .iter()
            .position(|row| row.card.as_deref() == Some("old"))
            .expect("the card is in the timeline");
        assert!(
            card_top >= geom.start && card_top < geom.start + geom.painted,
            "the pinned card must be inside the window"
        );
        assert!(
            !geom.card_hidden,
            "a card lined up with the window is visible"
        );
    }

    /// `y`/`n` must not decide a card that is off screen: the geometry reports
    /// it, and the state refuses the key on that report.
    #[test]
    fn an_off_screen_card_is_reported_hidden() {
        let mut panel = long_chat();
        panel.snapshot.timeline.insert(
            0,
            card(
                "old",
                CardKind::DangerousTool,
                CardState::Pending,
                "kubectl delete secret",
                "why",
            ),
        );
        panel.card_sel = Some("old".to_string());
        // Not pinned: the window follows the end, so the card at the top is off
        // screen.
        panel.card_pin = false;
        let geom = layout(&panel, 120, 30).chat;
        assert_eq!(geom.scrolled, 0, "the window follows the end");
        assert!(
            geom.card_hidden,
            "a card above the fold cannot be answered blind"
        );
    }

    /// A finished-but-unaccepted session must say "待验收", not "等审批": the
    /// two ask for different keys, and telling the person to approve a result
    /// nobody asked them to approve is exactly the confusion this row is for.
    #[test]
    fn a_review_row_does_not_read_as_an_approval_wait() {
        let mut panel = board();
        panel.snapshot.sessions = vec![
            SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "rotate token".to_string(),
                state: SessionState::Waiting,
                ctx_percent: 0.1,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s2".to_string(),
                backend: "aish".to_string(),
                task: "write the test".to_string(),
                state: SessionState::Review,
                ctx_percent: 0.2,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s3".to_string(),
                backend: "aish".to_string(),
                task: "pick a branch".to_string(),
                state: SessionState::Answer,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
        ];
        let rows = render(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(text.contains("◆ 待验收"), "the review row: {text}");
        // The label names the work the person is being asked to accept: the
        // bare word said only that somebody owed an acceptance.
        assert!(
            rows.iter()
                .any(|row| row.contains("◆ 待验收 · write the test")),
            "the review row names its work: {text}"
        );
        assert!(text.contains("◆ 等审批"), "the approval row: {text}");
        assert!(text.contains("◆ 等回答"), "the question row: {text}");
        // The labels are distinct on the frame itself, not only in the enum.
        let labels = [
            rows.iter().filter(|row| row.contains("待验收")).count(),
            rows.iter().filter(|row| row.contains("等审批")).count(),
            rows.iter().filter(|row| row.contains("等回答")).count(),
        ];
        assert!(labels.iter().all(|count| *count >= 1), "{text}");
    }

    /// At the 80-column floor the compact SIDE column must still show the
    /// whole state label. The task and meter used to squeeze the state column
    /// to four cells, leaving Waiting, Answer and Review all as `◆ …`, which
    /// made the three "a person is needed" states impossible to tell apart.
    #[test]
    fn session_state_labels_stay_readable_at_80x24() {
        let mut panel = board();
        panel.snapshot.watch.clear();
        panel.snapshot.sessions = vec![
            SessionRow {
                id: "s1".to_string(),
                backend: "aish-exec".to_string(),
                task: "rotate token".to_string(),
                state: SessionState::Waiting,
                ctx_percent: 0.1,
                tools: Vec::new(),
                tool: "kubectl delete secret".to_string(),
                idle: String::new(),
            },
            SessionRow {
                id: "s2".to_string(),
                backend: "aish".to_string(),
                task: "write the test".to_string(),
                state: SessionState::Review,
                ctx_percent: 0.2,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s3".to_string(),
                backend: "aish-exec".to_string(),
                task: "pick a branch".to_string(),
                state: SessionState::Answer,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: "which branch?".to_string(),
                idle: String::new(),
            },
        ];
        let rows = render(&panel, 80, 24);
        let text = rows.join("\n");
        for label in ["◆ 等审批", "◆ 待验收", "◆ 等回答"] {
            assert!(
                text.contains(label),
                "the full state label {label:?} must be visible at 80x24: {text}"
            );
        }
        assert!(
            !text.contains("◆ …"),
            "no state row may collapse to the glyph and an ellipsis: {text}"
        );
        let state_rows: Vec<&String> = rows
            .iter()
            .filter(|row| {
                row.contains("◆ 等审批") || row.contains("◆ 待验收") || row.contains("◆ 等回答")
            })
            .collect();
        assert_eq!(state_rows.len(), 3, "one distinct row per state: {text}");
    }

    /// A settled session is exactly one row: no tools and no running tool. If
    /// it took the two-row path its empty calls line would read as a session
    /// that is merely quiet.
    #[test]
    fn a_failed_session_is_one_row_and_says_so() {
        let mut panel = board();
        panel.snapshot.sessions = vec![
            SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "rotate token".to_string(),
                state: SessionState::Done,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s2".to_string(),
                backend: "aish".to_string(),
                task: "verify health".to_string(),
                state: SessionState::Failed,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
        ];
        let geom = layout(&panel, 120, 30);
        assert_eq!(geom.side.session_slots.len(), 2, "one row each");
        assert!(geom.side.session_slots.iter().all(|slot| slot.single));

        let rows = render(&panel, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("✓ done")),
            "a finished session must name itself: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("✗ failed")),
            "a failed session must name itself"
        );
        // The settled rows must not claim to be running: check only their own
        // rows, since the title bar legitimately shows a supervisor spinner.
        for slot in &geom.side.session_slots {
            assert!(
                !rows[usize::from(slot.row)].contains('⣾'),
                "settled row {} claims to be running",
                slot.row
            );
        }
    }

    #[test]
    fn every_session_is_reachable_even_when_the_pane_is_short() {
        // Six sessions with tool lists in a 24-row pane cannot all fit; the
        // cursor must still be able to select the last one and the pane must
        // show it rather than leaving it permanently below the fold.
        let mut panel = board();
        panel.snapshot.sessions = (1..=6)
            .map(|index| SessionRow {
                id: format!("s{index}"),
                backend: "aish".to_string(),
                task: format!("{index} work"),
                state: SessionState::Running,
                ctx_percent: 0.3,
                tools: vec![ToolCallRow {
                    name: "read_file".to_string(),
                    ok: None,
                    at: "14:05".to_string(),
                }],
                tool: "read_file".to_string(),
                idle: String::new(),
            })
            .collect();
        panel.set_side_items(side_items(&panel, 120, 24));
        assert_eq!(
            panel
                .side_items
                .iter()
                .filter(|item| item.section == Section::Sessions)
                .count(),
            6,
            "every session must be selectable, not only the ones that fit"
        );
        panel.side_sel = Some("s6".to_string());
        panel.side_anchor = Some(Section::Sessions);
        let geom = layout(&panel, 120, 24);
        assert!(
            geom.side.session_slots.iter().any(|slot| slot.index == 5),
            "the selected session must be drawn, not hidden below the fold"
        );
    }

    #[test]
    fn a_tall_detail_wraps_and_reports_more_rows() {
        let mut panel = board();
        // One value far wider than the overlay: it must wrap, and the footer
        // must say there is more to scroll to.
        panel.detail = Some(Detail::new(
            "审批详情",
            vec![(
                "动作".to_string(),
                "kubectl delete secret api-key -n staging --dry-run=server ".repeat(30),
                false,
            )],
        ));
        let rows = render(&panel, 120, 30);
        let body: Vec<&String> = rows.iter().filter(|row| row.contains("动作")).collect();
        assert_eq!(body.len(), 1, "the key is printed once, on its first line");
        let footer = rows
            .iter()
            .find(|row| row.contains("Esc 关闭"))
            .expect("a footer");
        assert!(
            footer.contains("还有"),
            "long content must announce scrolling: {footer:?}"
        );

        // Scrolled to the end, the last part of the value is visible.
        panel.detail_scroll = 60;
        let rows = render(&panel, 120, 30);
        assert!(
            rows.iter().any(|row| row.contains("dry-run=server")),
            "scrolling must reach the wrapped tail"
        );
    }

    // ── Agent Hub ───────────────────────────────────────────────────────────

    /// The hub over the board's three sessions, with the cursor on the second.
    fn hub_panel() -> Panel {
        let mut panel = board();
        let mut hub = crate::hub::Hub::open(&panel.snapshot, Some("s2"));
        hub.output = vec![
            "read src/parse.rs".to_string(),
            "grep pattern foo -> 3 matches".to_string(),
        ];
        hub.output_id = Some("s2".to_string());
        panel.hub = Some(hub);
        panel
    }

    #[test]
    fn the_hub_draws_the_roster_and_the_inspector_side_by_side() {
        let rows = render(&hub_panel(), 120, 30);
        let text = rows.join("\n");
        assert!(rows[0].contains("Agent Hub"), "{text}");
        assert!(rows[0].contains("3 agents"), "the summary: {text}");
        // Every agent is on the roster, with its lifecycle glyph.
        assert!(text.contains("▶ s1"), "running: {text}");
        assert!(text.contains("◆ s2"), "waiting: {text}");
        assert!(text.contains("○ s3"), "idle: {text}");
        // The inspector names the selected agent and its sections. The labels
        // are translated, so the assertion reads the same keys the painter does
        // instead of freezing one language into the test.
        for section in [
            "shell.board.sec_task",
            "shell.board.sec_current",
            "shell.board.sec_tools",
            "shell.board.sec_output",
            "shell.board.sec_actions",
        ] {
            let label = aish_i18n::t(section);
            assert!(text.contains(&label), "missing {section}: {text}");
        }
        assert!(text.contains("② rotate"), "the task: {text}");
        assert!(text.contains("◆ 等审批"), "the current state: {text}");
        assert!(text.contains("grep pattern foo"), "the output tail: {text}");
        // The two columns are divided, not merged.
        assert!(
            rows.iter()
                .any(|row| row.contains("│ Agent Hub") || row.contains("─┬")),
            "a divider: {text}"
        );
    }

    #[test]
    fn the_hub_marks_the_cursor_with_an_arrow() {
        let rows = render(&hub_panel(), 120, 30);
        let selected = rows
            .iter()
            .find(|row| row.contains("◆ s2"))
            .expect("the selected row");
        assert!(selected.contains("❯"), "the cursor: {selected:?}");
        let other = rows
            .iter()
            .find(|row| row.contains("▶ s1"))
            .expect("another row");
        assert!(!other.contains("❯"), "only one cursor: {other:?}");
    }

    #[test]
    fn the_hub_detail_screen_uses_the_whole_width() {
        let mut panel = hub_panel();
        panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Detail;
        let rows = render(&panel, 120, 30);
        let text = rows.join("\n");
        assert!(rows[0].contains("Agent Hub · s2"), "the title: {text}");
        assert!(
            text.contains(&aish_i18n::t("shell.board.sec_output")),
            "{text}"
        );
        assert!(text.contains("grep pattern foo"), "{text}");
        // No roster: the other agents are not on this screen.
        assert!(!text.contains("▶ s1"), "the detail is one agent: {text}");
        assert!(
            rows.iter()
                .any(|row| row.contains(&aish_i18n::t("shell.board.hub_hint_detail"))),
            "the way back: {text}"
        );
    }

    #[test]
    fn a_narrow_hub_draws_one_column_and_swaps_with_tab() {
        let mut panel = hub_panel();
        // 80 columns is below `SPLIT_MIN_WIDTH`: the roster alone.
        let rows = render(&panel, 80, 30);
        let text = rows.join("\n");
        assert!(text.contains("▶ s1"), "{text}");
        assert!(
            !text.contains(&aish_i18n::t("shell.board.sec_task")),
            "no inspector yet: {text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.hub_hint_narrow_roster")),
            "the swap hint: {text}"
        );

        panel.hub.as_mut().unwrap().narrow_detail = true;
        let rows = render(&panel, 80, 30);
        let text = rows.join("\n");
        assert!(
            text.contains(&aish_i18n::t("shell.board.sec_task")),
            "{text}"
        );
        assert!(!text.contains("▶ s1"), "the roster is hidden: {text}");
        assert!(
            text.contains(&aish_i18n::t("shell.board.hub_hint_narrow_detail")),
            "the swap hint: {text}"
        );
    }

    #[test]
    fn a_hub_below_the_minimum_only_says_so() {
        let panel = hub_panel();
        let rows = render(&panel, 39, 30);
        assert_eq!(rows[0], crate::hub::TOO_SMALL);
        assert!(rows[1..].iter().all(|row| row.is_empty()));
    }

    #[test]
    fn an_empty_hub_says_how_to_get_an_agent() {
        let mut panel = board();
        panel.snapshot.sessions.clear();
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, None));
        let rows = render(&panel, 120, 30);
        let text = rows.join("\n");
        assert!(
            text.contains(&aish_i18n::t("shell.board.no_agents_yet")),
            "{text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.no_agent_selected")),
            "{text}"
        );
    }

    #[test]
    fn the_hub_filter_is_visible_while_typing() {
        let mut panel = hub_panel();
        {
            let hub = panel.hub.as_mut().unwrap();
            hub.filtering = true;
            hub.filter = "rot".to_string();
        }
        let rows = render(&panel, 120, 30);
        let text = rows.join("\n");
        assert!(text.contains("/rot▏"), "the filter line: {text}");
        assert!(text.contains("filter: rot"), "and the summary: {text}");
        assert!(!text.contains("▶ s1"), "the filter narrowed it: {text}");
    }

    #[test]
    fn a_long_roster_windows_around_the_cursor() {
        let mut panel = board();
        panel.snapshot.sessions = (0..40)
            .map(|index| SessionRow {
                id: format!("s{index}"),
                backend: "aish".to_string(),
                task: format!("task {index}"),
                state: SessionState::Idle,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            })
            .collect();
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s20")));
        let rows = render(&panel, 120, 30);
        let text = rows.join("\n");
        assert!(text.contains("❯ ○ s20"), "the cursor is on screen: {text}");
        assert!(
            text.contains("more"),
            "and the hidden rows are counted: {text}"
        );
        assert!(!text.contains("s0 "), "the top is off screen: {text}");
    }

    #[test]
    fn the_hub_armed_action_replaces_the_hint_row() {
        let mut panel = hub_panel();
        panel.hub.as_mut().unwrap().confirm_stop = Some("s2".to_string());
        let rows = render(&panel, 120, 30);
        let last = rows.last().expect("a hint row");
        assert!(last.contains("停止 s2？"), "{last:?}");
        assert!(last.contains("Esc 取消"), "{last:?}");
    }

    use crate::hub::{Hub, HubScreen, RowKind};
    use aish_core::{BlockKind, OutputBlock};

    fn block(kind: BlockKind, text: &str) -> OutputBlock {
        OutputBlock {
            kind,
            text: text.to_string(),
            tool: String::new(),
            ok: None,
            at: 0,
            ..Default::default()
        }
    }

    fn tool_block(kind: BlockKind, tool: &str, text: &str, ok: Option<bool>) -> OutputBlock {
        OutputBlock {
            kind,
            text: text.to_string(),
            tool: tool.to_string(),
            ok,
            at: 0,
            ..Default::default()
        }
    }

    /// The mixed transcript from the acceptance criteria: ten thinking lines,
    /// a tool call, its result, markdown prose with a table, and a status line.
    fn mixed_blocks() -> Vec<OutputBlock> {
        let mut blocks: Vec<OutputBlock> = (0..10)
            .map(|i| {
                block(
                    BlockKind::Thinking,
                    &format!("considered option {i} and rejected it"),
                )
            })
            .collect();
        blocks.push(tool_block(
            BlockKind::ToolCall,
            "bash",
            "rotate --dry-run",
            None,
        ));
        blocks.push(tool_block(
            BlockKind::ToolResult,
            "bash",
            "line1\nline2\nline3\nline4\nline5",
            Some(true),
        ));
        blocks.push(block(
            BlockKind::Text,
            "## Plan\n\nDo the **safe** thing with `kubectl`.\n\n| step | status |\n|----|----|\n| backup | ok |\n",
        ));
        blocks.push(block(BlockKind::Status, "[worker] dispatch: aish (rotate)"));
        blocks
    }

    fn running_panel(blocks: Vec<OutputBlock>, output: Vec<String>) -> Panel {
        let mut panel = board();
        let mut hub = Hub::open(&panel.snapshot, Some("s1"));
        hub.output_id = Some("s1".to_string());
        hub.blocks = blocks;
        hub.output = output;
        hub.screen = HubScreen::Detail;
        panel.hub = Some(hub);
        // The first session is running, which the fast tick requires.
        panel
    }

    /// The screen rows of the drawn frame, with each cell's foreground.
    fn painted(panel: &Panel, width: u16, height: u16) -> (Vec<String>, Screen) {
        pin_locale();
        let palette = Palette::default();
        let mut screen = Screen::new(width, height);
        draw_with(panel, &palette, &mut screen, true);
        (rows(&screen), screen)
    }

    /// The screen row index of the first line containing `needle`.
    fn row_of(rows: &[String], needle: &str) -> Option<u16> {
        rows.iter()
            .position(|row| row.contains(needle))
            .map(|y| y as u16)
    }

    #[test]
    fn the_mixed_transcript_renders_with_tones() {
        // 100 columns is the narrowest split the hub draws, and the height is
        // tall enough for the whole transcript so one frame shows every layer.
        let panel = running_panel(mixed_blocks(), Vec::new());
        let (text_rows, screen) = painted(&panel, 100, 44);
        let text = text_rows.join("\n");
        let palette = Palette::default();

        // Thinking folds to one named line that counts what it hides. It used
        // to keep the last six source lines, which for a paragraph with no
        // newlines meant keeping all of it.
        assert!(
            text.contains(&aish_i18n::t("shell.board.output_thinking")),
            "the folded reasoning label: {text}"
        );
        assert!(
            !text.contains("considered option 0 and rejected it"),
            "the reasoning itself is folded: {text}"
        );

        // The card head is the PTY card's: `╭─ ❯ bash (command)`.
        assert!(text.contains("╭─ ❯ bash"), "{text}");
        assert!(
            text.contains("rotate --dry-run"),
            "the head carries the command in parentheses: {text}"
        );
        let tool_y = row_of(&text_rows, "❯ bash").expect("the tool row");
        let tool_x = text_rows[tool_y as usize].find("❯ bash").unwrap() as u16;
        assert_eq!(
            screen.cell(tool_x, tool_y).unwrap().fg,
            Some(palette.accent),
            "a tool call is Accent"
        );
        // The card closes with the completion row, in Ok for a call that
        // succeeded — the accent is for a call starting, not finishing.
        let end_y = row_of(&text_rows, "╰─ ✔ bash").expect("the completion row");
        let end_x = text_rows[end_y as usize].find("✔").unwrap() as u16;
        assert_eq!(
            screen.cell(end_x, end_y).unwrap().fg,
            Some(palette.ok),
            "a completed card's close is Ok"
        );

        let result_y = row_of(&text_rows, "line1").expect("a result row");
        let result_x = text_rows[result_y as usize].find("line1").unwrap() as u16;
        assert_eq!(
            screen.cell(result_x, result_y).unwrap().fg,
            Some(palette.ok),
            "a successful result is Ok"
        );
        assert!(text.contains("line2"), "the result head: {text}");
        assert!(!text.contains("line3"), "only two result lines: {text}");
        // The fold line is the PTY card's: rail, count, rule, then the key.
        assert!(
            text.contains("───") && text.contains(&aish_i18n::t("shell.board.output_hidden_lines")),
            "the hidden-line marker: {text}"
        );
        // The result rows hang off the mid rail, not flush with the gutter.
        assert!(
            text_rows[result_y as usize]
                .trim_start()
                .starts_with("│   "),
            "a result hangs off the rail: {:?}",
            text_rows[result_y as usize]
        );

        // The markdown prose and the status line are on the same frame: the
        // heading is bold, the table is drawn, each in its own tone.
        assert!(text.contains("Plan"), "the heading: {text}");
        assert!(text.contains('┌'), "the table border: {text}");
        assert!(text.contains("backup"), "the table body: {text}");
        let heading_y = row_of(&text_rows, "Plan").expect("the heading row");
        let heading_x = text_rows[heading_y as usize].find("Plan").unwrap() as u16;
        let cell = screen.cell(heading_x, heading_y).unwrap();
        assert_eq!(cell.fg, Some(palette.cyan), "a heading is Cyan");
        assert!(cell.bold, "a heading is bold");

        // The status line is dim.
        let status_y = row_of(&text_rows, "[worker] dispatch").expect("the status row");
        let status_x = text_rows[status_y as usize].find('[').unwrap() as u16;
        assert_eq!(
            screen.cell(status_x, status_y).unwrap().fg,
            Some(palette.dim),
            "a status line is Dim"
        );

        // A failed result is red.
        let mut failed = mixed_blocks();
        for block in &mut failed {
            if block.kind == BlockKind::ToolResult {
                block.ok = Some(false);
            }
        }
        let panel = running_panel(failed, Vec::new());
        let (failed_rows, failed_screen) = painted(&panel, 100, 44);
        let failed_y = row_of(&failed_rows, "line1").expect("a failed result row");
        let failed_x = failed_rows[failed_y as usize].find("line1").unwrap() as u16;
        assert_eq!(
            failed_screen.cell(failed_x, failed_y).unwrap().fg,
            Some(palette.error),
            "a failed result is Error"
        );
        // A failed card closes in Error with the failure icon.
        let failed_end_y = row_of(&failed_rows, "╰─ ✘ bash").expect("the failed close");
        let failed_end_x = failed_rows[failed_end_y as usize].find("✘").unwrap() as u16;
        assert_eq!(
            failed_screen.cell(failed_end_x, failed_end_y).unwrap().fg,
            Some(palette.error),
            "a failed card's close is Error"
        );
    }

    /// A roster row with nothing but an identity and a task.
    fn session(id: &str, backend: &str, task: &str) -> SessionRow {
        SessionRow {
            id: id.to_string(),
            backend: backend.to_string(),
            task: task.to_string(),
            state: SessionState::Idle,
            ctx_percent: 0.0,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        }
    }

    /// Every roster row's task starts at the same column.
    ///
    /// Ids and backends vary in length, so a task that starts wherever the
    /// previous field ended leaves no column to scan down: the roster has to be
    /// read one row at a time instead of by task.
    /// The dialog composer is drawn, on its own row, with the agent it addresses.
    ///
    /// The hub owns the whole screen and `draw_with` returns after painting it,
    /// so the console's input row never runs — a composer with nowhere to appear
    /// is a person typing into nothing.
    #[test]
    fn the_dialog_composer_is_drawn_on_its_own_row() {
        let mut panel = board();
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
        panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
        panel.open_converse("s2");
        for ch in "go on".chars() {
            panel.insert_char(ch);
        }
        let rows = render(&panel, 120, 30);
        let composer = rows
            .iter()
            .find(|row| row.contains("❯ s2"))
            .expect("the composer names the agent it addresses");
        assert!(
            composer.contains("go on"),
            "the words are there: {composer}"
        );
        // Its own row: the frame's bottom border is above it, not under it.
        let border = rows
            .iter()
            .rposition(|row| row.starts_with('└'))
            .expect("a bottom border");
        let at = rows.iter().position(|row| row.contains("❯ s2")).unwrap();
        assert!(at > border, "the composer sits below the frame: {rows:?}");
    }

    /// While composing, the hint row names the composer, not the scroll keys.
    ///
    /// The hub hint says `j/k scroll`, and in the composer those keys are
    /// characters. A hint that names keys which no longer work is worse than no
    /// hint.
    #[test]
    fn the_hint_row_describes_the_composer_not_the_scroll_keys() {
        let mut panel = board();
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
        panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
        panel.open_converse("s2");
        let rows = render(&panel, 120, 30);
        let hint = rows.last().expect("a hint row");
        assert!(
            hint.contains(&aish_i18n::t("shell.board.hub_hint_composing")),
            "the hint names the composer: {hint}"
        );
        assert!(
            !hint.contains("j/k scroll"),
            "the scroll keys are characters now: {hint}"
        );
    }

    /// A dialog with no composer keeps the hub's own hint and layout.
    #[test]
    fn a_dialog_without_a_composer_keeps_the_scroll_hint() {
        let mut panel = board();
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s2")));
        panel.hub.as_mut().unwrap().screen = crate::hub::HubScreen::Dialog;
        let rows = render(&panel, 120, 30);
        let hint = rows.last().expect("a hint row");
        assert!(hint.contains("j/k"), "the scroll keys still work: {hint}");
        assert!(
            !rows.iter().any(|row| row.contains("❯ s2")),
            "no composer row when none is open"
        );
    }

    #[test]
    fn the_roster_aligns_its_task_column() {
        let mut panel = board();
        let mut snapshot = panel.snapshot.clone();
        snapshot.sessions = vec![
            session("s1", "aish", "① backup"),
            // A longer id and a longer backend: the task must not move.
            session("s12", "omp", "② rotate"),
            // No backend at all: the task must still line up.
            session("s3", "", "③ verify"),
        ];
        panel.apply_snapshot(snapshot);
        panel.hub = Some(crate::hub::Hub::open(&panel.snapshot, Some("s1")));
        let rows = render(&panel, 120, 30);
        let tasks = ["① backup", "② rotate", "③ verify"];
        let columns: Vec<usize> = tasks
            .iter()
            .map(|task| {
                let row = rows
                    .iter()
                    .find(|row| row.contains(task))
                    .unwrap_or_else(|| panic!("a roster row for {task:?}"));
                // Cell index, not byte index: the tasks are CJK, so a byte
                // offset would say nothing about where the text starts on screen.
                let byte = row.find(task).expect("the task is in the row");
                row[..byte]
                    .chars()
                    .map(|ch| if ch as u32 > 0x2e80 { 2 } else { 1 })
                    .sum()
            })
            .collect();
        assert!(
            columns.windows(2).all(|pair| pair[0] == pair[1]),
            "every task starts at the same column: {columns:?}"
        );
    }

    #[test]
    fn every_layer_of_the_mixed_inspector_is_laid_out() {
        // The structural companion to the golden above: the row kinds in order,
        // so a change in the block→row mapping is caught even if the painted
        // text happens to still match.
        let panel = running_panel(mixed_blocks(), Vec::new());
        let hub = panel.hub.as_ref().unwrap();
        let row = hub.selected(&panel.snapshot).unwrap();
        let width = crate::hub::inspector_text_width(100);
        let inspector =
            crate::hub::inspector(Some(row), &hub.blocks, &[], width, &hub.expanded, None);
        let laid = crate::hub::lay_out(&inspector, width);
        let kinds: Vec<RowKind> = laid.iter().map(|row| row.kind).collect();
        // The reasoning region folds to one Dim label; no Thinking rows are
        // painted unless it is unfolded.
        assert!(
            !kinds.contains(&RowKind::Thinking),
            "a folded reasoning region paints no prose: {kinds:?}"
        );
        assert!(kinds.contains(&RowKind::Tool));
        assert!(kinds.contains(&RowKind::ToolResult { ok: Some(true) }));
        assert!(kinds.contains(&RowKind::Code) || kinds.contains(&RowKind::Heading));
    }

    #[test]
    fn a_code_block_is_coral_and_hard_cut_not_reflowed() {
        // A 60-cell code line in a narrow inspector must be truncated, not
        // wrapped onto a second row where it would read as different source.
        let long = "fn main() { println!(\"this line is far longer than the column\"); }";
        let code = format!("```\n{long}\n```");
        let panel = running_panel(vec![block(BlockKind::Text, &code)], Vec::new());
        let hub = panel.hub.as_ref().unwrap();
        let row = hub.selected(&panel.snapshot).unwrap();
        let width = crate::hub::inspector_text_width(100);
        let inspector =
            crate::hub::inspector(Some(row), &hub.blocks, &[], width, &hub.expanded, None);
        let laid = crate::hub::lay_out(&inspector, width);
        let code_rows: Vec<&crate::hub::LaidRow> = laid
            .iter()
            .filter(|row| row.kind == RowKind::Code)
            .collect();
        assert_eq!(
            code_rows.len(),
            1,
            "a code line stays one row: {code_rows:?}"
        );
        assert!(
            visible_width(&code_rows[0].text()) <= width,
            "the code row must fit the column"
        );
        assert!(
            !code_rows[0].text().ends_with(" }"),
            "the code row was cut, not completed: {:?}",
            code_rows[0].text()
        );
    }

    #[test]
    fn an_empty_block_list_falls_back_to_the_dim_line_ring() {
        // A pre-block worker has only the line ring. The inspector must render
        // it exactly as it did before blocks existed: every line Dim, indent 2.
        let output = vec![
            "read src/parse.rs".to_string(),
            "grep pattern foo -> 3 matches".to_string(),
        ];
        let panel = running_panel(Vec::new(), output.clone());
        let hub = panel.hub.as_ref().unwrap();
        let row = hub.selected(&panel.snapshot).unwrap();
        let width = crate::hub::inspector_text_width(120);
        let inspector = crate::hub::inspector(Some(row), &[], &output, width, &hub.expanded, None);

        // A block-driven inspector would have Kind Tool/Thinking/Code rows; the
        // fallback has none.
        assert!(
            inspector.iter().all(|row| !matches!(
                row.kind,
                RowKind::Tool | RowKind::Thinking | RowKind::ToolResult { .. } | RowKind::Code
            )),
            "the fallback must not invent block kinds"
        );
        let output_rows: Vec<&crate::hub::InspectorRow> = inspector
            .iter()
            .filter(|row| {
                row.text().contains("read src/parse.rs") || row.text().contains("grep pattern foo")
            })
            .collect();
        assert_eq!(output_rows.len(), 2, "both lines survive");
        for row in output_rows {
            assert_eq!(row.kind, RowKind::Dim, "the fallback is Dim");
            assert_eq!(row.indent, 2);
        }

        // And the painted frame shows the same text, dim.
        let (text_rows, screen) = painted(&panel, 120, 30);
        let text = text_rows.join("\n");
        assert!(text.contains("grep pattern foo"), "{text}");
        let y = row_of(&text_rows, "grep pattern foo").expect("the fallback row");
        let x = text_rows[y as usize].find("grep").unwrap() as u16;
        assert_eq!(
            screen.cell(x, y).unwrap().fg,
            Some(Palette::default().dim),
            "the fallback line is Dim"
        );
    }

    /// The fallback is byte-identical to the pre-S4 rendering: the same rows,
    /// the same kinds, the same indents, and — the part a per-span painter can
    /// silently break — the same cells on screen, cut at the same column.
    #[test]
    fn the_fallback_line_ring_matches_the_old_rendering() {
        // A line past the column, so the fallback's truncation is exercised.
        let long = "read src/parse.rs then grep the pattern across every module in the tree";
        let output = vec!["alpha".to_string(), long.to_string(), "beta".to_string()];
        let panel = running_panel(Vec::new(), output.clone());
        let row = board().snapshot.sessions[0].clone();
        let width = 40;
        // The OUTPUT heading is translated, and `painted` pins the locale on
        // its first call. Build the rows through the same pin, or the heading
        // this test searches for is worded in the runner's locale while the
        // frame it compares against is Chinese.
        pin_locale();
        let rows = crate::hub::inspector(Some(&row), &[], &output, width, &[], None);

        let alpha = rows
            .iter()
            .find(|row| row.text() == "alpha")
            .expect("the first line");
        assert_eq!(alpha.kind, RowKind::Dim);
        assert_eq!(alpha.indent, 2);
        assert_eq!(alpha.spans.len(), 1, "one plain span, no styling");
        assert_eq!(alpha.spans[0].style, aish_md_render::MdStyle::Plain);

        // Rebuild the old rendering from the laid-out rows: every output line
        // is one Dim row at indent 2, cut at the same column. The painted cells
        // must match it, tone included.
        let laid = crate::hub::lay_out(&rows, crate::hub::inspector_text_width(100));
        let palette = Palette::default();
        let (painted_rows, screen) = painted(&panel, 100, 44);
        // The OUTPUT region runs from its heading to the next one.
        let start = laid
            .iter()
            .position(|row| {
                row.kind == RowKind::Heading && row.text() == aish_i18n::t("shell.board.sec_output")
            })
            .expect("the output heading")
            + 1;
        let end = laid[start..]
            .iter()
            .position(|row| row.kind == RowKind::Heading)
            .map(|offset| start + offset)
            .unwrap_or(laid.len());
        let expected: Vec<&crate::hub::LaidRow> = laid[start..end]
            .iter()
            .filter(|laid_row| laid_row.kind == RowKind::Dim && !laid_row.text().is_empty())
            .collect();
        // Line one, the long line (now wrapped), and line two.
        assert!(expected.len() >= 3, "every output line has rows");
        for laid_row in expected {
            let head: String = laid_row.text().chars().take(12).collect();
            let y =
                row_of(&painted_rows, &head).unwrap_or_else(|| panic!("row not painted: {head:?}"));
            let x0 = 2 + laid_row.x;
            for x in x0..(x0 + visible_width(&laid_row.text())) {
                assert_eq!(
                    screen.cell(x, y).map(|c| c.fg),
                    Some(Some(palette.dim)),
                    "a fallback cell lost its Dim tone at {x},{y}"
                );
            }
        }
    }
    /// A finished ticket the AGENDA list left out must be counted somewhere.
    ///
    /// Observed live: a board with four finished sessions showed two AGENDA
    /// rows and no explanation, which reads as two rows going missing.
    #[test]
    fn the_agenda_rule_names_hidden_finished_rows() {
        let snapshot = Snapshot {
            agenda: vec![AgendaItem {
                id: "tk-1".to_string(),
                n: "①".to_string(),
                title: "keep me".to_string(),
                session: String::new(),
                state: AgendaState::Done,
                dep: String::new(),
                dep_met: false,
                progress: None,
                priority: 0,
            }],
            agenda_hidden: 2,
            ..Snapshot::default()
        };
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot);
        let (rows, _) = painted(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            text.contains("+2"),
            "the hidden count must be visible: {text}"
        );
    }

    #[test]
    fn a_complete_agenda_has_no_count_tail() {
        let snapshot = Snapshot {
            agenda: vec![AgendaItem {
                id: "tk-1".to_string(),
                n: "①".to_string(),
                title: "only row".to_string(),
                session: String::new(),
                state: AgendaState::Run,
                dep: String::new(),
                dep_met: false,
                progress: None,
                priority: 0,
            }],
            agenda_hidden: 0,
            ..Snapshot::default()
        };
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot);
        let (rows, _) = painted(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            !text.contains("+0"),
            "no noise when nothing is hidden: {text}"
        );
    }
    fn pending_card_of(kind: CardKind) -> DecisionCard {
        DecisionCard {
            id: "d-1".to_string(),
            kind,
            ticket: "s1".to_string(),
            risk: "MED".to_string(),
            what: "ls".to_string(),
            why: String::new(),
            at: "14:05".to_string(),
            state: CardState::Pending,
            proactive_signal: None,
        }
    }

    #[test]
    fn a_watch_proposal_does_not_read_as_an_approval() {
        let snapshot = Snapshot {
            timeline: vec![TimelineItem::Card(pending_card_of(CardKind::ProposedWatch))],
            ..Snapshot::default()
        };
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot);
        let (rows, _) = painted(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            text.contains("要不要启用监控"),
            "the tail must name the watch question: {text}"
        );
        assert!(
            !text.contains("有待你审批"),
            "a watch proposal is not an approval: {text}"
        );
    }

    #[test]
    fn a_dangerous_tool_card_still_reads_as_an_approval() {
        let snapshot = Snapshot {
            timeline: vec![TimelineItem::Card(pending_card_of(CardKind::DangerousTool))],
            ..Snapshot::default()
        };
        let mut panel = Panel::default();
        panel.apply_snapshot(snapshot);
        let (rows, _) = painted(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            text.contains("有待你审批"),
            "a risky tool still needs approval: {text}"
        );
    }

    fn proactive_row(id: &str) -> crate::state::ProactiveDecision {
        crate::state::ProactiveDecision {
            signal_id: id.to_string(),
            category: "watch".to_string(),
            verdict: "act".to_string(),
            silent: false,
            depth: "notify".to_string(),
            outcome: "notice: n-1".to_string(),
            suppressed_by: String::new(),
            why: format!("decision {}", id.trim_start_matches("sig-")),
            created_at: "04-05 10:00".to_string(),
        }
    }

    fn proactive_panel(ids: &[&str]) -> Panel {
        let mut panel = board();
        panel.snapshot.proactive = crate::state::ProactiveView {
            mode: "active".to_string(),
            categories_enabled: vec!["watch".to_string(), "timer".to_string()],
            muted_categories: vec!["timer".to_string()],
            pending_slow: 2,
            pending_digest: 1,
            followups: 3,
            recent_log: ids.iter().map(|id| proactive_row(id)).collect(),
        };
        panel.open_proactive();
        panel
    }

    #[test]
    fn the_proactive_panel_shows_user_facing_status_and_decisions() {
        let panel = proactive_panel(&["sig-1"]);
        let rows = render(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            rows[0].contains("主动助手 开启"),
            "the title bar surfaces the proactive mode: {text}"
        );
        for expected in [
            "状态: 自动判断已开启",
            "关注中: 监控项, 定时任务",
            "已暂停提醒: 定时任务",
            "后台处理: 判断 2 · 合并 1 · 复查 3",
            "监控项",
            "已提醒",
            "04-05 10:00",
            "decision 1",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
        for forbidden in ["sig-1", "act/notify", "已记录", "cooldown", "每小时 1/4"] {
            assert!(
                !text.contains(forbidden),
                "technical text {forbidden:?} must stay out of the primary view: {text}"
            );
        }
        assert!(
            text.contains('❯'),
            "the selected decision is marked: {text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.proactive_hint")),
            "the feedback key hint is visible: {text}"
        );
    }

    #[test]
    fn the_proactive_panel_bounds_recent_decisions_and_shows_the_note() {
        let ids: Vec<String> = (0..15).map(|n| format!("sig-{n}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut panel = proactive_panel(&refs);
        panel.say("已记录：有用");
        let rows = render(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            text.contains("decision 14"),
            "the newest decision is shown: {text}"
        );
        assert!(
            !text.contains("decision 4"),
            "decisions older than the bound are not drawn: {text}"
        );
        assert!(
            text.contains("已记录：有用"),
            "the feedback note is shown in the panel: {text}"
        );
    }

    #[test]
    fn the_hint_row_names_the_proactive_chord_with_its_label() {
        let _ = render(&board(), 140, 40);
        let chord = aish_i18n::t("shell.board.proactive_chord");
        for focus in [Focus::Input, Focus::Chat, Focus::Side] {
            let mut panel = board();
            panel.focus = focus;
            let rows = render(&panel, 140, 40);
            let hints = rows.last().expect("a hint row");
            assert!(hints.contains(&chord), "{focus:?} hint: {hints:?}");
            assert!(!hints.contains("^P"), "bare caret shorthand: {hints:?}");
        }
        // The default input hint is short enough to keep the chord even at
        // the 80-column floor.
        let rows = render(&board(), 80, 24);
        assert!(
            rows.last().expect("a hint row").contains(&chord),
            "80-column input hint: {rows:?}"
        );
    }

    #[test]
    fn the_hint_row_fits_around_the_chords_in_every_locale() {
        // Pin the thread-local locale before switching it per iteration.
        let _ = render(&board(), 140, 40);
        for locale in ["en-US", "zh-CN", "ja-JP", "de-DE", "es-ES", "fr-FR"] {
            aish_i18n::set_locale(locale);
            let chord = aish_i18n::t("shell.board.proactive_chord");
            let hub = aish_i18n::t("shell.board.hub_chord");
            let exit = aish_i18n::t("shell.board.exit_hint");
            for width in [100u16, 120u16] {
                for focus in [Focus::Input, Focus::Chat, Focus::Side] {
                    let mut panel = board();
                    panel.focus = focus;
                    let full = crate::text::hint(focus);
                    let narrow = crate::text::hint_narrow(focus);
                    let rows = render(&panel, width, 30);
                    let hints = rows.last().expect("a hint row");
                    assert!(
                        hints.contains(&chord),
                        "{locale} {width} {focus:?}: {hints:?}"
                    );
                    assert!(
                        hints.contains(&hub),
                        "{locale} {width} {focus:?}: {hints:?}"
                    );
                    assert!(
                        hints.contains(&exit),
                        "{locale} {width} {focus:?}: {hints:?}"
                    );
                    assert!(
                        hints.contains(&full) || hints.contains(&narrow),
                        "{locale} {width} {focus:?} hint clipped: {hints:?}"
                    );
                }
            }
        }
        aish_i18n::set_locale("zh-CN");
    }

    #[test]
    fn the_help_overlay_explains_the_proactive_chord() {
        let mut panel = board();
        panel.help = true;
        for (width, height) in [(140u16, 40u16), (80, 24)] {
            let rows = render(&panel, width, height);
            let text = rows.join("\n");
            assert!(text.contains("Ctrl+P"), "{width}x{height}: {text}");
            assert!(text.contains("主动助手"), "{width}x{height}: {text}");
            assert!(!text.contains("^P 打开"), "bare caret shorthand: {text}");
            assert!(
                rows.iter()
                    .take(rows.len().saturating_sub(1))
                    .any(|row| row.contains("Ctrl+P") && row.contains("主动助手")),
                "the help overlay itself must show Ctrl+P without scrolling at {width}x{height}: {text}"
            );
        }
        let rows = render(&panel, 140, 40);
        assert!(rows
            .join("\n")
            .contains(&aish_i18n::t("shell.board.proactive_help")));
    }

    #[test]
    fn an_empty_board_offers_a_start_guide() {
        let panel = Panel::default();
        let rows = render(&panel, 140, 40);
        let text = rows.join("\n");
        for key in [
            "shell.board.empty_chat_title",
            "shell.board.empty_chat_hint",
            "shell.board.empty_chat_proactive",
            "shell.board.empty_chat_keys",
            "shell.board.empty_auto",
            "shell.board.empty_agenda",
            "shell.board.empty_sessions",
            "shell.board.empty_watch",
        ] {
            assert!(text.contains(&aish_i18n::t(key)), "missing {key}: {text}");
        }
        assert!(text.contains("Ctrl+P"), "the guide names Ctrl+P: {text}");
    }

    /// The WATCH empty hint must be drawn on the 80×24 floor too: its rule
    /// occupied the bottom row and left no content row, so the hint could
    /// never satisfy the old `rule + 1 < y1 - 1` check.
    #[test]
    fn an_empty_watch_hint_is_drawn_at_80x24() {
        let panel = Panel::default();
        let rows = render(&panel, 80, 24);
        let text = rows.join("\n");
        assert!(
            text.contains(&aish_i18n::t("shell.board.empty_watch")),
            "the empty WATCH hint must be painted: {text}"
        );
        assert!(
            !text.contains("empty_watch"),
            "the raw dotted key leaked onto the board: {text}"
        );
    }

    #[test]
    fn the_proactive_panel_explains_its_empty_state() {
        let mut panel = Panel::default();
        panel.snapshot.proactive.mode = "active".to_string();
        panel.open_proactive();
        let rows = render(&panel, 140, 40);
        let text = rows.join("\n");
        assert!(
            text.contains(&aish_i18n::t("shell.board.proactive_intro")),
            "{text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.proactive_no_decisions")),
            "{text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.proactive_empty_hint")),
            "{text}"
        );
    }

    #[test]
    fn the_proactive_panel_works_at_80x24() {
        let panel = proactive_panel(&["sig-1"]);
        let rows = render(&panel, 80, 24);
        let text = rows.join("\n");
        assert!(
            !text.contains(TOO_SMALL),
            "80x24 is supported, not a fallback: {text}"
        );
        assert!(
            text.contains(&aish_i18n::t("shell.board.proactive_title")),
            "the panel title is visible: {text}"
        );
        assert!(text.contains("监控项"), "the category is visible: {text}");
        assert!(
            text.contains("decision 1"),
            "the why line is visible: {text}"
        );
        assert!(
            !text.contains("sig-1"),
            "raw signal ids stay out of the primary view: {text}"
        );
        assert!(
            text.contains('❯'),
            "the selection marker is visible: {text}"
        );
        assert!(
            text.contains("有用") && text.contains("Esc"),
            "the friendly feedback key hint stays visible: {text}"
        );
    }
}
