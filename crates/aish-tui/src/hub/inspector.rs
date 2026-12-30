use super::roster::{can_revive, can_stop};
use super::{Hub, TOOL_TAIL};
use crate::state::{SessionRow, SessionState, ToolCallRow};
use aish_core::{BlockKind, OutputBlock};
use aish_md_render::{MdLine, MdSpan, MdStyle};

/// One inspector row: neutral styled spans, already classified for tone.
///
/// The spans are [`aish_md_render::MdSpan`], the same vocabulary the markdown
/// renderer emits, so a paragraph's inline emphasis survives into the panel
/// without a second style enum. Row-level tone stays in [`RowKind`]: a span
/// says *what it is* (`bold`, a code quote), the kind says *how the row is
/// coloured* (a tool call is accent, a failure is error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectorRow {
    /// The styled runs to paint, wrapped to the column budget by [`lay_out`].
    pub spans: Vec<MdSpan>,
    /// How the row is emphasised.
    pub kind: RowKind,
    /// Left indent, in cells.
    pub indent: u16,
}

/// How one inspector row is emphasised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A section heading (`Task`, `Usage`, …).
    Heading,
    /// A body value.
    Body,
    /// A de-emphasised value (a timestamp, a missing reading).
    Dim,
    /// A blank separator row.
    Blank,
    /// The model's reasoning, drawn dim.
    Thinking,
    /// What the person asked for, drawn as its own speaker.
    ///
    /// The request half of the conversation. It gets a speaker label rather
    /// than a tone of its own so the transcript reads as a dialog: the accent
    /// would put it in the same visual class as a tool call, which is a
    /// different kind of thing.
    User,
    /// A tool call opener, drawn in the accent colour.
    Tool,
    /// A tool result; `Ok`/`Error` by the call's outcome, `Dim` when unknown.
    ToolResult { ok: Option<bool> },
    /// The row that closes a tool card (`╰─ ✔ bash done`).
    ///
    /// Its own kind because it is the only row that is both a tool row and a
    /// status: drawing it as `Tool` would put the completion in the accent
    /// colour, which is the colour of a call that is *starting*.
    ToolEnd { ok: Option<bool> },
    /// A code line from a fenced block, drawn coral.
    Code,
}

