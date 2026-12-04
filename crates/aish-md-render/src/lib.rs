//! Markdown → neutral styled lines, shared by the inline shell and the
//! fullscreen UI.
//!
//! The shell used to own a `pulldown-cmark → richrs::Segment` renderer, which
//! made markdown unavailable to `aish-tui` (the dependency runs
//! `aish-shell → aish-tui`, so the reverse import is impossible). This crate is
//! the renderer without the console binding: it parses markdown into
//! [`MdLine`]/[`MdSpan`] values carrying a neutral [`MdStyle`], and each
//! frontend maps those to its own primitives — richrs segments for the shell,
//! cell styles for the fullscreen board.
//!
//! Two guarantees keep the move honest:
//!
//! 1. **One wrapping algorithm.** Paragraph and span wrapping is
//!    [`aish_md_table::wrap_runs`], the same tokeniser and break rules the
//!    table renderer uses, so the shell's inline output and the panel's column
//!    break at the same places.
//! 2. **One table renderer.** A pipe table is rendered by
//!    [`aish_md_table::render`] and its styled segments are converted back to
//!    [`MdSpan`]s, so the border glyphs, column widths and inline cell styles
//!    are the ones the shell already prints.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use unicode_width::UnicodeWidthStr;

use aish_md_table::{wrap_runs, Span};

/// The emphasis a span carries.
///
/// A flat enum, not richrs' attribute set: it is the vocabulary both frontends
/// actually need. Nesting collapses — `***x***` reports [`MdStyle::Bold`],
/// because a terminal cell cannot express "bold in italic" through one
/// frontend-neutral value and neither caller distinguishes it.
///
/// [`MdStyle::Dim`] is the one member beyond the minimum analysis in the plan:
/// the link suffix and de-emphasised rows need it, and the panel's own tone set
/// already has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdStyle {
    /// Unstyled text.
    Plain,
    /// `**strong**`.
    Bold,
    /// `*emphasis*`.
    Italic,
    /// Inline `` `code` ``.
    Code,
    /// One line of a fenced or indented code block.
    CodeBlock,
    /// A heading of this level (1–6).
    Heading(u8),
    /// Quoted content, including its `│ ` rail.
    Quote,
    /// Link text; the destination, so a frontend may show or drop it.
    Link(String),
    /// De-emphasised text (a link's destination suffix).
    Dim,
}

/// One styled run of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdSpan {
    /// The visible text.
    pub text: String,
    /// How it is emphasised.
    pub style: MdStyle,
}

impl MdSpan {
    /// A plain span.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: MdStyle::Plain,
        }
    }

    /// A span with an explicit style.
    pub fn styled(text: impl Into<String>, style: MdStyle) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }

    /// Visible width of this span's text (CJK = 2 cells).
    pub fn width(&self) -> usize {
        UnicodeWidthStr::width(self.text.as_str())
    }
}

/// One rendered line, already wrapped to the requested width.
///
/// `indent` is the left offset in cells; the spans carry the content. A list's
/// first line keeps its bullet in the spans and an indent of zero, while its
/// continuation lines keep the same offset in `indent` — that is what makes a
/// wrapped item read as one block instead of a ragged paragraph.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MdLine {
    /// The styled runs on this line.
    pub spans: Vec<MdSpan>,
    /// Left indent, in cells.
    pub indent: u16,
}

impl MdLine {
    /// An empty line, used for the blank separators between blocks.
    pub fn blank() -> Self {
        Self::default()
    }

    /// A one-span line.
    pub fn text(text: impl Into<String>, style: MdStyle) -> Self {
        Self {
            spans: vec![MdSpan::styled(text, style)],
            indent: 0,
        }
    }

    /// Visible width of the spans, excluding the indent.
    pub fn width(&self) -> usize {
        self.spans.iter().map(MdSpan::width).sum()
    }
}

/// Render markdown `text` to neutral lines wrapped at `width`.
///
/// Fenced code blocks are emitted verbatim (hard-wrapped only by whoever
/// paints them), pipe tables go through [`aish_md_table`], and everything else
/// is parsed with pulldown-cmark.
pub fn render_blocks(text: &str, width: usize) -> Vec<MdLine> {
    let width = width.max(1);
    let mut out = Vec::new();
    for (is_table, chunk) in split_tables(text) {
        if is_table {
            if let Some(lines) = render_table(&chunk, width) {
                out.extend(lines);
                continue;
            }
        }
        let mut r = Renderer::new(width);
        for event in Parser::new(&chunk) {
            r.handle(event);
        }
        // Flush any trailing paragraph text (tight list items without End
        // events).
        r.flush_paragraph();
        out.extend(r.lines);
    }
    out
}

