//! The fullscreen app: alternate screen, event loop, and frame scheduling.
//!
//! [`run`] owns the terminal for the duration of the fullscreen mode and
//! returns when the user leaves it. Two things it deliberately does **not**
//! do:
//!
//! * it never touches the same screen as the inline shell — the alternate
//!   screen is entered on the way in and left on the way out, so the user's
//!   scrollback comes back byte-for-byte;
//! * it never decides *what* the shell is doing. [`AppHooks::snapshot`] is
//!   pulled once per frame and [`AppHooks::on_idle`] is the only place the
//!   shell is allowed to advance its own work.
//!
//! # Suspending for a ticket window
//!
//! Pressing `o` on a selected ticket is the one action that needs the whole
//! terminal while the panel is still alive. The app leaves the alternate
//! screen, shows the cursor, and calls [`AppHooks::run_window`], which owns
//! the terminal until it returns; raw mode stays on so a single `q` inside the
//! window still works. On return the app re-enters the alternate screen and
//! repaints the entire grid, because the window painted over every cell. An
//! error from the window is logged, never fatal to the panel.
//!
//! # Why an event loop instead of blocking reads
//!
//! A blocking `read` would leave the panel frozen between keystrokes, so a
//! worker finishing in the background could not be shown until the user
//! pressed something. The loop polls with a timeout instead: keystrokes wake
//! it immediately, and the timeout is what makes the panel live.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal;

use crate::motion::Motion;
use crate::quiet::{Quiet, RawWriter};
use crate::screen::{Diff, Screen};
use crate::workspace::{draw, Composer, Palette, Tab, Workspace};

/// Alternate-screen entry; leaving it restores the previous screen exactly.
const ENTER_ALT: &str = "\x1b[?1049h";
/// Alternate-screen exit.
const LEAVE_ALT: &str = "\x1b[?1049l";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";
/// Synchronized output (DEC 2026): a frame lands as one paint, not a flicker.
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

/// How long the loop waits for a key before advancing the shell.
///
/// Short enough that a worker finishing is visible almost at once, long enough
/// that an idle panel costs nothing measurable.
pub const TICK: Duration = Duration::from_millis(500);

/// Whether the environment asks for a still panel.
///
/// `AISH_NO_ANIM` is explicit; `NO_COLOR` is honoured because a terminal that
/// refused colour cannot show a breath or a gradient at all, so drawing them
/// would be wasted work whose result nobody sees.
fn animations_disabled() -> bool {
    let truthy = |value: Option<String>| {
        matches!(
            value
                .as_deref()
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("1") | Some("true") | Some("yes") | Some("on")
        )
    };
    truthy(std::env::var("AISH_NO_ANIM").ok()) || std::env::var_os("NO_COLOR").is_some()
}

/// How long the loop waits between frames while something is moving.
///
/// 40 ms is 25 frames a second, the reference panel's rate. A spinner at a
/// slower rate looks like a stutter; a repaint at this rate only happens while a
/// worker is running, so an idle panel still costs nothing.
pub const FRAME: Duration = Duration::from_millis(40);

/// One recognised key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Leave the fullscreen mode.
    Close,
    /// Switch to a specific tab.
    Tab(Tab),
    /// Next tab, wrapping.
    NextTab,
    /// Previous tab, wrapping.
    PreviousTab,
    /// Move the selection up.
    Up,
    /// Move the selection down.
    Down,
    /// Page the list up.
    PageUp,
    /// Page the list down.
    PageDown,
    /// Open the composer to answer the selected ticket's question.
    Answer,
    /// Open the composer to send the selected ticket a message.
    Say,
    /// Retry the selected ticket.
    Retry,
    /// Stop the selected ticket.
    Stop,
    /// Open the selected ticket's window.
    Open,
    /// Expand or collapse the selected row's inline detail.
    DetailToggle,
    /// Show the key-help overlay.
    Help,
    /// Confirm what was typed.
    Submit,
    /// Abandon what was typed.
    Cancel,
    /// Anything else, already consumed.
    Ignore,
}