impl InspectorRow {
    fn heading(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Heading,
            indent: 0,
        }
    }

    fn body(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Body,
            indent: 2,
        }
    }

    fn dim(text: impl Into<String>) -> Self {
        Self {
            spans: vec![MdSpan::plain(text)],
            kind: RowKind::Dim,
            indent: 2,
        }
    }

    fn blank() -> Self {
        Self {
            spans: Vec::new(),
            kind: RowKind::Blank,
            indent: 0,
        }
    }

    /// A row of already-styled spans.
    fn styled(spans: Vec<MdSpan>, kind: RowKind, indent: u16) -> Self {
        Self {
            spans,
            kind,
            indent,
        }
    }

    /// The row's visible text, indent excluded.
    ///
    /// The painter reads [`InspectorRow::spans`]; tests and anything that only
    /// cares what a row says read this.
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// The inspector's sections, top to bottom (§2.2).
///
/// `blocks` is the structured transcript for this agent (thinking, tool calls,
/// results, markdown prose, status lines), newest last; `output` is the plain
/// line ring that predates it. The two exist because a worker may predate the
/// block channel: when `blocks` is empty the section falls back to the old
/// every-line-dim rendering, so an old daemon's output reads exactly as it did
/// before. `text_width` is the column the OUTPUT section will be wrapped to, so
/// markdown prose can be rendered at the right measure instead of a fixed one.
///
/// Both come from the shell, not the snapshot, which is why they are
/// parameters.
pub fn inspector(
    row: Option<&SessionRow>,
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
    expanded: &[(String, u64, String)],
    result: Option<&crate::state::SessionResult>,
) -> Vec<InspectorRow> {
    let Some(row) = row else {
        return vec![
            InspectorRow::heading(aish_i18n::t("shell.board.no_agent_selected")),
            InspectorRow::dim(aish_i18n::t("shell.board.pick_agent")),
        ];
    };
    let mut rows = vec![
        InspectorRow::heading(format!("{} · {}", row.id, label_backend(row))),
        // The row's own label, so the inspector names the same work the
        // SESSIONS column does — a `◆ 待验收` here would otherwise be the one
        // place the person cannot see what is waiting for them.
        InspectorRow::body(format!(
            "{} · {}{}",
            row.state_label(),
            ctx_text(row),
            idle_text(row)
        )),
    ];

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t("shell.board.sec_task")));
    rows.push(InspectorRow::body(if row.task.is_empty() {
        "—".to_string()
    } else {
        row.task.clone()
    }));

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_current",
    )));
    rows.push(InspectorRow::body(current_text(row)));

    if let Some(result) = result {
        if !result.acceptance.is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_acceptance",
            )));
            for (index, criterion) in result.acceptance.iter().enumerate() {
                rows.push(InspectorRow::body(format!(
                    "{}. {}",
                    index + 1,
                    criterion.trim()
                )));
            }
        }
        if !result.artifacts.is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_artifacts",
            )));
            for path in &result.artifacts {
                rows.push(InspectorRow::body(format!("• {}", path.trim())));
            }
        }
        if !result.body.trim().is_empty() {
            rows.push(InspectorRow::blank());
            rows.push(InspectorRow::heading(aish_i18n::t(
                "shell.board.sec_result",
            )));
            for line in result.body.lines() {
                if line.trim().is_empty() {
                    rows.push(InspectorRow::blank());
                } else {
                    rows.push(InspectorRow::body(line.to_string()));
                }
            }
        }
    }

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t("shell.board.sec_tools")));
    // A session restored from the store has no live tool ring, but its
    // transcript still names every call: an empty `Tools` directly above a full
    // `Output` reads as a bug. The calls come from the same blocks the section
    // below paints, so the two can never disagree.
    let restored: Vec<&OutputBlock> = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::ToolCall)
        .collect();
    if row.tools.is_empty() && !restored.is_empty() {
        let start = restored.len().saturating_sub(TOOL_TAIL);
        for call in &restored[start..] {
            rows.push(InspectorRow::body(format!(
                "• {} {}",
                call.tool,
                crate::view::clock_at_secs(call.at)
            )));
        }
    } else if row.tools.is_empty() {
        rows.push(InspectorRow::dim("—"));
    } else {
        let recent: Vec<&ToolCallRow> = row.tools.iter().rev().take(TOOL_TAIL).rev().collect();
        for call in recent {
            rows.push(InspectorRow::body(tool_text(call)));
        }
    }

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_output",
    )));
    rows.extend(transcript_rows(blocks, output, text_width, expanded));

    rows.push(InspectorRow::blank());
    rows.push(InspectorRow::heading(aish_i18n::t(
        "shell.board.sec_actions",
    )));
    rows.push(InspectorRow::dim(action_hints(row.state)));

    rows
}

/// The dialog screen's rows: the conversation and nothing else.
///
/// [`inspector`] spends its first sections on metadata (task, current work,
/// tool list, actions), which is what the roster's side column is for. This
/// keeps only the identity line a reader needs to know whose conversation it
/// is, then the transcript — so a long exchange gets the whole screen.
pub fn dialog(
    row: Option<&SessionRow>,
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    let Some(row) = row else {
        return vec![
            InspectorRow::heading(aish_i18n::t("shell.board.no_agent_selected")),
            InspectorRow::dim(aish_i18n::t("shell.board.pick_agent")),
        ];
    };
    // One header row instead of three: a dialog is read top to bottom, and the
    // frame title already names the agent — repeating it, its state and a blank
    // line spent a fifth of a short terminal on nothing. What stays is what the
    // title cannot say: the state, the context depth, and how long it has been
    // quiet.
    let mut rows = vec![InspectorRow::body(format!(
        "{} · {}{}",
        row.state_label(),
        ctx_text(row),
        idle_text(row)
    ))];
    rows.push(InspectorRow::blank());
    let transcript = transcript_rows(blocks, output, text_width, expanded);
    // An empty conversation says what to do about it. A bare `—` reads as a
    // rendering failure, and the one thing a person in a dialog wants to know
    // is how to start one.
    if transcript.len() == 1 && transcript[0].text() == "—" {
        rows.push(InspectorRow::dim(aish_i18n::t("shell.board.dialog_empty")));
    } else {
        rows.extend(transcript);
    }
    rows
}

