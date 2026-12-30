use crate::render::{visible_width, Tone};
use crate::screen::CellStyle;
use crate::state::{Detail, Panel, Snapshot};

use super::geometry::*;
use super::paint::{help_rows, span_style, Paint, Rect};
use super::{FULL_HINT_WIDTH, SURFACE};

impl Paint<'_> {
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
    pub(crate) fn hub_with_composer(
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
    pub(crate) fn detail(&mut self, detail: &Detail, scroll: u16) {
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
    pub(crate) fn help(&mut self) {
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
    pub(crate) fn proactive(&mut self, panel: &Panel) {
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
