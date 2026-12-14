use std::cell::Cell;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Paragraph},
};
use unicode_width::UnicodeWidthChar;

use crate::{PanelComponent, PanelEvent};

/// A scrollable text viewer panel for displaying collapsed/expanded output.
pub struct ExpandPanel {
    lines: Vec<String>,
    scroll_offset: Cell<u16>,
    title: String,
    footer_hint: String,
    /// Inner area height saved during the last render, used for scroll clamping.
    last_visible_height: Cell<u16>,
    /// Wrapped row count saved during the last render.
    ///
    /// A long single line occupies several rows once wrapped; scrolling must
    /// count those rows, not the logical lines, or the tail stays clipped.
    last_wrapped_lines: Cell<usize>,
}

impl ExpandPanel {
    pub fn new(title: impl Into<String>, content: &str) -> Self {
        Self::with_footer(title, content, " ↑↓/PgUp/PgDn scroll · Ctrl+O/Esc close ")
    }

    /// Create with a custom footer hint (for i18n).
    pub fn with_footer(
        title: impl Into<String>,
        content: &str,
        footer_hint: impl Into<String>,
    ) -> Self {
        let lines = content.lines().map(str::to_owned).collect();
        Self {
            lines,
            scroll_offset: Cell::new(0),
            title: title.into(),
            footer_hint: footer_hint.into(),
            last_visible_height: Cell::new(1),
            last_wrapped_lines: Cell::new(0),
        }
    }

    fn max_scroll(&self, visible_height: u16) -> u16 {
        // Fall back to logical lines before the first render has measured the
        // wrapped height.
        let total = self.last_wrapped_lines.get().max(self.lines.len());
        let visible = visible_height as usize;
        let max = total.saturating_sub(visible);
        max.min(u16::MAX as usize) as u16
    }

    /// Rows the content occupies once hard-wrapped to `width` display cells.
    ///
    /// Panels open on a source line per row, but a long output line is far
    /// wider than the panel. Wrapping here (rather than clipping) is what
    /// makes the tail of such a line reachable with `End`/`PageDown`.
    fn display_rows(&self, width: u16) -> Vec<String> {
        let width = width.max(1) as usize;
        let mut rows = Vec::new();
        for line in &self.lines {
            if line.is_empty() {
                rows.push(String::new());
                continue;
            }
            let mut row = String::new();
            let mut row_width = 0;
            for ch in line.chars() {
                let ch_width = ch.width().unwrap_or(0);
                if row_width + ch_width > width && !row.is_empty() {
                    rows.push(std::mem::take(&mut row));
                    row_width = 0;
                }
                row.push(ch);
                row_width += ch_width;
            }
            rows.push(row);
        }
        if rows.is_empty() {
            rows.push(String::new());
        }
        rows
    }
}

impl PanelComponent for ExpandPanel {
    type Output = ();

    fn desired_height(&self, terminal_width: u16, terminal_height: u16) -> u16 {
        // Wrapped rows, not logical lines: a long single line still needs room
        // to show its tail.
        let wrapped = self.display_rows(terminal_width.saturating_sub(2)).len();
        // +2 for top/bottom borders; leave 3 rows for the shell prompt
        let needed = wrapped.saturating_add(2).min(u16::MAX as usize) as u16;
        let available = terminal_height.saturating_sub(3);
        let desired = needed.min(available);
        // When content would fill the panel exactly (max_scroll=0), the user
        // sees arrow-key scrolling as "not working".  Shrink the panel so at
        // least 3 content lines remain below the fold.
        if wrapped > 5 {
            let max_with_scroll = wrapped
                .saturating_sub(3)
                .saturating_add(2)
                .min(u16::MAX as usize) as u16;
            desired.min(max_with_scroll).max(1)
        } else {
            desired
        }
    }