/// The transcript rows, shared by [`inspector`] and [`dialog`].
///
/// One function so the two screens cannot drift: a dialog that rendered a
/// tool card differently from the inspector beside it would be the same
/// conversation shown two ways.
fn transcript_rows(
    blocks: &[OutputBlock],
    output: &[String],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    if blocks.is_empty() && output.is_empty() {
        vec![InspectorRow::dim("—")]
    } else if blocks.is_empty() {
        // Pre-block worker: the old rendering, one dim line each.
        output
            .iter()
            .map(|line| InspectorRow::dim(line.clone()))
            .collect()
    } else {
        output_rows(blocks, text_width, expanded)
    }
}

/// A card head with its clock in the fixed gutter to its left.
///
/// The gutter is padded, not trimmed, so every card in a run has its content on
/// the same column whether or not it has a clock to show: a worker whose blocks
/// predate `at` gets blank cells where a newer one gets `HH:MM`, and the two
/// still align. An unknown time (`at == 0`, or a clock the platform refuses to
/// format) draws nothing rather than `00:00`.
fn stamped(head: &str, at: u64) -> Vec<MdSpan> {
    let clock = if at == 0 {
        String::new()
    } else {
        crate::view::clock_at_secs(at)
    };
    let pad = STAMP_GUTTER.saturating_sub(display_width(&clock) + 1);
    let mut spans = vec![MdSpan::styled(
        format!("{}{clock} ", " ".repeat(pad)),
        aish_md_render::MdStyle::Dim,
    )];
    spans.push(MdSpan::plain(head.to_string()));
    spans
}

/// A translated line with its `{n}` count substituted.
fn t_count(key: &str, value: usize) -> String {
    let mut args = std::collections::HashMap::new();
    args.insert("n".to_string(), value.to_string());
    aish_i18n::t_with_args(key, &args)
}

/// How many result lines a tool card shows before its own fold line.
///
/// The PTY card's height, from the shared constant, so the same output is
/// folded to the same height in both places. The ring still keeps
/// [`aish_core::TOOL_RESULT_LINES`], which is what an unfolded card has to
/// show.
pub(super) const RESULT_KEEP: usize = aish_core::TOOL_RESULT_LINES_SHOWN;
/// Most recent tool cards the transcript paints in full.
///
/// Five, not eight: a card is now a head, two result lines, a fold line and a
/// close row — the PTY card's five rows — so eight of them is forty rows in a
/// panel that holds thirty. Five keeps the turn inside the same bound it has
/// always had, and every card in it reads as its own step; the rest stay
/// counted in the `… N earlier steps` row and on the LOG page.
pub(super) const TOOL_KEEP: usize = 5;
/// Wrapped rows a status line may take: it is a note, not a paragraph.
const STATUS_ROWS: usize = 1;
/// Indent of a tool card's result lines, and of rendered prose.
const OUTPUT_INDENT: u16 = 2;
/// Cells a card's timestamp gutter occupies before its content.
///
/// The gutter is what keeps a tool call and its result on one vertical axis:
/// with the clock right-aligned in a fixed column, a `→ bash` head and the
/// lines it produced line up on the same left edge, and a run of cards reads
/// as a sequence of steps rather than a wall of text. `HH:MM` is five cells;
/// the sixth is the gap that stops the clock touching the tool name.
const STAMP_GUTTER: usize = 6;
/// Cells the mid rail occupies before content: `│` plus three spaces.
///
/// The PTY card writes `│   output`, so the content starts four cells in.
const RAIL_WIDTH: usize = 4;
/// The rail a tool card's content hangs off, as the PTY card draws it.
///
/// `aish-shell` boxes a tool call as `╭─ ❯ bash (args)` / `│   output` /
/// `╰─ ✔ bash done`. The hub drew the same transcript with a bare `→` and no
/// rail, so the same person read two different card grammars in one program.
/// These are the shell's glyphs verbatim (`theme::TOOL_BOX_*`, `TOOL_PREFIX`,
/// `ICON_SUCCESS`/`ICON_ERROR`) rather than lookalikes: a copy that differs by
/// one character is a second convention, not a shared one.
const RAIL_TOP: &str = "╭─";
const RAIL_MID: &str = "│";
const RAIL_BOT: &str = "╰─";
/// The prompt glyph that opens a card, and the two that close it.
const CARD_OPEN: &str = "❯";
const ICON_OK: &str = "✔";
const ICON_BAD: &str = "✘";

