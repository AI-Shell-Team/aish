//! Demo C — "stream": output-first layout, drawn directly.
//!
//! Left 62%: the selected ticket's live output — the thing you watch.
//! Right 38%: the ticket list (compact) and the selected ticket's controls.
//! Optimized for "delegate, then watch it work".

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
    "edit_file src/token.rs hunk 1/1",
    "  ✓ applied",
    "re-running cargo test…",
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
    let sel = &agents[selected];
    screen.put(
        0,
        0,
        &format!(
            "aish · {} · {} · {}",
            sel.name,
            sel.worker,
            sel.state.phrase()
        ),
        &st(Tone::Bright, true),
    );
    screen.put_right(w - 1, 0, "0:42 · 12:07", &st(Tone::Dim, false));
    screen.put(0, 1, &"─".repeat(w as usize), &st(Tone::Chrome, false));

    // Split: left stream (62%), right list (38%)
    let stream_w = (w * 62 / 100) as usize;
    let list_x = stream_w + 1;

    // ── Left: the stream ──
    screen.put(
        0,
        2,
        " STREAM · tk-1 split the auth module",
        &st(Tone::Chrome, true),
    );
    screen.put(0, 3, &"─".repeat(stream_w), &st(Tone::Chrome, false));
    for (index, text) in OUTPUT.iter().enumerate() {
        let row = 4 + index as u16;
        if row >= h - 2 {
            break;
        }
        screen.put(1, row, text, &st(Tone::Bright, false));
    }
    let last_row = 4 + OUTPUT.len() as u16;
    if last_row < h - 2 {
        screen.put(1, last_row, "▌", &st(Tone::Accent, true));
    }

    // Divider
    for row in 2..h - 1 {
        screen.put(stream_w as u16, row, "│", &st(Tone::Chrome, false));
    }

    // ── Right: ticket list ──
    screen.put(list_x as u16, 2, " TICKETS", &st(Tone::Chrome, true));
    let list_w = w as usize - stream_w - 2;
    for (index, agent) in agents.iter().enumerate() {
        let row = 3 + index as u16 * 2;
        if row >= h - 3 {
            break;
        }
        let sel_row = index == selected;
        let tone = agent.state.tone();
        let title = if sel_row {
            format!("▸ {}", agent.name)
        } else {
            format!("  {}", agent.name)
        };
        screen.put(
            list_x as u16,
            row,
            &truncate(&title, list_w),
            &st(tone, sel_row),
        );
        let sub = format!("  {} {}", agent.id, agent.state.phrase());
        screen.put(
            list_x as u16,
            row + 1,
            &truncate(&sub, list_w),
            &st(Tone::Dim, false),
        );
    }

    // Needs-you emphasis at the bottom of the list
    let waiting: Vec<&AgentLine> = agents.iter().filter(|a| a.needs_attention).collect();
    let wait_row = h - 3;
    for (index, agent) in waiting.iter().enumerate() {
        let row = wait_row + index as u16;
        if row >= h - 1 {
            break;
        }
        screen.put(
            list_x as u16,
            row,
            &truncate(&format!("◆ {} · {}", agent.id, agent.activity), list_w),
            &st(Tone::Warn, true),
        );
    }

    // footer
    screen.put(0, h - 1, &"─".repeat(w as usize), &st(Tone::Chrome, false));
    screen.put(
        0,
        h - 1,
        " ↑↓ ticket  Tab focus  a answer  s say  r retry  x×2 stop  q close",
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
