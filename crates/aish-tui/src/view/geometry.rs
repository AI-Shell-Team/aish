use unicode_width::UnicodeWidthChar;

use crate::render::{visible_width, Tone};
use crate::state::{
    AgendaItem, AgendaState, CardState, Focus, Header, Panel, Section, SessionState, SideItem,
    Snapshot, TimelineItem, ToolCallRow, Who,
};

use super::{
    AT_WIDTH, CARD_TEXT_X, CHAT_SHARE, COMPACT_BACKEND_WIDTH, COMPACT_METER_WIDTH,
    COMPACT_SIDE_MAX_WIDTH, COMPACT_TASK_WIDTH, MESSAGE_X, METER_WIDTH, MIN_HEIGHT, MIN_SECTION,
    MIN_WIDTH, SIDE_MIN_WIDTH, SPARK, TASK_WIDTH,
};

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
pub(crate) fn fit_right(text: &str, width: u16) -> String {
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
pub(crate) fn side_task_width(x0: u16, x1: u16) -> u16 {
    let pane = x1.saturating_sub(x0).saturating_add(1);
    if pane < COMPACT_SIDE_MAX_WIDTH {
        COMPACT_TASK_WIDTH
    } else {
        TASK_WIDTH
    }
}

/// Width available to a session's backend name.
pub(crate) fn side_backend_width(x0: u16, x1: u16, backend: &str) -> u16 {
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
pub(crate) fn skip_columns(text: &str, columns: u16) -> String {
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
pub(crate) fn take_columns(text: &str, columns: u16) -> String {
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