/// The speaker label a request is drawn under.
///
/// Lower case like the CHAT pane's `you` (`crate::state::Who::label`), so the
/// hub's transcript and the console's timeline name the person the same way.
pub(super) const USER_LABEL: &str = "you";

/// The OUTPUT section's rows, one per structured block.
///
/// Consecutive thinking blocks are one region, not one block each: the model
/// streams reasoning in many small deltas, so the "last N lines" budget has to
/// span the whole run rather than be spent per delta.
pub(super) fn output_rows(
    blocks: &[OutputBlock],
    text_width: u16,
    expanded: &[(String, u64, String)],
) -> Vec<InspectorRow> {
    let mut rows = Vec::new();
    let width = usize::from(text_width.saturating_sub(OUTPUT_INDENT).max(4));
    // The thinking blocks of the region being accumulated, so the folded label
    // can say how much it hides and `e` can unfold exactly these.
    let mut thinking: Vec<String> = Vec::new();
    let mut thinking_blocks: Vec<&OutputBlock> = Vec::new();
    let flush_thinking = |rows: &mut Vec<InspectorRow>,
                          thinking: &mut Vec<String>,
                          blocks: &mut Vec<&OutputBlock>| {
        if thinking.is_empty() {
            return;
        }
        // Folded unless every block of the region was unfolded. A region is
        // folded as a unit: the model's reasoning is one train of thought, and
        // unfolding half of it would show a paragraph with no beginning.
        let open = !blocks.is_empty()
            && blocks
                .iter()
                .all(|block| expanded.contains(&Hub::card_key(block)));
        if open {
            for line in thinking.drain(..) {
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(line)],
                    RowKind::Thinking,
                    OUTPUT_INDENT,
                ));
            }
        } else {
            // One line, named, with the size it hides. The budget used to be
            // counted in source lines and kept the last six — but reasoning is
            // a paragraph with almost no newlines, so six source lines cost
            // nothing and the whole thing was painted, wrapped to three or four
            // screen rows each.
            let hidden = thinking.len();
            rows.push(InspectorRow::styled(
                vec![MdSpan::plain(format!(
                    "▸ {} {}",
                    aish_i18n::t("shell.board.output_thinking"),
                    t_count("shell.board.output_more_lines", hidden)
                ))],
                RowKind::Dim,
                OUTPUT_INDENT,
            ));
            thinking.clear();
        }
        blocks.clear();
    };

    // Older tool cards collapse into one counted row. A thirteen-call turn
    // costs about eighty rows painted, which is a page and a half for a panel
    // a person watches while the worker runs; what they read is the last few
    // steps. The count keeps the rest traceable, and the LOG page still holds
    // one line per event for the full history.
    let calls: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.kind == BlockKind::ToolCall)
        .map(|(index, _)| index)
        .collect();
    let collapsed_upto = if calls.len() > TOOL_KEEP {
        calls[calls.len() - TOOL_KEEP]
    } else {
        0
    };
    let mut summary: Option<InspectorRow> = None;
    if collapsed_upto > 0 {
        let mut names: Vec<(&str, usize)> = Vec::new();
        for block in blocks.iter().take(collapsed_upto) {
            if block.kind != BlockKind::ToolCall {
                continue;
            }
            match names.iter_mut().find(|(name, _)| *name == block.tool) {
                Some((_, count)) => *count += 1,
                None => names.push((block.tool.as_str(), 1)),
            }
        }
        let tools = names
            .iter()
            .map(|(name, count)| format!("{name} ×{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        let hidden: usize = names.iter().map(|(_, count)| count).sum();
        let mut args = std::collections::HashMap::new();
        args.insert("n".to_string(), hidden.to_string());
        args.insert("tools".to_string(), tools);
        summary = Some(InspectorRow::styled(
            vec![MdSpan::plain(aish_i18n::t_with_args(
                "shell.board.output_steps_hidden",
                &args,
            ))],
            RowKind::Dim,
            OUTPUT_INDENT,
        ));
    }
    let mut summarised = false;

    for (index, block) in blocks.iter().enumerate() {
        if index < collapsed_upto
            && matches!(block.kind, BlockKind::ToolCall | BlockKind::ToolResult)
        {
            if !summarised {
                if let Some(row) = summary.take() {
                    rows.push(row);
                }
                summarised = true;
            }
            continue;
        }
        if block.kind != BlockKind::Thinking {
            flush_thinking(&mut rows, &mut thinking, &mut thinking_blocks);
        }
        match block.kind {
            BlockKind::Thinking => {
                for line in block.text.lines() {
                    thinking.push(line.to_string());
                }
                thinking_blocks.push(block);
            }
            BlockKind::ToolCall => {
                // Folded, the row names the tool and nothing else; the command
                // it ran is in the expanded card. `elide_middle` used to squeeze
                // the whole command onto this one line, which produced a row
                // like `→ bash · omp --help | sed -n '/CO…"exit=${PIPESTATUS[0]}"`
                // — unreadable, and with no way to see the rest.
                let open = expanded.contains(&Hub::card_key(block));
                // The PTY card's head: `╭─ ❯ bash (command)`. Folded, the
                // command is elided rather than dropped — a card that says
                // only `❯ bash` leaves the reader guessing which of four
                // calls it is, and the full text is one `e` away.
                let args = if block.text.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", block.text)
                };
                let head = if block.tool.is_empty() {
                    format!("{CARD_OPEN} {}{args}", block.text)
                } else {
                    format!("{CARD_OPEN} {}{args}", block.tool)
                };
                // Unfolded rows are wrapped by `lay_out` rather than cut: a
                // command broken across rows still reads as one command.
                let head = if open {
                    head
                } else {
                    elide_cells(&head, width.saturating_sub(STAMP_GUTTER), 1)
                };
                rows.push(InspectorRow::styled(
                    stamped(&format!("{RAIL_TOP} {head}"), block.at),
                    RowKind::Tool,
                    OUTPUT_INDENT,
                ));
            }
            BlockKind::ToolResult => {
                let lines: Vec<&str> = block.text.lines().collect();
                let open = expanded.contains(&Hub::card_key(block));
                let shown = if open {
                    lines.len()
                } else {
                    lines.len().min(RESULT_KEEP)
                };
                // The rail indents the content, so the result lines sit at the
                // same column the head's text starts on: the card is one shape,
                // not a head with a paragraph under it.
                let rail_indent = OUTPUT_INDENT + STAMP_GUTTER as u16;
                let body = width
                    .saturating_sub(STAMP_GUTTER)
                    .saturating_sub(RAIL_WIDTH);
                for line in &lines[..shown] {
                    // Unfolded rows are wrapped by `lay_out`: a long result
                    // line must be readable, not cut at the panel width.
                    let text = if open {
                        format!("{RAIL_MID}   {line}")
                    } else {
                        format!("{RAIL_MID}   {}", elide_cells(line, body, 1))
                    };
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(text)],
                        RowKind::ToolResult { ok: block.ok },
                        rail_indent,
                    ));
                }
                if open {
                    if block.truncated {
                        let mut note = format!(
                            "{RAIL_MID}   {}",
                            aish_i18n::t("shell.board.output_truncated")
                        );
                        if !block.offload_paths.is_empty() {
                            note.push_str(&format!(
                                " ─── {}: {}",
                                aish_i18n::t("shell.board.output_full"),
                                block.offload_paths.join(", ")
                            ));
                        }
                        rows.push(InspectorRow::styled(
                            vec![MdSpan::plain(note)],
                            RowKind::Dim,
                            rail_indent,
                        ));
                    }
                } else {
                    // The raw total can include wrapper lines the stored text
                    // never had. Only trust it when the block is truncated and
                    // the card already hides whole stored lines; otherwise the
                    // stored line count is the truth.
                    let stored = lines.len();
                    let hidden = if block.truncated && stored > RESULT_KEEP {
                        block
                            .total_lines
                            .map(|total| total.max(stored).saturating_sub(shown))
                            .unwrap_or(0)
                    } else if !block.truncated {
                        stored.saturating_sub(shown)
                    } else {
                        0
                    };
                    if block.truncated || hidden > 0 {
                        // The PTY card's fold line, with the same wording and
                        // the same `───` rule before the key.
                        let what = if block.truncated {
                            if hidden > 0 {
                                format!(
                                    "{} ({hidden} {})",
                                    aish_i18n::t("shell.board.output_truncated"),
                                    aish_i18n::t("shell.board.output_hidden_lines")
                                )
                            } else {
                                aish_i18n::t("shell.board.output_truncated")
                            }
                        } else {
                            format!(
                                "{hidden} {}",
                                aish_i18n::t("shell.board.output_hidden_lines")
                            )
                        };
                        rows.push(InspectorRow::styled(
                            vec![MdSpan::plain(format!(
                                "{RAIL_MID}   {}{what} ─── {}",
                                aish_i18n::t("shell.board.output_hidden_prefix"),
                                aish_i18n::t("shell.board.output_expand_hint")
                            ))],
                            RowKind::Dim,
                            rail_indent,
                        ));
                    }
                }
                // Close the card with the PTY card's completion row, so a run
                // of calls reads as a sequence of finished steps. `ok` is the
                // call's own outcome; `None` (an old worker that never reported
                // one) closes with the tool name and no claim about success.
                let (icon, status) = match block.ok {
                    Some(true) => (ICON_OK, aish_i18n::t("shell.board.tool_done")),
                    Some(false) => (ICON_BAD, aish_i18n::t("shell.board.tool_failed")),
                    None => ("·", aish_i18n::t("shell.board.tool_ended")),
                };
                let name = if block.tool.is_empty() {
                    aish_i18n::t("shell.board.tool_unknown")
                } else {
                    block.tool.clone()
                };
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(format!("{RAIL_BOT} {icon} {name} {status}"))],
                    RowKind::ToolEnd { ok: block.ok },
                    rail_indent,
                ));
            }
            BlockKind::User => {
                // The request, as the person wrote it: plain text on its own
                // lines, under a speaker label. Markdown is not applied — a
                // prompt that happens to contain `*` or a backtick is not
                // asking to be typeset, and rendering it would let a prompt
                // forge emphasis in the transcript.
                rows.push(InspectorRow::styled(
                    vec![MdSpan::plain(format!("{USER_LABEL} "))],
                    RowKind::User,
                    OUTPUT_INDENT,
                ));
                for line in block.text.lines() {
                    rows.push(InspectorRow::styled(
                        vec![MdSpan::plain(line.to_string())],
                        RowKind::User,
                        OUTPUT_INDENT.saturating_add(2),
                    ));
                }
            }
            BlockKind::Text => {
                for line in aish_md_render::render_blocks(&block.text, width) {
                    // A markdown blank line is a separator, not content: it
                    // must not draw a stray indent on an empty row.
                    if line.spans.iter().all(|span| span.text.trim().is_empty()) {
                        if !rows.last().is_some_and(|row| row.kind == RowKind::Blank) {
                            rows.push(InspectorRow::blank());
                        }
                        continue;
                    }
                    let kind = md_row_kind(&line);
                    let indent = OUTPUT_INDENT.saturating_add(line.indent);
                    rows.push(InspectorRow::styled(line.spans, kind, indent));
                }
            }
            BlockKind::Status => {
                rows.push(InspectorRow::dim(elide_cells(
                    &block.text,
                    width,
                    STATUS_ROWS,
                )));
            }
        }
    }
    flush_thinking(&mut rows, &mut thinking, &mut thinking_blocks);
    rows
}