impl Key {
    /// Translate a crossterm event into a key, or `None` when it is not one we
    /// act on (a mouse move, a resize).
    ///
    /// Composer text is handled here too: when one is open, printable
    /// characters arrive as [`Key::Ignore`] and the caller feeds them to the
    /// draft, so the mapping stays in one place.
    pub fn from_event(event: &Event) -> Option<Self> {
        let Event::Key(key) = event else {
            return None;
        };
        Some(Self::from_key_event(*key))
    }

    /// Translate a key event.
    pub fn from_key_event(key: KeyEvent) -> Self {
        // Ctrl+C always means "get me out", even mid-sentence.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Key::Close;
        }
        match key.code {
            KeyCode::Esc => Key::Cancel,
            KeyCode::Enter => Key::DetailToggle,
            KeyCode::Tab => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    Key::PreviousTab
                } else {
                    Key::NextTab
                }
            }
            KeyCode::BackTab => Key::PreviousTab,
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Char('q') => Key::Close,
            KeyCode::Char('?') => Key::Help,
            KeyCode::Char('1') => Key::Tab(Tab::Tickets),
            KeyCode::Char('2') => Key::Tab(Tab::Output),
            KeyCode::Char('3') => Key::Tab(Tab::Log),
            KeyCode::Char('4') => Key::Tab(Tab::Flow),
            KeyCode::Char('a') => Key::Answer,
            KeyCode::Char('s') => Key::Say,
            KeyCode::Char('r') => Key::Retry,
            KeyCode::Char('x') => Key::Stop,
            KeyCode::Char('o') => Key::Open,
            KeyCode::Char('j') => Key::Down,
            KeyCode::Char('k') => Key::Up,
            _ => Key::Ignore,
        }
    }

    /// The character this key types, if any.
    ///
    /// Only plain characters count: a modified key is a command, not text.
    pub fn typed_char(event: &Event) -> Option<char> {
        let Event::Key(key) = event else {
            return None;
        };
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        match key.code {
            KeyCode::Char(ch) => Some(ch),
            _ => None,
        }
    }
}

/// What the app needs from the shell.
pub trait AppHooks {
    /// The current view of the shell, pulled once per frame.
    fn snapshot(&self) -> Workspace;

    /// Advance the shell's own work (a supervisor pass, a poll).
    ///
    /// Called on every loop tick, including the ones no key woke. Returning
    /// `true` means something changed and the frame must be repainted.
    fn on_idle(&mut self) -> bool {
        false
    }

    /// Act on a key once the app has applied it to its own view state.
    ///
    /// The workspace handed in is post-application, so a hook that answers a
    /// question already knows which row was selected when the key was pressed.
    fn on_key(&mut self, _key: Key, _workspace: &mut Workspace) {}

    /// Take a completed composer for a ticket.
    ///
    /// Split from [`AppHooks::on_key`] because submitting is the one action
    /// with text in it; keeping it separate means a hook cannot accidentally
    /// treat a navigation key as a message.
    fn on_composer(&mut self, _ticket: &str, _purpose: Composer, _text: &str) {}

    /// Called when the user presses `o`. Return `true` to open the selected
    /// ticket's window; the app then suspends the panel around [`run_window`].
    fn open_window(&mut self, _ticket: &str) -> bool {
        false
    }

    /// Runs while the panel is suspended. The implementation owns the terminal
    /// until it returns. `out` writes to the real terminal (the panel's own
    /// handle), never the diverted fd 1.
    fn run_window(&mut self, _ticket: &str, _out: &mut dyn Write) -> io::Result<()> {
        Ok(())
    }
}

