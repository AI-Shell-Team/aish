use crate::render::{visible_width, Palette, Tone};
use crate::screen::{CellStyle, Screen};
use crate::state::{
    AgendaItem, AgendaState, AutoHeading, AutoRow, Focus, Panel, ScheduleRow, SessionRow,
    SessionState, ToolCallRow, WatchRow, Who,
};

use super::geometry::*;
use super::{
    AT_WIDTH, CARD_BAR_X, CARD_TEXT_X, FULL_HINT_WIDTH, MESSAGE_X, MIN_HEIGHT, MIN_WIDTH,
    SPEAKER_X, SURFACE, SURFACE_WARN, TOO_SMALL, TREND_MIN_WIDTH,
};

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
pub(crate) fn span_style(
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
pub(crate) struct Paint<'a> {
    pub(crate) screen: &'a mut Screen,
    pub(crate) palette: Palette,
    pub(crate) mono: bool,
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
    pub(crate) fn new(x0: u16, y0: u16, x1: u16, y1: u16) -> Self {
        Self { x0, y0, x1, y1 }
    }

    fn width(&self) -> u16 {
        self.x1.saturating_sub(self.x0)
    }
}

impl Paint<'_> {
    /// A style of one tone.
    pub(crate) fn style(&self, tone: Tone) -> CellStyle {
        if self.mono {
            CellStyle::default()
        } else {
            tone.style(&self.palette)
        }
    }

    /// A style of one tone on a row background. Without colour a selection is
    /// bold instead, and the row keeps its glyph (`▌`, `◆`, `▲`) to say so.
    pub(crate) fn on(&self, tone: Tone, bg: Option<(u8, u8, u8)>) -> CellStyle {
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

    pub(crate) fn text(&mut self, x: u16, y: u16, text: &str, style: CellStyle) {
        self.screen.put(x, y, text, &style);
    }

    /// Text in one tone; returns the column just past it.
    pub(crate) fn tone_at(&mut self, x: u16, y: u16, text: &str, style: CellStyle) -> u16 {
        self.screen.put(x, y, text, &style);
        x.saturating_add(visible_width(text))
    }

    /// Text clipped at `limit`; returns the column just past it.
    pub(crate) fn clipped(
        &mut self,
        x: u16,
        y: u16,
        text: &str,
        style: CellStyle,
        limit: u16,
    ) -> u16 {
        if limit <= x {
            return x;
        }
        let clipped = truncate(text, limit - x);
        self.screen.put(x, y, &clipped, &style);
        x.saturating_add(visible_width(&clipped))
    }

    /// Whether the WATCH rows draw their eight-cell trend line.
    pub(crate) fn wants_trend(&self) -> bool {
        self.screen.width() >= TREND_MIN_WIDTH
    }

    /// Fill a row's background.
    pub(crate) fn fill(&mut self, x0: u16, x1: u16, y: u16, bg: Option<(u8, u8, u8)>) {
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
    pub(crate) fn frame(&mut self, rect: Rect, title: &str, focused: bool, tail: &str) {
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
    pub(crate) fn rule(&mut self, rect: Rect, y: u16, title: &str, focused: bool, tail: &str) {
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
    pub(crate) fn tail_text(&mut self, rect: Rect, y: u16, tail: &str) {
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
pub(crate) fn help_rows() -> Vec<(String, String)> {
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
}