/// Split `text` into `(is_table, chunk)` pieces.
///
/// A pipe table is a run of `| … |` rows whose second line is the `---`
/// separator. Detection is line-based on purpose: pulldown-cmark's table
/// extension is not enabled here (the shell's fences and tables are already
/// split out before it) and the table renderer needs the source rows to size
/// its columns.
fn split_tables(text: &str) -> Vec<(bool, String)> {
    let mut segments: Vec<(bool, String)> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut in_table = false;

    for line in text.lines() {
        let trimmed = line.trim();
        let is_pipe = trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() > 2;
        let is_sep = is_pipe
            && trimmed
                .chars()
                .all(|c| c == '|' || c == '-' || c == ':' || c == ' ');
        if is_pipe && !is_sep {
            if !in_table {
                if !current.is_empty() {
                    segments.push((false, current.join("\n")));
                    current.clear();
                }
                in_table = true;
            }
            current.push(line);
        } else if is_sep && in_table {
            current.push(line);
        } else {
            if in_table {
                segments.push((true, current.join("\n")));
                current.clear();
                in_table = false;
            }
            current.push(line);
        }
    }
    if !current.is_empty() {
        segments.push((in_table, current.join("\n")));
    }
    segments
}

/// Render one pipe-table chunk, converting the table renderer's styled
/// segments back into neutral lines. `None` when it is not a valid table, so
/// the caller can fall back to ordinary markdown.
fn render_table(chunk: &str, width: usize) -> Option<Vec<MdLine>> {
    let lines: Vec<&str> = chunk.lines().collect();
    let segs = aish_md_table::render(&lines, width)?;
    let mut out: Vec<MdLine> = Vec::new();
    let mut current: Vec<MdSpan> = Vec::new();
    for seg in segs.iter() {
        if seg.is_control() {
            continue;
        }
        let style = md_style_of(seg.style.as_ref());
        for (index, part) in seg.text.split('\n').enumerate() {
            if index > 0 {
                out.push(MdLine {
                    spans: std::mem::take(&mut current),
                    indent: 0,
                });
            }
            if !part.is_empty() {
                current.push(MdSpan::styled(part.to_string(), style.clone()));
            }
        }
    }
    if !current.is_empty() {
        out.push(MdLine {
            spans: current,
            indent: 0,
        });
    }
    // Drop the trailing blank row the final newline produced.
    while out.last().is_some_and(|line| line.spans.is_empty()) {
        out.pop();
    }
    Some(out)
}

/// Map a richrs style to the neutral vocabulary. Reverse video is the table
/// renderer's inline-code marker, mirroring `richrs::markdown`.
fn md_style_of(style: Option<&richrs::style::Style>) -> MdStyle {
    let Some(style) = style else {
        return MdStyle::Plain;
    };
    if style.attributes.reverse == Some(true) {
        return MdStyle::Code;
    }
    if style.attributes.bold == Some(true) {
        return MdStyle::Bold;
    }
    if style.attributes.italic == Some(true) {
        return MdStyle::Italic;
    }
    if style.attributes.dim == Some(true) {
        return MdStyle::Dim;
    }
    MdStyle::Plain
}

/// One level of list nesting.
struct ListState {
    ordered: bool,
    next_number: u64,
}

/// The pulldown-cmark event consumer.
///
/// Kept deliberately close to the shell's previous renderer: same buffers, same
/// flush points, same blank-line placement, so the shell's output stays
/// byte-identical while the types underneath changed.
struct Renderer {
    width: usize,
    lines: Vec<MdLine>,
    /// One entry per nesting level; depth = len - 1.
    list_stack: Vec<ListState>,
    /// Inline emphasis accumulated during paragraph rendering.
    bold: bool,
    italic: bool,
    /// Buffer for paragraph inline spans; flushed on paragraph/item end.
    para_buf: Vec<MdSpan>,
    /// Active heading level (None outside a heading).
    heading_level: Option<u32>,
    /// Buffer for heading spans.
    heading_buf: Vec<MdSpan>,
    /// Bullet + indent prefix for the current list item's first line.
    pending_bullet: Option<String>,
    /// Hanging indent for the current list item, carried across paragraphs.
    item_indent: String,
    /// Whether we are inside a `CodeBlock`.
    in_code_block: bool,
    /// Blockquote nesting depth. Each level reserves 2 cells (`│ `).
    quote_depth: usize,
    /// Current link URL (set on `Start(Link)`, consumed on `End(Link)`).
    link_url: Option<String>,
    /// Whether we are inside a `Link` element.
    in_link: bool,
}