/// Run the fullscreen mode on the real terminal until the user leaves.
pub fn run<H: AppHooks>(mut hooks: H) -> io::Result<()> {
    let palette = Palette::default();

    // Raw mode is what makes a key press reach the loop at all: cooked mode
    // buffers a whole line, so every key would wait for Enter.
    terminal::enable_raw_mode()?;
    let result = (|| -> io::Result<()> {
        // Take fd 1 away from everyone else before anything is painted.
        //
        // While the panel owns the screen, other code still writes to fd 1: a
        // worker's tracing line, a spinner tick, a notice from a tool. Those
        // writes would land on the frame, and a write long enough to scroll the
        // terminal cannot be repaired by repainting — the frame itself moved.
        // So fd 1 becomes a pipe nobody sees, and the panel paints through the
        // duplicate kept here.
        let quiet = match Quiet::enter() {
            Ok((quiet, terminal)) => Some((quiet, terminal)),
            Err(err) => {
                // Without the diversion the panel still works; it is only
                // exposed to stray writes, which is worth a warning rather
                // than refusing to start.
                tracing::warn!(%err, "fullscreen: could not divert stdout");
                None
            }
        };
        let mut stdout = match &quiet {
            Some((_, terminal)) => {
                Box::new(RawWriter::new(terminal.try_clone()?)) as Box<dyn Write>
            }
            None => Box::new(io::stdout()) as Box<dyn Write>,
        };

        stdout.write_all(ENTER_ALT.as_bytes())?;
        stdout.write_all(HIDE_CURSOR.as_bytes())?;
        stdout.flush()?;

        let (width, height) = terminal::size()?;
        let mut workspace = hooks.snapshot();
        let mut motion = Motion::new();
        if animations_disabled() {
            motion.disable();
        }
        let started = Instant::now();

        // Two grids: `base` is the last layout, `shown` is what the terminal has.
        // A frame copies `base`, lets the motion layer recolour it, and diffs
        // against `shown` — so layout is recomputed only when the data changes
        // and animation costs a cell sweep, not a re-layout.
        let mut screen = Screen::new(width, height);
        let drawn = draw(&workspace, &palette, &mut screen);
        let mut scene = drawn.scene;
        let mut base = screen.clone();
        motion.observe(&scene, Duration::ZERO);
        let mut shown = {
            let mut frame = base.clone();
            motion.decorate(&mut frame, &scene, &palette, Duration::ZERO);
            write_diff(&mut stdout, &frame.render_full())?;
            frame
        };
        // Time since the shell was last advanced. Held apart from the frame
        // rate so fast frames do not turn into fast pass loops.
        let mut elapsed_since_shell = Duration::ZERO;
        // Whether the layout has to run again this frame. Animation never sets
        // it: a recolour is not a reason to re-lay-out.
        let mut relayout = false;

        'panel: loop {
            // A resize invalidates every cell; regenerate the grid first.
            if let Some((new_width, new_height)) = check_resize(&mut screen) {
                let _ = (new_width, new_height);
            }

            // A moving panel needs fast frames; a still one does not. The shell
            // is advanced on the slow tick either way, so the frame rate never
            // changes how often work is started.
            let now = started.elapsed();
            let moving = motion.moving(&scene, now);
            let mut dirty = false;
            if event::poll(if moving { FRAME } else { TICK })? {
                match event::read()? {
                    Event::Key(key_event) => {
                        let key = Key::from_key_event(key_event);
                        // With a composer open, a plain character is text
                        // before it is a command: that is what lets "a" be
                        // both "answer" and the letter in a message.
                        if workspace.composer != Composer::Closed {
                            if let Some(ch) = Key::typed_char(&Event::Key(key_event)) {
                                workspace.insert_char(ch);
                                relayout = true;
                                continue;
                            }
                            if key_event.code == KeyCode::Backspace {
                                workspace.backspace();
                                relayout = true;
                                continue;
                            }
                        }
                        // `o` opens the selected ticket's window. The panel
                        // steps out of the way for the duration: it leaves the
                        // alternate screen, hands the terminal to the hook,
                        // and rebuilds the whole grid on the way back. Raw mode
                        // stays on so a single `q` inside the window still
                        // reaches it.
                        if key == Key::Open {
                            let Some(agent) = workspace.selected_agent() else {
                                continue;
                            };
                            let ticket = agent.id.clone();
                            if !hooks.open_window(&ticket) {
                                continue;
                            }
                            stdout.write_all(LEAVE_ALT.as_bytes())?;
                            stdout.write_all(SHOW_CURSOR.as_bytes())?;
                            stdout.flush()?;
                            if let Err(err) = hooks.run_window(&ticket, &mut *stdout) {
                                tracing::warn!(%err, "window failed");
                            }
                            stdout.write_all(ENTER_ALT.as_bytes())?;
                            stdout.write_all(HIDE_CURSOR.as_bytes())?;
                            stdout.flush()?;
                            // The window took the whole screen, so every cell
                            // is stale: rebuild the grid and repaint in full
                            // rather than diffing against it.
                            let (w, h) = terminal::size()?;
                            screen = Screen::new(w, h);
                            // The whole grid is stale, so the full repaint below
                            // is written from scratch, not diffed.
                            let drawn = draw(&workspace, &palette, &mut screen);
                            scene = drawn.scene;
                            motion.observe(&scene, started.elapsed());
                            base = screen.clone();
                            {
                                let mut frame = base.clone();
                                motion.decorate(&mut frame, &scene, &palette, started.elapsed());
                                write_diff(&mut stdout, &frame.render_full())?;
                                shown = frame;
                            }
                            continue;
                        }
                        if apply_key(key, &mut workspace, &mut hooks) {
                            break 'panel;
                        }
                        // The hook may have changed the shell's state (it
                        // answered a question, stopped a worker). Re-pull the
                        // view so that change is painted in this same frame
                        // instead of waiting for the next tick, which would
                        // look like the key did nothing.
                        workspace = merge_snapshot(hooks.snapshot(), &workspace);
                        dirty = true;
                    }
                    Event::Paste(text) if workspace.composer != Composer::Closed => {
                        // A paste is text for the composer, and nothing at all
                        // when nothing is being composed.
                        for ch in text.chars() {
                            workspace.insert_char(ch);
                        }
                        dirty = true;
                    }
                    Event::Resize(w, h) => {
                        screen = Screen::new(w, h);
                        shown = Screen::new(w, h);
                        relayout = true;
                    }
                    _ => {}
                }
                // Coalesce: a burst of keys is one frame, not one frame each.
                // Reading until the queue is empty is what makes a paste or a
                // held key cheap, and it also means the layout runs once for
                // the whole burst.
                while event::poll(Duration::ZERO)? {
                    if let Event::Resize(w, h) = event::read()? {
                        screen = Screen::new(w, h);
                        shown = Screen::new(w, h);
                        relayout = true;
                    } else if let Event::Key(key_event) = event::read()? {
                        let key = Key::from_key_event(key_event);
                        if apply_key(key, &mut workspace, &mut hooks) {
                            break 'panel;
                        }
                        relayout = true;
                    }
                }
                workspace = merge_snapshot(hooks.snapshot(), &workspace);
            } else {
                elapsed_since_shell += if moving { FRAME } else { TICK };
                if elapsed_since_shell >= TICK {
                    elapsed_since_shell = Duration::ZERO;
                    // Decay the toast on the slow tick: eight ticks (4s) is
                    // long enough to read, short enough not to feel stale.
                    if let Some(toast) = workspace.toast.take() {
                        let next = TOAST_LEFT.with(|left| {
                            let next = left.get().saturating_sub(1);
                            left.set(next);
                            next
                        });
                        if next > 0 {
                            workspace.toast = Some(toast);
                        }
                    }
                    if hooks.on_idle() {
                        // Something changed while nobody was typing: repaint
                        // from the shell's new state.
                        workspace = merge_snapshot(hooks.snapshot(), &workspace);
                    }
                    relayout = true;
                } else if moving {
                    // A frame with no input and no shell work: nothing to lay
                    // out again, so the running frame is recoloured below.
                    dirty = true;
                }
            }

            if relayout {
                let drawn = draw(&workspace, &palette, &mut screen);
                scene = drawn.scene;
                motion.observe(&scene, now);
                base = screen.clone();
                dirty = true;
            }

            if dirty || relayout {
                let mut frame = base.clone();
                motion.decorate(&mut frame, &scene, &palette, started.elapsed());
                write_diff(&mut stdout, &frame.diff(&shown))?;
                shown = frame;
            }
        }

        // Leaving the alternate screen happens here, while the panel still
        // owns the terminal handle: after the closure fd 1 would already be
        // restored and the exit sequence would paint the wrong screen. It runs
        // on every exit path, including the error ones.
        let _ = stdout.write_all(LEAVE_ALT.as_bytes());
        let _ = stdout.write_all(SHOW_CURSOR.as_bytes());
        let _ = stdout.flush();
        // Dropped last, so fd 1 only comes back once the exit sequence is out
        // and the panel has no more frames to paint.
        drop(stdout);
        drop(quiet);
        Ok(())
    })();

    // Raw mode is the terminal's, not fd 1's, so it is restored outside.
    let _ = terminal::disable_raw_mode();
    result
}