    fn render(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title_span = ratatui::text::Span::styled(
            format!(" {} ", self.title),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
        let footer_span =
            ratatui::text::Span::styled(&self.footer_hint, Style::default().fg(Color::DarkGray));
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title_span)
            .title_bottom(footer_span);

        let inner = block.inner(area);
        self.last_visible_height.set(inner.height);

        let rows = self.display_rows(inner.width);
        self.last_wrapped_lines.set(rows.len());
        // Rewrapping on resize can leave the retained offset past the last
        // row; clamp it so the panel never renders a blank page.
        let offset = self.scroll_offset.get().min(self.max_scroll(inner.height));
        self.scroll_offset.set(offset);
        let paragraph = Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>())
            .scroll((offset, 0));
        frame.render_widget(paragraph, inner);
        frame.render_widget(block, area);
    }

    fn handle_event(&mut self, event: Event) -> PanelEvent<Self::Output> {
        let Event::Key(key) = event else {
            return PanelEvent::Continue;
        };
        if key.kind != KeyEventKind::Press {
            return PanelEvent::Continue;
        }

        match key.code {
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                PanelEvent::Cancel
            }
            KeyCode::Esc => PanelEvent::Cancel,
            KeyCode::Up => {
                self.scroll_offset
                    .set(self.scroll_offset.get().saturating_sub(1));
                PanelEvent::Continue
            }
            KeyCode::Down => {
                self.scroll_offset.set(
                    self.scroll_offset
                        .get()
                        .saturating_add(1)
                        .min(self.max_scroll(self.last_visible_height.get())),
                );
                PanelEvent::Continue
            }
            KeyCode::PageUp => {
                let step = self.last_visible_height.get().max(1);
                self.scroll_offset
                    .set(self.scroll_offset.get().saturating_sub(step));
                PanelEvent::Continue
            }
            KeyCode::PageDown => {
                let step = self.last_visible_height.get().max(1);
                self.scroll_offset.set(
                    self.scroll_offset
                        .get()
                        .saturating_add(step)
                        .min(self.max_scroll(self.last_visible_height.get())),
                );
                PanelEvent::Continue
            }
            KeyCode::Home => {
                self.scroll_offset.set(0);
                PanelEvent::Continue
            }
            KeyCode::End => {
                self.scroll_offset
                    .set(self.max_scroll(self.last_visible_height.get()));
                PanelEvent::Continue
            }
            _ => PanelEvent::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PanelEvent;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn ctrl_o() -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
    }

    #[test]
    fn ctrl_o_closes_panel() {
        let mut panel = ExpandPanel::new("Test", "hello\nworld");
        assert_eq!(panel.handle_event(ctrl_o()), PanelEvent::Cancel);
    }

    #[test]
    fn esc_closes_panel() {
        let mut panel = ExpandPanel::new("Test", "hello");
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(panel.handle_event(esc), PanelEvent::Cancel);
    }

    #[test]
    fn scroll_down_increments_offset() {
        let mut panel = ExpandPanel::new("Test", "a\nb\nc\nd\ne");
        let down = Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(panel.handle_event(down), PanelEvent::Continue);
        assert_eq!(panel.scroll_offset.get(), 1);
    }

    fn render_text(panel: &ExpandPanel, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| panel.render(frame, frame.area()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn a_long_line_wraps_so_end_reveals_its_tail() {
        // One 512-byte preview line is far wider than the panel. Without
        // wrapping, the tail is clipped and Ctrl+O cannot show it at all.
        let content = "x".repeat(300) + "TAIL_MARKER";
        let mut panel = ExpandPanel::new("Test", &content);

        let before = render_text(&panel, 20, 6);
        assert!(!before.contains("TAIL_"), "tail starts off-screen");

        let end = Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        panel.handle_event(end);
        let after = render_text(&panel, 20, 6);
        // Wrapping may split the marker across two rows; its head is enough
        // to prove End reached the tail.
        assert!(after.contains("TAIL_"), "End must reach the tail");
    }

    #[test]
    fn widening_the_panel_clamps_an_end_scroll_instead_of_blanking() {
        let content = "x".repeat(300) + "TAIL_MARKER";
        let mut panel = ExpandPanel::new("Test", &content);
        render_text(&panel, 20, 6);
        let end = Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        panel.handle_event(end);
        assert!(panel.scroll_offset.get() > 0);

        // At the wider width the content now fits; the stale offset would
        // skip past every row and paint an empty panel.
        let wide = render_text(&panel, 120, 6);
        assert_eq!(panel.scroll_offset.get(), 0);
        assert!(wide.contains('x'), "content must not disappear: {wide}");
    }
}