/// `text` cut to at most `rows` wrapped rows of `budget` cells.
///
/// A status line is a note the panel carries, not a paragraph: the full text is
/// in the LOG page and the offload file.
fn elide_cells(text: &str, budget: usize, rows: usize) -> String {
    let allow = budget.saturating_mul(rows.max(1));
    if text.chars().count() <= allow && display_width(text) <= allow {
        return text.to_string();
    }
    let mut out = take_cells(text, allow.saturating_sub(1));
    out.push('…');
    out
}

/// The longest prefix of `text` that fits in `budget` cells.
fn take_cells(text: &str, budget: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let advance = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + advance > budget {
            break;
        }
        used += advance;
        out.push(ch);
    }
    out
}

/// How many display cells `text` occupies on one row.
pub(super) fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

/// The row kind for a rendered markdown line: a code line is coral, a heading
/// is bold body text, everything else is prose.
fn md_row_kind(line: &MdLine) -> RowKind {
    if line
        .spans
        .iter()
        .all(|span| matches!(span.style, MdStyle::CodeBlock))
        && !line.spans.is_empty()
    {
        RowKind::Code
    } else if line
        .spans
        .iter()
        .any(|span| matches!(span.style, MdStyle::Heading(_)))
    {
        RowKind::Heading
    } else {
        RowKind::Body
    }
}

