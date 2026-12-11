//! Markdown → richrs segments, for the inline (streaming) console.
//!
//! The parsing and wrapping live in [`aish_md_render`], which the fullscreen
//! board also uses: one renderer, two frontends. This module is the thin
//! adapter that maps the neutral [`MdStyle`] vocabulary onto richrs
//! [`Segment`]s, so the shell's inline output keeps its ANSI look while the
//! markdown semantics stay in one place.
//!
//! Nothing here parses markdown. If a rule about headings, lists, tables or
//! wrapping needs to change, it changes in `aish-md-render`, never here.

use aish_md_render::{render_blocks, MdLine, MdSpan, MdStyle};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use richrs::segment::{Segment, Segments};
use richrs::style::Style;

/// Render markdown `text` to terminal segments, wrapping at `width`.
pub fn render(text: &str, width: usize) -> Segments {
    let mut segs = Segments::new();
    for line in render_blocks(text, width) {
        push_line(&mut segs, &line);
    }
    segs
}

/// Push one neutral line as segments: the indent, then each styled span.
fn push_line(segs: &mut Segments, line: &MdLine) {
    if line.indent > 0 {
        segs.push(Segment::new(" ".repeat(usize::from(line.indent))));
    }
    for span in &line.spans {
        push_span(segs, span);
    }
    segs.push(Segment::newline());
}

/// Push one neutral span, mapping its style to richrs attributes.
fn push_span(segs: &mut Segments, span: &MdSpan) {
    let style = richrs_style(&span.style);
    if style.is_empty() {
        segs.push(Segment::new(span.text.clone()));
    } else {
        segs.push(Segment::styled(span.text.clone(), style));
    }
}

/// Map a neutral style to the richrs attributes the inline console prints.
fn richrs_style(style: &MdStyle) -> Style {
    match style {
        MdStyle::Plain | MdStyle::CodeBlock => Style::default(),
        MdStyle::Bold => Style::new().bold(),
        MdStyle::Italic => Style::new().italic(),
        // Reverse video is how the inline console has always shown code.
        MdStyle::Code => Style::new().reverse(),
        MdStyle::Heading(level) => {
            let style = Style::new().bold();
            if *level <= 2 {
                style.with_color(richrs::color::Color::Rgb {
                    r: 0,
                    g: 180,
                    b: 255,
                })
            } else {
                style
            }
        }
        MdStyle::Quote => Style::new().dim().italic(),
        MdStyle::Link(_) => Style::new().underline(),
        MdStyle::Dim => Style::new().dim(),
    }
}

/// Whether `text` contains a fenced code block.
///
/// The shell splits fenced code out for syntax highlighting before it reaches
/// this renderer; the check lets callers decide whether a richer renderer is
/// warranted without duplicating the fence scanner.
pub fn has_fence(text: &str) -> bool {
    for event in Parser::new(text) {
        if matches!(event, Event::Start(Tag::CodeBlock(_))) {
            return true;
        }
    }
    false
}