impl Renderer {
    fn new(width: usize) -> Self {
        Self {
            width,
            lines: Vec::new(),
            list_stack: Vec::new(),
            bold: false,
            italic: false,
            para_buf: Vec::new(),
            heading_level: None,
            heading_buf: Vec::new(),
            pending_bullet: None,
            item_indent: String::new(),
            in_code_block: false,
            quote_depth: 0,
            link_url: None,
            in_link: false,
        }
    }

    /// The inline style accumulated from `Strong`/`Emphasis`.
    fn current_style(&self) -> MdStyle {
        if self.bold {
            MdStyle::Bold
        } else if self.italic {
            MdStyle::Italic
        } else {
            MdStyle::Plain
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(end) => self.end(end),
            Event::Text(t) => self.text(&t),
            Event::Code(code) => self.inline_code(&code),
            // Soft and hard breaks are inline whitespace — wrapping handles
            // line splitting.
            Event::SoftBreak | Event::HardBreak => self.para_buf.push(MdSpan::plain(" ")),
            Event::Rule => {
                self.flush_paragraph();
                let w = self.width.clamp(1, 80);
                self.lines.push(MdLine::text("─".repeat(w), MdStyle::Plain));
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                self.para_buf.clear();
            }
            Tag::Heading { level, .. } => {
                self.heading_level = Some(level as u32);
                self.heading_buf.clear();
            }
            Tag::Strong => self.bold = true,
            Tag::Emphasis => self.italic = true,
            Tag::CodeBlock(_) => {
                self.flush_paragraph();
                self.in_code_block = true;
            }
            Tag::List(start) => {
                let ordered = start.is_some();
                let number = start.unwrap_or(1);
                self.list_stack.push(ListState {
                    ordered,
                    next_number: number,
                });
            }
            Tag::Item => {
                self.flush_paragraph();
                self.start_list_item();
            }
            Tag::BlockQuote => {
                self.flush_paragraph();
                self.quote_depth += 1;
            }
            Tag::Link { dest_url, .. } => {
                self.link_url = Some(dest_url.into_string());
                self.in_link = true;
            }
            _ => {}
        }
    }