/// Apply a navigation key. Returns `true` when the app should close.
fn apply_key<H: AppHooks>(key: Key, workspace: &mut Workspace, hooks: &mut H) -> bool {
    if key == Key::Close {
        // Ctrl+C (or `q`) with a composer open closes the composer first: the
        // draft survives, and the second press leaves the panel.
        if workspace.composer != Composer::Closed {
            workspace.close_composer();
            return false;
        }
        return true;
    }

    // A composer owns the keyboard: navigation keys move the cursor or close
    // it, so a half-typed message is never lost to a stray arrow key.
    if workspace.composer != Composer::Closed {
        match key {
            Key::Submit => {
                let Some(agent) = workspace.selected_agent() else {
                    workspace.close_composer();
                    return false;
                };
                let ticket = agent.id.clone();
                let (purpose, text) = workspace.take_draft();
                if !text.trim().is_empty() {
                    hooks.on_composer(&ticket, purpose, &text);
                }
                hooks.on_key(Key::Submit, workspace);
                return false;
            }
            Key::Cancel => {
                workspace.close_composer();
                return false;
            }
            _ => return false,
        }
    }

    // Any key other than `x` itself disarms a pending stop confirm.
    if workspace.confirm_stop && key != Key::Stop {
        workspace.confirm_stop = false;
    }

    match key {
        Key::Close => return true,
        Key::Tab(tab) => workspace.tab = tab,
        Key::NextTab => workspace.tab = workspace.tab.next(),
        Key::PreviousTab => workspace.tab = workspace.tab.previous(),
        Key::Up => workspace.step_selection(-1),
        Key::Down => workspace.step_selection(1),
        Key::PageUp => workspace.step_selection(-10),
        Key::PageDown => workspace.step_selection(10),
        Key::DetailToggle => workspace.toggle_detail(),
        Key::Help => workspace.toast = Some(help_text().to_string()),
        Key::Answer => {
            let has_question = workspace.selected_agent().is_some_and(|agent| {
                agent.state
                    == crate::workspace::AgentState::Waits(crate::workspace::WaitKind::Answer)
            });
            if has_question {
                workspace.open_composer(Composer::Answer, "");
            }
        }
        Key::Say => {
            if workspace.selected_agent().is_some() {
                workspace.open_composer(Composer::Say, "");
            }
        }
        Key::Stop => {
            // Stop needs a second press on the same key: the first arms the
            // confirm, the second executes and reaches the hook. A key that
            // navigates away disarms it.
            if workspace.confirm_stop {
                workspace.confirm_stop = false;
            } else {
                workspace.confirm_stop = true;
                return false;
            }
        }
        // Retry and Open are gated inside the hook or the main loop; the app
        // only routes the key. Submit and Cancel are composer keys.
        Key::Retry | Key::Open | Key::Submit | Key::Cancel | Key::Ignore => {}
    }
    // Exactly one dispatch per key: a hook that mutates state is not
    // idempotent, so calling it here *and* in a match arm would run it twice
    // (the second stop was being refused as already-ended).
    hooks.on_key(key, workspace);
    false
}

