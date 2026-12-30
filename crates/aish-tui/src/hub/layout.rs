use super::inspector::{InspectorRow, RowKind};
use super::{HubScreen, DETAIL_MIN_WIDTH, PAGE, ROSTER_MIN_WIDTH, ROSTER_SHARE, SPLIT_MIN_WIDTH};
use crate::state::SessionState;
use aish_md_render::{MdSpan, MdStyle};

/// One inspector row after wrapping, positioned for the painter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaidRow {
    /// The styled runs of this screen row.
    pub spans: Vec<MdSpan>,
    /// How it is emphasised.
    pub kind: RowKind,
    /// Left indent, in cells, from the inspector's left edge.
    pub x: u16,
}

impl LaidRow {
    /// The row's visible text, indent excluded. Tests and the scroll bound read
    /// this; the painter reads [`LaidRow::spans`].
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// Wrap the inspector's sections to `width` cells.
///
/// Shared by the painter and the key handler so `PgDn` stops at the last row
/// that can actually be drawn: a scroll bound computed from the unwrapped row
/// count would let the cursor bank rows that never appear.
///
/// Wrapping is [`aish_md_table::wrap_runs`], the same algorithm the markdown
/// renderer uses, so a paragraph's inline emphasis survives a break instead of
/// being flattened. Code rows are the exception: a code line is hard-cut at the
/// column rather than re-flowed, because re-flowing source text changes it.
pub fn lay_out(rows: &[InspectorRow], width: u16) -> Vec<LaidRow> {
    let mut laid = Vec::with_capacity(rows.len());
    for row in rows {
        if row.kind == RowKind::Blank {
            laid.push(LaidRow {
                spans: Vec::new(),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        let budget = usize::from(width.saturating_sub(row.indent).max(4));
        if row.kind == RowKind::Code {
            laid.push(LaidRow {
                spans: hard_cut(&row.spans, budget),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        let runs: Vec<(String, MdStyle)> = row
            .spans
            .iter()
            .map(|span| (span.text.clone(), span.style.clone()))
            .collect();
        let wrapped = aish_md_table::wrap_runs(&runs, budget);
        if wrapped.is_empty() {
            laid.push(LaidRow {
                spans: Vec::new(),
                kind: row.kind,
                x: row.indent,
            });
            continue;
        }
        for line in wrapped {
            laid.push(LaidRow {
                spans: line
                    .into_iter()
                    .map(|(text, style)| MdSpan { text, style })
                    .collect(),
                kind: row.kind,
                x: row.indent,
            });
        }
    }
    laid
}

/// Truncate a span sequence to `budget` cells without re-flowing it.
///
/// A wide glyph that would straddle the edge is dropped, the way
/// [`Screen::put`] drops it: half a glyph is worse than a gap.
fn hard_cut(spans: &[MdSpan], budget: usize) -> Vec<MdSpan> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        if used >= budget {
            break;
        }
        let mut kept = String::new();
        for ch in span.text.chars() {
            let advance = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + advance > budget {
                break;
            }
            used += advance;
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push(MdSpan::styled(kept, span.style.clone()));
        }
        if used >= budget {
            break;
        }
    }
    out
}

/// How many content rows the inspector can draw in a `body_rows`-tall body.
///
/// When the content overflows, the last row is reserved for the `↓ N more`
/// marker; the painter and the scroll bound both read this, so `PgDn` stops on
/// the last content row that is actually visible instead of one that the
/// marker covers.
pub fn content_rows(total: usize, body_rows: usize) -> usize {
    if total > body_rows {
        body_rows.saturating_sub(1)
    } else {
        body_rows
    }
}

/// The largest meaningful scroll for `body_rows` visible rows.
pub fn max_scroll(rows: &[InspectorRow], width: u16, body_rows: u16) -> u16 {
    let total = lay_out(rows, width).len();
    let visible = content_rows(total, usize::from(body_rows));
    u16::try_from(total.saturating_sub(visible)).unwrap_or(u16::MAX)
}

/// The key-hint row, which changes with the screen mode.
pub fn hints(split: bool, screen: HubScreen, narrow_detail: bool) -> String {
    let key = match (screen, split, narrow_detail) {
        (HubScreen::Dialog, _, _) => "shell.board.hub_hint_dialog",
        (HubScreen::Detail, _, _) => "shell.board.hub_hint_detail",
        (HubScreen::Roster, true, _) => "shell.board.hub_hint_roster_split",
        (HubScreen::Roster, false, true) => "shell.board.hub_hint_narrow_detail",
        (HubScreen::Roster, false, false) => "shell.board.hub_hint_narrow_roster",
    };
    aish_i18n::t(key)
}

/// The dialog's hint for an agent in `state`.
///
/// A live session can take another message, so the hint names the key. A finished
/// one cannot, so naming `i` there would be a key that does nothing — and a person
/// who pressed it would be told only that the worker is gone.
pub fn dialog_hints(state: SessionState) -> String {
    match state {
        SessionState::Listening => aish_i18n::t("shell.board.hub_hint_dialog_live"),
        _ => aish_i18n::t("shell.board.hub_hint_dialog"),
    }
}

/// Whether the hub is drawn as two columns at `width`.
pub fn split(width: u16) -> bool {
    width >= SPLIT_MIN_WIDTH
}

/// The roster column's width in split mode, clamped so the inspector keeps its
/// minimum and the roster never drops below its own.
pub fn roster_width(width: u16) -> u16 {
    let target = width * ROSTER_SHARE / 100;
    let max = width.saturating_sub(DETAIL_MIN_WIDTH);
    target.clamp(ROSTER_MIN_WIDTH.min(max), max)
}

/// The inspector's text column width for a terminal `width`.
///
/// Shared with the painter so the two cannot disagree: the painter indents two
/// cells inside the column and stops one cell before its right border, and a
/// scroll bound computed from a different span would let `PgDn` bank rows that
/// never appear.
pub fn inspector_text_width(width: u16) -> u16 {
    // `text_x = column_left + 2`, `text_end = column_right - 1`.
    let (left, right) = if split(width) {
        (
            roster_width(width).saturating_sub(1),
            width.saturating_sub(1),
        )
    } else {
        (0, width.saturating_sub(1))
    };
    let text_x = left.saturating_add(2);
    let text_end = right.saturating_sub(1);
    text_end.saturating_sub(text_x).max(4)
}

/// The dialog's text column width for a terminal `width`.
///
/// The dialog has no roster beside it, so it gets the whole screen: measuring
/// it with [`inspector_text_width`] would reserve a column that is not drawn
/// and wrap the conversation a third narrower than it needs.
pub fn dialog_text_width(width: u16) -> u16 {
    // `text_x = 2` from the frame's left border, one cell clear of the right.
    width.saturating_sub(4).max(4)
}

/// `PgUp` / `PgDn` step in entries.
pub fn page_step() -> isize {
    PAGE as isize
}