    fn end(&mut self, end: TagEnd) {
        match end {
            TagEnd::Paragraph => self.flush_paragraph(),
            TagEnd::Heading(_) => self.flush_heading(),
            TagEnd::Strong => self.bold = false,
            TagEnd::Emphasis => self.italic = false,
            TagEnd::CodeBlock => {
                self.in_code_block = false;
                self.lines.push(MdLine::blank());
            }
            TagEnd::List(_) => {
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    // Blank line after the outermost list.
                    self.lines.push(MdLine::blank());
                }
            }
            TagEnd::Item => {
                // Tight-list items have raw Text (no Paragraph); flush whatever
                // accumulated.
                self.flush_paragraph();
                self.item_indent.clear();
            }
            TagEnd::BlockQuote => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::Link => {
                // The destination as a dim suffix, so a link is still
                // actionable on a terminal without hover.
                if let Some(url) = self.link_url.take() {
                    self.para_buf
                        .push(MdSpan::styled(format!(" ({url})"), MdStyle::Dim));
                }
                self.in_link = false;
            }
            _ => {}
        }
    }

    fn text(&mut self, t: &str) {
        if self.in_code_block {
            for line in t.lines() {
                self.lines.push(MdLine {
                    spans: vec![MdSpan::styled(line.to_string(), MdStyle::CodeBlock)],
                    // Four spaces, matching the inline shell's indented code.
                    indent: 4,
                });
            }
        } else if self.heading_level.is_some() {
            self.heading_buf.push(MdSpan::plain(t.to_string()));
        } else if self.in_link {
            let url = self.link_url.clone().unwrap_or_default();
            self.para_buf
                .push(MdSpan::styled(t.to_string(), MdStyle::Link(url)));
        } else {
            self.para_buf
                .push(MdSpan::styled(t.to_string(), self.current_style()));
        }
    }

    fn inline_code(&mut self, code: &str) {
        self.para_buf
            .push(MdSpan::styled(format!(" {} ", code.trim()), MdStyle::Code));
    }

    fn start_list_item(&mut self) {
        let depth = self.list_stack.len().saturating_sub(1);
        let indent = "  ".repeat(depth);
        let bullet = match self.list_stack.last_mut() {
            Some(list) if list.ordered => {
                let n = list.next_number;
                list.next_number += 1;
                format!("{n}. ")
            }
            _ => "• ".to_string(),
        };
        let full = format!("{indent}{bullet}");
        self.pending_bullet = Some(full.clone());
        self.item_indent = " ".repeat(UnicodeWidthStr::width(full.as_str()));
    }

    /// Flush `para_buf` as one or more wrapped lines.
    fn flush_paragraph(&mut self) {
        if self.para_buf.is_empty() {
            // An empty paragraph in a list item still consumes the bullet so
            // numbering stays correct.
            if let Some(bullet) = self.pending_bullet.take() {
                self.lines.push(MdLine::text(bullet, MdStyle::Plain));
            }
            return;
        }

        if self.quote_depth > 0 {
            self.flush_quote();
            return;
        }

        let first_prefix = self
            .pending_bullet
            .take()
            .unwrap_or_else(|| self.item_indent.clone());
        let prefix_w = UnicodeWidthStr::width(first_prefix.as_str());
        let avail = self.width.saturating_sub(prefix_w).max(1);
        let runs: Vec<(String, MdStyle)> = self
            .para_buf
            .iter()
            .map(|span| (span.text.clone(), span.style.clone()))
            .collect();
        let wrapped = wrap_runs(&runs, avail);
        for (index, line) in wrapped.into_iter().enumerate() {
            let mut spans: Vec<MdSpan> = Vec::new();
            let indent = if index == 0 {
                if !first_prefix.is_empty() {
                    spans.push(MdSpan::plain(first_prefix.clone()));
                }
                0
            } else {
                hanging_indent(prefix_w)
            };
            spans.extend(line.into_iter().map(|(text, style)| MdSpan { text, style }));
            self.lines.push(MdLine { spans, indent });
        }

        // Blank line after a top-level paragraph; inside lists, items stay
        // tight.
        if self.list_stack.is_empty() {
            self.lines.push(MdLine::blank());
        }
        self.para_buf.clear();
    }

    /// Flush paragraph content as a blockquote: each line gets a `│ ` rail per
    /// nesting level and the quote style.
    fn flush_quote(&mut self) {
        let quote_prefix = "│ ".repeat(self.quote_depth);
        let prefix_w = UnicodeWidthStr::width(quote_prefix.as_str());
        let avail = self.width.saturating_sub(prefix_w).max(1);
        let runs: Vec<(String, MdStyle)> = self
            .para_buf
            .iter()
            .map(|span| (span.text.clone(), span.style.clone()))
            .collect();
        for line in wrap_runs(&runs, avail) {
            let mut spans = vec![MdSpan::styled(quote_prefix.clone(), MdStyle::Quote)];
            for (text, style) in line {
                let style = if style == MdStyle::Plain {
                    MdStyle::Quote
                } else {
                    style
                };
                spans.push(MdSpan::styled(text, style));
            }
            self.lines.push(MdLine { spans, indent: 0 });
        }
        self.lines.push(MdLine::blank());
        self.para_buf.clear();
    }

    fn flush_heading(&mut self) {
        let level = self.heading_level.take().unwrap_or(1);
        let mut spans: Vec<MdSpan> = self
            .heading_buf
            .iter()
            .map(|span| MdSpan::styled(span.text.clone(), MdStyle::Heading(level as u8)))
            .collect();
        let heading_w: usize = spans.iter().map(MdSpan::width).sum();
        if spans.is_empty() {
            spans.push(MdSpan::styled(String::new(), MdStyle::Heading(level as u8)));
        }
        self.lines.push(MdLine { spans, indent: 0 });

        // H1/H2 get a rule sized to the heading text, capped to the width.
        if level <= 2 {
            let underline_w = heading_w.min(self.width).max(1);
            let ch = if level == 1 { '═' } else { '─' };
            self.lines.push(MdLine::text(
                ch.to_string().repeat(underline_w),
                MdStyle::Plain,
            ));
        }

        self.lines.push(MdLine::blank());
        self.heading_buf.clear();
    }
}

/// Left indent in cells for a wrapped list continuation.
fn hanging_indent(prefix_w: usize) -> u16 {
    u16::try_from(prefix_w).unwrap_or(u16::MAX)
}

/// Convenience for a caller that has md-table spans: convert them, keeping the
/// style map in one place.
pub fn from_table_spans(spans: &[Span]) -> Vec<MdSpan> {
    spans
        .iter()
        .map(|span| MdSpan::styled(span.text.clone(), md_style_of(Some(&span.style))))
        .collect()
}

