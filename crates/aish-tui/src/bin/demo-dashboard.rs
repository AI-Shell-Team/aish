//! Demo B — "dashboard": a fixed three-zone layout, drawn directly.
//!
//! Top: every ticket as a compact always-visible row (state visible without
//! selection). Bottom-left: the selected ticket's detail. Bottom-right: its
//! live output. Optimized for monitoring several workers at once.

use aish_tui::screen::{Cell, CellStyle, Screen};
use aish_tui::workspace::{AgentLine, AgentState, Palette, Tone};
use std::io::{self, Write};

fn line(
    id: &str,
    worker: &str,
    title: &str,
    state: AgentState,
    activity: &str,
    elapsed: &str,
) -> AgentLine {
    AgentLine {
        id: id.to_string(),
        worker: worker.to_string(),
        retryable: state == AgentState::Waits(WaitKind::Blocked),
        name: title.to_string(),
        needs_attention: matches!(state, AgentState::Waits(_)),
        goal: String::new(),
        state,
        activity: activity.to_string(),
        elapsed: elapsed.to_string(),
    }
}

use aish_tui::workspace::WaitKind;

fn sample() -> Vec<AgentLine> {
    vec![
        line(
            "tk-2",
            "claude",
            "rotate the tokens",
            AgentState::Waits(WaitKind::Answer),
            "Trust this folder? [y/N]",
            "1:03",
        ),
        line(
            "tk-1",
            "aish",
            "split the auth module",
            AgentState::Running,
            "edit_file src/auth.rs",
            "0:42",
        ),
        line(
            "tk-5",
            "codex",
            "port the CLI flags",
            AgentState::Running,
            "reading main.rs",
            "0:11",
        ),
        line(
            "tk-4",
            "omp",
            "remove the legacy branch",
            AgentState::Done,
            "branch removed; 2 files",
            "0:08",
        ),
        line(
            "tk-3",
            "—",
            "write the release notes",
            AgentState::Queued,
            "",
            "—",
        ),
        line(
            "tk-6",
            "aish",
            "update the docs",
            AgentState::Waits(WaitKind::Failed),
            "clone failed: auth required",
            "3:20",
        ),
    ]
}

const OUTPUT: &[&str] = &[
    "[worker] start: split the auth module",
    "read_file src/auth.rs",
    "  → 412 lines, 3 provider blocks",
    "edit_file src/auth.rs hunk 1/3   ✓",
    "edit_file src/auth.rs hunk 2/3   ✓",
    "edit_file src/auth.rs hunk 3/3   ✓",
    "glob src/auth/**",
    "  → 4 files reference the old token",
    "edit_file src/session.rs hunk 1/2 ✓",
    "cargo test -p auth…",
    "  14 passed; 0 failed (2.3s)",
];