/// The number of top-level code blocks in `text`, for callers that budget
/// their output.
pub fn fence_count(text: &str) -> usize {
    let mut count = 0;
    for event in Parser::new(text) {
        if matches!(event, Event::Start(Tag::CodeBlock(_))) {
            count += 1;
        } else if matches!(event, Event::End(TagEnd::CodeBlock)) {
            // Both ends are seen; only starts count.
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    /// Strip ANSI escapes for layout assertions.
    fn plain(segs: &Segments) -> String {
        segs.plain_text()
    }

    #[test]
    fn wraps_long_paragraph() {
        let md = "This is a very long paragraph that should wrap at the terminal width instead of overflowing off the right side of the screen.";
        let out = plain(&render(md, 40));
        for line in out.lines() {
            assert!(
                UnicodeWidthStr::width(line) <= 40,
                "line exceeds width 40: {:?}",
                line
            );
        }
        let joined: String = out.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(joined.contains("paragraph"));
    }

    #[test]
    fn preserves_inline_bold_in_paragraph() {
        let md = "This has **bold** text in a paragraph that is long enough to wrap across multiple lines of output.";
        let ansi = render(md, 30).to_ansi();
        assert!(ansi.contains("\x1b[1m"), "no bold SGR in output");
    }

    #[test]
    fn nested_unordered_list_indent() {
        let md = "- outer\n  - inner\n";
        let out = plain(&render(md, 80));
        let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
        let outer = lines.iter().find(|l| l.contains("outer")).unwrap();
        let inner = lines.iter().find(|l| l.contains("inner")).unwrap();
        assert_eq!(outer.find('•'), Some(0), "outer bullet at col 0: {outer:?}");
        assert_eq!(inner.find('•'), Some(2), "inner bullet at col 2: {inner:?}");
    }

    #[test]
    fn ordered_list_numbers() {
        let md = "1. first\n2. second\n3. third\n";
        let out = plain(&render(md, 80));
        assert!(out.contains("1. first"));
        assert!(out.contains("2. second"));
        assert!(out.contains("3. third"));
    }

    #[test]
    fn hanging_indent_for_wrapped_list_item() {
        let md = "- a really long list item that will definitely need to wrap across multiple terminal lines";
        let out = plain(&render(md, 30));
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("•"));
        for line in &lines[1..] {
            if line.trim().is_empty() {
                continue;
            }
            assert!(
                line.starts_with("  "),
                "continuation not hanging-indented: {line:?}"
            );
        }
    }

    #[test]
    fn heading_underline_matches_text_width() {
        let md = "# Hi\n";
        let out = plain(&render(md, 80));
        let underline = out
            .lines()
            .find(|l| !l.is_empty() && l.chars().all(|c| c == '═'));
        assert!(underline.is_some(), "no H1 underline found");
        assert_eq!(
            UnicodeWidthStr::width(underline.unwrap()),
            2,
            "underline should match heading width"
        );
    }

    #[test]
    fn inline_code_reversestyled() {
        let md = "Use `println!` to print.";
        let ansi = render(md, 80).to_ansi();
        assert!(ansi.contains("\x1b[7m"), "no reverse SGR for inline code");
    }

    #[test]
    fn preserves_cjk_width_in_wrap() {
        let md = "这是一段很长的中文段落内容用于测试换行功能是否正确处理中文字符的显示宽度";
        let out = plain(&render(md, 20));
        for line in out.lines() {
            assert!(
                UnicodeWidthStr::width(line) <= 20,
                "CJK line exceeds width: {line:?} (w={})",
                UnicodeWidthStr::width(line)
            );
        }
    }

    #[test]
    fn blockquote_has_pipe_prefix() {
        let md = "> quoted text\n> second line";
        let out = plain(&render(md, 80));
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            assert!(
                line.starts_with('│'),
                "blockquote line missing │ prefix: {line:?}"
            );
        }
        assert!(out.contains("quoted text"));
    }

    #[test]
    fn link_text_underlined_with_url_suffix() {
        let md = "See [docs](https://example.com) for info.";
        let ansi = render(md, 80).to_ansi();
        assert!(ansi.contains("\x1b[4m"), "no underline for link text");
        assert!(ansi.contains("https://example.com"), "URL not in output");
        assert!(ansi.contains("\x1b[2m"), "no dim for URL suffix");
    }

    #[test]
    fn a_table_round_trips_through_the_neutral_layer() {
        let md = "| Name | Value |\n|------|-------|\n| Foo  | 100   |";
        let out = plain(&render(md, 80));
        assert!(out.contains("┌"), "table border: {out:?}");
        assert!(out.contains("Foo"));
    }

    #[test]
    fn has_fence_finds_a_code_block() {
        assert!(has_fence("before\n```bash\necho hi\n```\nafter"));
        assert!(!has_fence("plain text only"));
        assert_eq!(fence_count("```\na\n```\n\n```\nb\n```"), 2);
    }
}