/// Visible width of a neutral span sequence.
pub fn spans_width_md(spans: &[MdSpan]) -> usize {
    spans.iter().map(MdSpan::width).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Visible text of one line, indent included.
    fn plain(line: &MdLine) -> String {
        let mut out = " ".repeat(usize::from(line.indent));
        for span in &line.spans {
            out.push_str(&span.text);
        }
        out
    }

    /// Visible text of all lines.
    fn plain_all(lines: &[MdLine]) -> String {
        lines.iter().map(plain).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn wraps_a_long_paragraph_to_the_width() {
        let md = "This is a very long paragraph that should wrap at the terminal width instead of overflowing off the right side of the screen.";
        let lines = render_blocks(md, 40);
        for line in &lines {
            assert!(
                plain(line).width() <= 40,
                "line exceeds width 40: {:?}",
                plain(line)
            );
        }
        assert!(plain_all(&lines).contains("paragraph"));
    }

    #[test]
    fn bold_spans_are_marked() {
        let lines = render_blocks("This has **bold** text.", 80);
        let styles: Vec<&MdStyle> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| &span.style)
            .collect();
        assert!(
            styles.iter().any(|style| **style == MdStyle::Bold),
            "{styles:?}"
        );
    }

    #[test]
    fn italic_spans_are_marked() {
        let lines = render_blocks("This has *slanted* text.", 80);
        let styles: Vec<&MdStyle> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| &span.style)
            .collect();
        assert!(
            styles.iter().any(|style| **style == MdStyle::Italic),
            "{styles:?}"
        );
    }

    #[test]
    fn inline_code_is_marked_with_padding() {
        let lines = render_blocks("Use `println!` to print.", 80);
        let text = plain_all(&lines);
        assert!(text.contains(" println! "), "{text:?}");
        assert!(lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.style == MdStyle::Code));
    }

    #[test]
    fn a_fence_becomes_hard_code_lines() {
        let md = "```\nline one\nline two\n```";
        let lines = render_blocks(md, 80);
        let code: Vec<&MdLine> = lines
            .iter()
            .filter(|line| line.spans.iter().any(|s| s.style == MdStyle::CodeBlock))
            .collect();
        assert_eq!(code.len(), 2, "{lines:#?}");
        assert_eq!(code[0].indent, 4);
        assert_eq!(code[0].spans[0].text, "line one");
    }

    #[test]
    fn unordered_list_bullets_indent_by_depth() {
        let lines = render_blocks("- outer\n  - inner\n", 80);
        let text: Vec<String> = lines.iter().map(plain).collect();
        let outer = text.iter().find(|line| line.contains("outer")).unwrap();
        let inner = text.iter().find(|line| line.contains("inner")).unwrap();
        assert!(outer.starts_with("• outer"), "{outer:?}");
        assert!(inner.starts_with("  • inner"), "{inner:?}");
    }

    #[test]
    fn ordered_lists_number_up() {
        let lines = render_blocks("1. first\n2. second\n", 80);
        let text = plain_all(&lines);
        assert!(text.contains("1. first"), "{text:?}");
        assert!(text.contains("2. second"), "{text:?}");
    }

    #[test]
    fn a_wrapped_list_item_hangs_under_its_text() {
        let md = "- a really long list item that will definitely need to wrap across multiple terminal lines";
        let lines: Vec<MdLine> = render_blocks(md, 30)
            .into_iter()
            .filter(|line| !line.spans.is_empty())
            .collect();
        assert!(plain(&lines[0]).starts_with("•"));
        for line in &lines[1..] {
            assert_eq!(line.indent, 2, "continuation indent: {line:?}");
            assert!(!line.spans[0].text.starts_with('•'));
        }
    }

    #[test]
    fn a_heading_carries_its_level_and_an_underline() {
        let lines = render_blocks("# Hi\n", 80);
        assert!(lines[0]
            .spans
            .iter()
            .all(|span| span.style == MdStyle::Heading(1)));
        assert_eq!(plain(&lines[0]), "Hi");
        let underline = plain(&lines[1]);
        assert!(underline.chars().all(|c| c == '═'), "{underline:?}");
        assert_eq!(underline.width(), 2);
    }

    #[test]
    fn an_h3_heading_has_no_underline() {
        let lines = render_blocks("### Sub\n", 80);
        assert_eq!(lines[0].spans[0].style, MdStyle::Heading(3));
        assert!(
            !lines.iter().any(|line| {
                let text = plain(line);
                !text.is_empty() && text.chars().all(|c| c == '─')
            }),
            "h3 must not draw a rule: {lines:#?}"
        );
    }

    #[test]
    fn a_blockquote_gets_a_rail_and_the_quote_style() {
        let lines = render_blocks("> quoted text", 80);
        let visible: Vec<String> = lines
            .iter()
            .filter(|line| !line.spans.is_empty())
            .map(plain)
            .collect();
        assert!(visible[0].starts_with("│ "), "{visible:?}");
        assert!(visible[0].contains("quoted text"), "{visible:?}");
        assert_eq!(lines[0].spans[0].style, MdStyle::Quote);
    }

    #[test]
    fn a_link_keeps_its_destination_as_a_dim_suffix() {
        let lines = render_blocks("See [docs](https://example.com) for info.", 80);
        let text = plain_all(&lines);
        assert!(text.contains("https://example.com"), "{text:?}");
        assert!(lines
            .iter()
            .flat_map(|l| &l.spans)
            .any(|span| match &span.style {
                MdStyle::Link(url) => url == "https://example.com",
                _ => false,
            }));
        assert!(text.chars().any(|_| true));
    }

    #[test]
    fn a_pipe_table_keeps_its_borders_and_header_weight() {
        let md = "| Name | Value |\n|------|-------|\n| Foo  | 100   |";
        let lines = render_blocks(md, 80);
        let text = plain_all(&lines);
        assert!(text.contains("┌"), "table top border: {text:?}");
        assert!(text.contains("Name"), "{text:?}");
        assert!(text.contains("Foo"), "{text:?}");
        assert!(lines
            .iter()
            .any(|line| line.spans.iter().any(|span| span.style == MdStyle::Bold)));
    }

    #[test]
    fn a_cjk_paragraph_wraps_within_the_column() {
        let md = "这是一段很长的中文段落内容用于测试换行功能是否正确处理中文字符的显示宽度";
        let lines = render_blocks(md, 20);
        for line in &lines {
            assert!(
                plain(line).width() <= 20,
                "CJK line exceeds width: {:?} (w={})",
                plain(line),
                plain(line).width()
            );
        }
    }

    #[test]
    fn a_cjk_table_stays_aligned() {
        let md = "| 项目 | 数量 |\n|------|------|\n| 总内存 | 15 GB |";
        let lines = render_blocks(md, 40);
        let rows: Vec<MdLine> = lines
            .into_iter()
            .filter(|line| plain(line).starts_with('│') || plain(line).starts_with('┌'))
            .collect();
        let widths: Vec<usize> = rows.iter().map(MdLine::width).collect();
        assert!(
            widths.windows(2).all(|pair| pair[0] == pair[1]),
            "{widths:?}"
        );
    }

    #[test]
    fn a_rule_spans_the_bounded_width() {
        let lines = render_blocks("a\n\n---\n\nb", 20);
        let rule = lines
            .iter()
            .find(|line| line.spans.len() == 1 && line.spans[0].text.chars().all(|c| c == '─'));
        let rule = rule.expect("a rule line");
        assert_eq!(rule.width(), 20);
    }

    #[test]
    fn an_empty_document_renders_nothing() {
        assert!(render_blocks("", 40).is_empty());
    }

    #[test]
    fn an_unclosed_fence_still_emits_code() {
        let lines = render_blocks("```\nno close", 40);
        assert!(lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.style == MdStyle::CodeBlock));
    }

    #[test]
    fn wrap_runs_matches_wrap_spans_breaks() {
        // The generic and Style-typed wrappers must break identically.
        let spans = vec![
            Span::styled("alpha beta gamma ", richrs::style::Style::new().bold()),
            Span::plain("delta epsilon"),
        ];
        let typed = aish_md_table::wrap_spans(&spans, 12);
        let runs: Vec<(String, MdStyle)> = spans
            .iter()
            .map(|s| (s.text.clone(), md_style_of(Some(&s.style))))
            .collect();
        let generic = wrap_runs(&runs, 12);
        let typed_text: Vec<String> = typed
            .iter()
            .map(|line| aish_md_table::spans_width(line).to_string())
            .collect();
        let generic_text: Vec<String> = generic
            .iter()
            .map(|line| {
                line.iter()
                    .map(|(text, _)| text.width())
                    .sum::<usize>()
                    .to_string()
            })
            .collect();
        assert_eq!(typed_text, generic_text);
    }
}
