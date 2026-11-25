//! Demo A — "cards": one full-width card per ticket, stacked vertically.
//!
//! The whole screen is the list. Every ticket is a self-contained card:
//! state pill, id, title, worker, elapsed, and the last output line inline.
//! The selected card expands to show report/question/controls. No panes,
//! no split — the simplest possible mental model: scroll, read, act.

use aish_tui::screen::Screen;
use aish_tui::workspace::{draw, AgentLine, AgentState, Palette, Tab, WaitKind, Workspace};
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

fn sample() -> Workspace {
    Workspace {
        title: "auth-refresh".to_string(),
        goal: "Rotate tokens on every use".to_string(),
        toast: None,
        agents: vec![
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
        ],
        stages: Vec::new(),
        tasks: Vec::new(),
        log: vec![
            aish_tui::LogLine {
                at: "12:07".into(),
                text: "dispatch tk-5 → codex (escalated: hard task)".into(),
            },
            aish_tui::LogLine {
                at: "12:06".into(),
                text: "tk-4 verified: branch removed".into(),
            },
            aish_tui::LogLine {
                at: "12:04".into(),
                text: "tk-2 asked: Trust this folder?".into(),
            },
        ],
        clock: "12:07".to_string(),
        context_percent: 42,
        selected: 0,
        selected_id: Some("tk-2".to_string()),
        expanded: true,
        scroll: 0,
        confirm_stop: false,
        tab: Tab::Tickets,
        draft: None,
        draft_cursor: 0,
        composer: aish_tui::workspace::Composer::Closed,
        prerequisites: vec![vec![], vec![], vec![0], vec![], vec![], vec![]],
        reviews: Vec::new(),
        window: Vec::new(),
    }
}

fn palette() -> Palette {
    Palette::default_palette()
}

fn main() -> io::Result<()> {
    let palette = palette();
    let (width, height) = crossterm::terminal::size()
        .map(|(w, h)| (w as usize, h as usize))
        .unwrap_or((100, 30));
    let mut screen = Screen::new(width as u16, height as u16);
    let workspace = sample();
    let _drawn = draw(&workspace, &palette, &mut screen);

    let mut out = io::stdout();
    write!(out, "\x1b[2J\x1b[H")?;
    for row in 0..height as u16 {
        let mut line = String::new();
        for col in 0..width as u16 {
            if let Some(cell) = screen.cell(col, row) {
                if cell.continuation {
                    continue;
                }
                let style = cell_style(cell);
                line.push_str(&style);
                line.push_str(&cell.ch);
            }
        }
        line.push_str("\x1b[0m");
        writeln!(out, "{line}")?;
    }
    out.flush()
}

fn cell_style(cell: &aish_tui::screen::Cell) -> String {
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