/// The backend column, `—` when nothing has run yet.
fn label_backend(row: &SessionRow) -> String {
    if row.backend.is_empty() {
        "—".to_string()
    } else {
        row.backend.clone()
    }
}

/// The context reading, `usage —` when the shell reported none.
fn ctx_text(row: &SessionRow) -> String {
    if row.ctx_percent <= 0.0 {
        "usage —".to_string()
    } else {
        format!("ctx {:.0}%", row.ctx_percent * 100.0)
    }
}

/// The idle suffix, empty when the agent is not idle.
fn idle_text(row: &SessionRow) -> String {
    if row.state == SessionState::Idle && !row.idle.is_empty() {
        format!(" · idle {}", row.idle)
    } else {
        String::new()
    }
}

/// What the agent is doing right now, in the reference's wording.
fn current_text(row: &SessionRow) -> String {
    match row.state {
        SessionState::Running => {
            if row.tool.is_empty() {
                "thinking".to_string()
            } else {
                row.tool.clone()
            }
        }
        // The three "a person is needed" labels come from the row, so the
        // inspector and the SESSIONS column cannot disagree about what a wait
        // is about — including the ticket a review row is waiting on.
        SessionState::Waiting | SessionState::Answer | SessionState::Review => row.state_label(),
        SessionState::Listening => row.state_label(),
        SessionState::Idle => "idle".to_string(),
        SessionState::Done => "✓ done".to_string(),
        SessionState::Failed => "✗ failed".to_string(),
    }
}

/// One tool call: `✓ read_file 14:05`.
fn tool_text(call: &ToolCallRow) -> String {
    let glyph = match call.ok {
        None => '⠋',
        Some(true) => '✓',
        Some(false) => '✗',
    };
    if call.at.is_empty() {
        format!("{glyph} {}", call.name)
    } else {
        format!("{glyph} {} {}", call.name, call.at)
    }
}

/// The action line: which keys apply to this lifecycle state.
///
/// `d` is always offered: deleting a running session is allowed (the supervisor
/// cancels the turn first), and a settled one has nothing else left to do with
/// it. `r` and `x` depend on the lifecycle, so the line says what the row in
/// front of the person can actually do.
fn action_hints(state: SessionState) -> String {
    let mut keys: Vec<String> = Vec::new();
    if can_revive(state) {
        keys.push(aish_i18n::t("shell.board.act_revive"));
    }
    if can_stop(state) {
        keys.push(aish_i18n::t("shell.board.act_stop"));
    }
    keys.push(aish_i18n::t("shell.board.act_delete"));
    keys.join("   ")
}