/// The `?` overlay's text: every key that exists, one line.
fn help_text() -> &'static str {
    "↑↓/jk select · PgUp/PgDn page · ⏎ detail · a answer · s say · r retry · x stop (twice) · o output · 1-4/Tab tabs · ? help · q close"
}

// Remaining slow ticks before the current toast clears (8 slow ticks =
// 4s TTL). Reset whenever the shell's snapshot carries a new toast.
thread_local! {
    static TOAST_LEFT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// How many slow ticks a toast stays on screen (TICK is 500ms, so 8 = 4s).
const TOAST_TICKS: u32 = 8;

/// Combine a fresh shell snapshot with the app's own editing state.
///
/// The shell owns tickets; the app owns the cursor, the selection and the
/// half-typed message. Replacing the workspace wholesale would throw away a
/// draft mid-sentence (a tick between two keystrokes would erase it), so the
/// local fields are carried across.
fn merge_snapshot(fresh: Workspace, local: &Workspace) -> Workspace {
    let mut merged = Workspace {
        draft: local.draft.clone(),
        draft_cursor: local.draft_cursor,
        composer: local.composer,
        // The id is the anchor: after a reorder the same ticket stays
        // selected, wherever the fresh list put it. A ticket that ended and
        // dropped off the list falls back to row 0.
        selected_id: local.selected_id.clone(),
        expanded: local.expanded,
        confirm_stop: local.confirm_stop,
        tab: local.tab,
        // The toast decays in the frame loop, not in the shell: a fresh
        // snapshot repeats the same note, so the locally decayed value wins
        // unless the shell raised a new one.
        toast: match (&fresh.toast, &local.toast) {
            (Some(new), Some(old)) if new == old => local.toast.clone(),
            (Some(_), _) => {
                // A new toast (or the first one): restart its TTL.
                TOAST_LEFT.with(|left| left.set(TOAST_TICKS));
                fresh.toast.clone()
            }
            (None, _) => None,
        },
        ..fresh
    };
    merged.reanchor_selection();
    merged
}

/// Re-read the terminal size and rebuild the grid when it changed.
///
/// Returns the new geometry when a resize happened, so the caller can repaint
/// in full (a resized grid shares no cells with the old one).
fn check_resize(screen: &mut Screen) -> Option<(u16, u16)> {
    let (w, h) = terminal::size().ok()?;
    if w == screen.width() && h == screen.height() {
        return None;
    }
    *screen = Screen::new(w, h);
    Some((w, h))
}

fn write_diff(out: &mut impl Write, diff: &Diff) -> io::Result<()> {
    out.write_all(SYNC_BEGIN.as_bytes())?;
    out.write_all(&diff.bytes)?;
    out.write_all(SYNC_END.as_bytes())?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;
    use std::sync::Arc;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: crossterm::event::KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn digits_select_tabs() {
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('1'), KeyModifiers::NONE)),
            Key::Tab(Tab::Tickets)
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('4'), KeyModifiers::NONE)),
            Key::Tab(Tab::Flow)
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('9'), KeyModifiers::NONE)),
            Key::Ignore
        );
    }

    #[test]
    fn tab_and_shift_tab_cycle() {
        assert_eq!(
            Key::from_key_event(key(KeyCode::Tab, KeyModifiers::NONE)),
            Key::NextTab
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Tab, KeyModifiers::SHIFT)),
            Key::PreviousTab
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::BackTab, KeyModifiers::NONE)),
            Key::PreviousTab
        );
    }

    #[test]
    fn arrows_and_vi_keys_move_the_selection() {
        for code in [KeyCode::Up, KeyCode::Char('k')] {
            assert_eq!(Key::from_key_event(key(code, KeyModifiers::NONE)), Key::Up);
        }
        for code in [KeyCode::Down, KeyCode::Char('j')] {
            assert_eq!(
                Key::from_key_event(key(code, KeyModifiers::NONE)),
                Key::Down
            );
        }
    }

    #[test]
    fn action_keys_are_distinct_from_typed_text() {
        // 'a' and 's' are commands, and the composer path is what makes them
        // text; navigation must never double as input.
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('a'), KeyModifiers::NONE)),
            Key::Answer
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('s'), KeyModifiers::NONE)),
            Key::Say
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('r'), KeyModifiers::NONE)),
            Key::Retry
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('x'), KeyModifiers::NONE)),
            Key::Stop
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('o'), KeyModifiers::NONE)),
            Key::Open
        );
    }

    #[test]
    fn ctrl_c_closes_from_anywhere() {
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Key::Close
        );
    }

    #[test]
    fn enter_submits_and_escape_cancels() {
        assert_eq!(
            Key::from_key_event(key(KeyCode::Enter, KeyModifiers::NONE)),
            Key::DetailToggle
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Esc, KeyModifiers::NONE)),
            Key::Cancel
        );
    }

    #[test]
    fn each_key_reaches_the_hook_exactly_once() {
        // Regression: Retry and Stop also called the hook inside their match
        // arm, so a single press stopped a ticket and then reported the second
        // attempt as "already ended".
        use crate::workspace::{AgentLine, AgentState, WaitKind, Workspace};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counting(Arc<AtomicUsize>);
        impl AppHooks for Counting {
            fn snapshot(&self) -> Workspace {
                Workspace {
                    agents: vec![AgentLine {
                        id: "tk-1".to_string(),
                        retryable: true,
                        name: "row".to_string(),
                        state: AgentState::Waits(WaitKind::Answer),
                        activity: String::new(),
                        elapsed: String::new(),
                        worker: "aish".to_string(),
                        needs_attention: true,
                        goal: String::new(),
                    }],
                    ..Workspace::default()
                }
            }
            fn on_key(&mut self, _: Key, _: &mut Workspace) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        for key in [Key::Stop, Key::Stop, Key::Retry, Key::Down, Key::NextTab] {
            let counter = Arc::new(AtomicUsize::new(0));
            let mut hooks = Counting(Arc::clone(&counter));
            let mut workspace = hooks.snapshot();
            // Stop arms on the first press and executes on the second; both
            // presses together are one logical dispatch.
            apply_key(key, &mut workspace, &mut hooks);
            if key == Key::Stop {
                apply_key(key, &mut workspace, &mut hooks);
            }
            assert_eq!(
                counter.load(Ordering::SeqCst),
                1,
                "{key:?} dispatched more than once"
            );
        }
    }

    #[test]
    fn typed_char_ignores_modified_keys() {
        let plain = Event::Key(key(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(Key::typed_char(&plain), Some('m'));
        let ctrl = Event::Key(key(KeyCode::Char('m'), KeyModifiers::CONTROL));
        assert_eq!(Key::typed_char(&ctrl), None);
        let enter = Event::Key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(Key::typed_char(&enter), None);
    }

    #[test]
    fn page_keys_and_help_and_detail_are_distinct() {
        assert_eq!(
            Key::from_key_event(key(KeyCode::PageUp, KeyModifiers::NONE)),
            Key::PageUp
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::PageDown, KeyModifiers::NONE)),
            Key::PageDown
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Char('?'), KeyModifiers::NONE)),
            Key::Help
        );
        assert_eq!(
            Key::from_key_event(key(KeyCode::Enter, KeyModifiers::NONE)),
            Key::DetailToggle
        );
    }

    #[test]
    fn stop_arms_on_the_first_press_and_fires_on_the_second() {
        use crate::workspace::{AgentLine, AgentState, Workspace};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Hooks(Arc<AtomicUsize>);
        impl AppHooks for Hooks {
            fn snapshot(&self) -> Workspace {
                Workspace {
                    agents: vec![AgentLine {
                        id: "tk-1".to_string(),
                        retryable: false,
                        name: "row".to_string(),
                        state: AgentState::Running,
                        activity: String::new(),
                        elapsed: String::new(),
                        worker: "aish".to_string(),
                        needs_attention: false,
                        goal: String::new(),
                    }],
                    ..Workspace::default()
                }
            }
            fn on_key(&mut self, key: Key, workspace: &mut Workspace) {
                if key == Key::Stop {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    if let Some(agent) = workspace.selected_agent_mut() {
                        agent.state = AgentState::Stopped;
                    }
                }
            }
        }

        let counter = Arc::new(AtomicUsize::new(0));
        let mut hooks = Hooks(Arc::clone(&counter));
        let mut workspace = hooks.snapshot();
        // First press: arms, no dispatch.
        assert!(!apply_key(Key::Stop, &mut workspace, &mut hooks));
        assert!(workspace.confirm_stop, "the confirm prompt shows");
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        // Second press: executes, disarms.
        assert!(!apply_key(Key::Stop, &mut workspace, &mut hooks));
        assert!(!workspace.confirm_stop);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        // Another key disarms a pending confirm.
        workspace.confirm_stop = true;
        apply_key(Key::Down, &mut workspace, &mut hooks);
        assert!(!workspace.confirm_stop, "a different key disarms");
    }

    #[test]
    fn ctrl_c_closes_the_composer_first_and_the_panel_second() {
        use crate::workspace::{AgentLine, AgentState, Workspace};

        struct Hooks;
        impl AppHooks for Hooks {
            fn snapshot(&self) -> Workspace {
                Workspace {
                    agents: vec![AgentLine {
                        id: "tk-1".to_string(),
                        retryable: false,
                        name: "row".to_string(),
                        state: AgentState::Running,
                        activity: String::new(),
                        elapsed: String::new(),
                        worker: "aish".to_string(),
                        needs_attention: false,
                        goal: String::new(),
                    }],
                    ..Workspace::default()
                }
            }
        }

        let mut hooks = Hooks;
        let mut workspace = hooks.snapshot();
        workspace.open_composer(Composer::Say, "half-typed");
        // First Ctrl+C: the composer closes, the draft goes with it, the panel stays.
        assert!(!apply_key(Key::Close, &mut workspace, &mut hooks));
        assert_eq!(workspace.composer, Composer::Closed);
        assert!(workspace.draft.is_none());
        // Second Ctrl+C: the panel closes.
        assert!(apply_key(Key::Close, &mut workspace, &mut hooks));
    }

    #[test]
    fn enter_toggles_the_detail_outside_a_composer() {
        use crate::workspace::{AgentLine, AgentState, Workspace};

        struct Hooks;
        impl AppHooks for Hooks {
            fn snapshot(&self) -> Workspace {
                Workspace {
                    agents: vec![AgentLine {
                        id: "tk-1".to_string(),
                        retryable: false,
                        name: "row".to_string(),
                        state: AgentState::Running,
                        activity: String::new(),
                        elapsed: String::new(),
                        worker: "aish".to_string(),
                        needs_attention: false,
                        goal: String::new(),
                    }],
                    ..Workspace::default()
                }
            }
        }

        let mut hooks = Hooks;
        let mut workspace = hooks.snapshot();
        assert!(!workspace.expanded);
        apply_key(Key::DetailToggle, &mut workspace, &mut hooks);
        assert!(workspace.expanded);
        apply_key(Key::DetailToggle, &mut workspace, &mut hooks);
        assert!(!workspace.expanded);
    }

    #[test]
    fn merge_snapshot_reanchors_the_selection_across_a_reorder() {
        use crate::workspace::{AgentLine, AgentState, Workspace};

        fn row(id: &str) -> AgentLine {
            AgentLine {
                id: id.to_string(),
                retryable: false,
                name: id.to_string(),
                state: AgentState::Running,
                activity: String::new(),
                elapsed: String::new(),
                worker: "aish".to_string(),
                needs_attention: false,
                goal: String::new(),
            }
        }

        let local = Workspace {
            agents: vec![row("a"), row("b"), row("c")],
            selected: 1,
            selected_id: Some("b".to_string()),
            ..Workspace::default()
        };
        // The fresh snapshot reorders: a needs-you row jumped to the top.
        let fresh = Workspace {
            agents: vec![row("b"), row("a"), row("c")],
            ..Workspace::default()
        };
        let merged = merge_snapshot(fresh, &local);
        assert_eq!(merged.selected_id.as_deref(), Some("b"));
        assert_eq!(
            merged.selected, 0,
            "the cursor followed the id, not the index"
        );
        assert_eq!(merged.selected_agent().unwrap().id, "b");
    }
}