fn main() -> io::Result<()> {
    let palette = Palette::default_palette();
    let (width, height) = crossterm::terminal::size()
        .map(|(w, h)| (w.max(80), h.max(20)))
        .unwrap_or((100, 30));
    let (w, h) = (width, height);
    let mut screen = Screen::new(w, h);
    let agents = sample();
    let selected = 1usize; // tk-1

    let st = |tone: Tone, bold: bool| -> CellStyle {
        let s = tone.style(&palette);
        if bold {
            s.bolded()
        } else {
            s
        }
    };

    // Title bar
    screen.put(0, 0, "aish · auth-refresh", &st(Tone::Bright, true));
    screen.put_right(
        w - 1,
        0,
        "2 running · 1 needs you · 12:07",
        &st(Tone::Dim, false),
    );
    screen.put(0, 1, &"─".repeat(w as usize), &st(Tone::Chrome, false));

    // Zone split: list rows 2..55% of the body, detail+output below. The
    // shares match the panel's (`workspace::LIST_SHARE`, 45% detail deck).
    let list_top = 2usize as u16;
    let list_bottom = 2 + (h - 3) * 55 / 100;
    let split_row = list_bottom;

    // ── Zone 1: full-width ticket rows (always all visible) ──
    screen.put(0, list_top, " TICKETS", &st(Tone::Chrome, true));
    for (index, agent) in agents.iter().enumerate() {
        let row = list_top + 1 + index as u16;
        if row >= list_bottom {
            break;
        }
        let sel = index == selected;
        let marker = if sel { "▸" } else { " " };
        let glyph = agent.state.glyph();
        let tone = agent.state.tone();
        let left = format!(
            "{marker} {glyph} {:<6} {:<34} {:<8} {:<14} {:>5}",
            agent.id,
            agent.name,
            agent.worker,
            agent.state.phrase(),
            agent.elapsed
        );
        screen.put(0, row, &truncate(&left, w as usize - 1), &st(tone, sel));
        if sel {
            // A soft accent bar on the selected row.
            for col in 0..w {
                if let Some(cell) = screen.cell(col, row) {
                    if let Some((r, g, b)) = cell.fg {
                        let _ = (r, g, b);
                    }
                }
            }
        }
    }

    // Split line
    screen.put(
        0,
        split_row,
        &"─".repeat(w as usize),
        &st(Tone::Chrome, false),
    );

    // ── Zone 2: detail (left 45%) + output (right 55%) ──
    let detail_w = (w * 45 / 100) as usize;
    let body_top = split_row as usize + 1;

    let sel = &agents[selected];
    screen.put(0, split_row + 1, " DETAIL", &st(Tone::Chrome, true));
    screen.put(
        detail_w as u16,
        split_row + 1,
        " OUTPUT · live",
        &st(Tone::Chrome, true),
    );
    screen.put(
        detail_w as u16 - 1,
        split_row + 1,
        "│",
        &st(Tone::Chrome, false),
    );
    for row in body_top as u16..h {
        screen.put(detail_w as u16 - 1, row, "│", &st(Tone::Chrome, false));
    }

    // detail fields
    let fields: Vec<(&str, String)> = vec![
        ("id", sel.id.clone()),
        (
            "worker",
            if sel.worker.is_empty() {
                "—".into()
            } else {
                sel.worker.clone()
            },
        ),
        ("state", sel.state.phrase().to_string()),
        ("elapsed", sel.elapsed.clone()),
        ("activity", sel.activity.clone()),
    ];
    for (index, (label, value)) in fields.iter().enumerate() {
        let row = body_top as u16 + 1 + index as u16;
        if row >= h {
            break;
        }
        screen.put(1, row, label, &st(Tone::Dim, false));
        screen.put(
            11,
            row,
            &truncate(value, detail_w - 13),
            &st(Tone::Bright, false),
        );
    }
    // controls
    let controls = "a answer   s say   r retry   x stop";
    let ctrl_row = h - 2;
    screen.put(1, ctrl_row, controls, &st(Tone::Accent, false));

    // output lines (right zone)
    for (index, text) in OUTPUT.iter().enumerate() {
        let row = body_top as u16 + 1 + index as u16;
        if row >= h - 1 {
            break;
        }
        screen.put(detail_w as u16 + 1, row, text, &st(Tone::Bright, false));
    }
    // live cursor on the last output line
    let last_row = body_top as u16 + OUTPUT.len() as u16;
    if last_row < h - 1 {
        screen.put(detail_w as u16 + 1, last_row, "▌", &st(Tone::Accent, true));
    }

    // footer
    screen.put(0, h - 1, &"─".repeat(w as usize), &st(Tone::Chrome, false));
    screen.put(
        0,
        h - 1,
        " ↑↓ select  ⏎ expand  a answer  s say  r retry  x×2 stop  o output  q close",
        &st(Tone::Dim, false),
    );

    let mut out = io::stdout();
    out.write_all(b"\x1b[2J\x1b[H")?;
    for row in 0..h {
        let mut line = String::new();
        for col in 0..w {
            if let Some(cell) = screen.cell(col, row) {
                if cell.continuation {
                    continue;
                }
                line.push_str(&cell_sgr(cell));
                line.push_str(&cell.ch);
            }
        }
        line.push_str("\x1b[0m");
        writeln!(out, "{line}")?;
    }
    out.flush()
}

fn truncate(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

fn cell_sgr(cell: &Cell) -> String {
    let mut s = String::new();
    if let Some((r, g, b)) = cell.fg {
        s.push_str(&format!("\x1b[38;2;{r};{g};{b}m"));
    }
    if let Some((r, g, b)) = cell.bg {
        s.push_str(&format!("\x1b[48;2;{r};{g};{b}m"));
    }
    if cell.bold {
        s.push_str("\x1b[1m");
    }
    s
}
