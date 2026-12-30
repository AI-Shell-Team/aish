use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};
use crossterm::terminal;

use crate::motion::{self, Motion};
use crate::quiet::{Quiet, RawWriter};
use crate::render::Palette;
use crate::screen::{Diff, Screen};
use crate::state::{Focus, Panel};

use super::hub_keys::{follow_hub_tail, hub_live, refresh_hub_output};
use super::keys::{apply_key, Outcome};
use super::{AppHooks, Key, PanelEvent};

/// The slow tick: snapshot refresh and the shell's own supervisor pass.
const SLOW_TICK: Duration = Duration::from_millis(500);
/// The fast tick: re-read the open agent's live transcript.
///
/// The snapshot is a projection and changes on the scale of a supervisor pass;
/// a worker's thinking and tool output change on the scale of a token. Pulling
/// the block ring this often is a local mutex + copy (the daemon fills it from
/// the same 400 ms wire the snapshot uses), so this costs no round trip and no
/// fan-out — it only decides how soon a new block reaches the screen.
const OUTPUT_TICK: Duration = Duration::from_millis(100);
/// With the help or detail overlay open nothing types, so the loop may sleep
/// longer than a keystroke would like.
const OVERLAY_POLL: Duration = Duration::from_millis(100);

const ENTER_ALT: &str = "\x1b[?1049h";
const LEAVE_ALT: &str = "\x1b[?1049l";
const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";
/// Synchronized output (DEC 2026): a frame lands as one paint, not a flicker.
const SYNC_BEGIN: &str = "\x1b[?2026h";
const SYNC_END: &str = "\x1b[?2026l";

/// How long a second-press confirmation stays armed.
///
/// Stop, unschedule and delete all ask the same "did you mean that?" question,
/// so they share one window: a confirmation that outlives it turns a stray
/// second press minutes later into a delete or an unschedule.
pub(super) const CONFIRM_TTL: Duration = Duration::from_secs(3);

/// How long a panel hint stays on screen.
///
/// The board contract (F7.9) is "about four seconds, then gone": long enough
/// to read a short sentence, short enough that it never reads as part of the
/// conversation. The next key supersedes it either way.
pub(super) const HINT_TTL: Duration = Duration::from_secs(4);

/// Whether any second-press confirmation is armed.
#[cfg(test)]
pub(super) fn confirm_armed(panel: &Panel) -> bool {
    panel.confirm_stop.is_some()
        || panel.confirm_unschedule.is_some()
        || panel.confirm_delete.is_some()
}

/// The confirmations that share the expiring window.
///
/// All three. The timer one used to be outside it, on the argument that
/// deciding whether a job registered days ago should keep firing takes longer
/// than a key tap. That argument described the *old* hint, which never named
/// the armed timer at all: with nothing on screen saying what a second `x`
/// would cancel, an armed unschedule was indistinguishable from an unarmed one,
/// so a stray `x` minutes later silently removed the job. The hint row now
/// names the armed timer (see [`crate::view::Paint::hints`]), and the window
/// closes like the other two.
fn expiring_armed(panel: &Panel) -> bool {
    panel.confirm_stop.is_some()
        || panel.confirm_unschedule.is_some()
        || panel.confirm_delete.is_some()
}

/// The shared clock behind every second-press confirmation.
///
/// It opens when the first of them arms and never extends itself: a second
/// destructive key while one is armed either confirms it or disarms it, and
/// neither event buys the next one a fresh window.
#[derive(Default)]
pub(super) struct ConfirmWindow {
    armed_at: Option<Instant>,
}

impl ConfirmWindow {
    /// Track the confirmations after one key press.
    pub(super) fn observe(&mut self, panel: &Panel, now: Instant) {
        if !expiring_armed(panel) {
            self.armed_at = None;
        } else if self.armed_at.is_none() {
            self.armed_at = Some(now);
        }
    }

    /// Disarm every confirmation that outlived [`CONFIRM_TTL`].
    ///
    /// A stale arm is not harmless: the second press of a confirmation is a
    /// plain key, so an arm that outlives its window turns a key pressed for
    /// something else into a stop, an unschedule or a delete. Every armed
    /// confirmation therefore expires, and the hint row says which one is
    /// armed while it is.
    ///
    /// Returns whether anything changed, so the loop only repaints when a
    /// confirmation actually expired.
    pub(super) fn expire(&mut self, panel: &mut Panel, now: Instant) -> bool {
        let mut changed = false;
        if self
            .armed_at
            .is_some_and(|at| now.saturating_duration_since(at) > CONFIRM_TTL)
        {
            self.armed_at = None;
            let stop = panel.confirm_stop.take().is_some();
            let unschedule = panel.confirm_unschedule.take().is_some();
            let delete = panel.confirm_delete.take().is_some();
            changed = stop || unschedule || delete;
        }
        changed
    }
}

/// Run the fullscreen mode on the real terminal until the user leaves.
pub fn run<H: AppHooks>(hooks: H) -> io::Result<()> {
    run_loop(hooks, false)
}

/// Run the fullscreen mode with the proactive panel open, returning to the
/// supervisor console when that panel is closed.
///
/// Only `Ctrl+C` leaves the fullscreen; closing the overlay is a step back to
/// the console, not an exit, so a machine whose Shift+Tab chord is taken over
/// can still reach the board through `/proactive`.
pub fn run_proactive<H: AppHooks>(hooks: H) -> io::Result<()> {
    run_loop(hooks, true)
}

fn run_loop<H: AppHooks>(mut hooks: H, start_proactive: bool) -> io::Result<()> {
    let palette = Palette::default();

    // Raw mode is what makes a key press reach the loop at all: cooked mode
    // buffers a whole line, so every key would wait for Enter.
    terminal::enable_raw_mode()?;
    let result = (|| -> io::Result<()> {
        // Take fd 1 away from everyone else before anything is painted: while
        // the panel owns the screen, worker output and tracing lines would
        // otherwise land in the frame. The duplicate kept here is what the
        // panel paints through.
        let quiet = match Quiet::enter() {
            Ok((quiet, terminal)) => Some((quiet, terminal)),
            Err(err) => {
                tracing::warn!(%err, "fullscreen: could not divert stdout");
                None
            }
        };
        let mut stdout: Box<dyn Write> = match &quiet {
            Some((_, terminal)) => Box::new(RawWriter::new(terminal.try_clone()?)),
            None => Box::new(io::stdout()),
        };

        stdout.write_all(ENTER_ALT.as_bytes())?;
        stdout.write_all(HIDE_CURSOR.as_bytes())?;
        stdout.flush()?;

        let started = Instant::now();
        let mut motion = Motion::new();
        let (mut width, mut height) = terminal::size()?;
        let mut panel = Panel::default();
        panel.apply_snapshot(hooks.snapshot());
        if start_proactive {
            panel.open_proactive();
        }
        refresh(&mut panel, width, height);
        let mut screen = Screen::new(width, height);
        let mut shown = Screen::new(1, 1);
        repaint(
            &panel,
            &palette,
            &mut screen,
            &mut shown,
            &mut stdout,
            &mut motion,
            started,
        )?;

        let mut last_tick = Instant::now();
        let mut last_output_tick = Instant::now();
        let mut confirms = ConfirmWindow::default();

        'panel: loop {
            let now = started.elapsed();
            let live = hub_live(&panel);
            let timeout = motion.next_frame(now).unwrap_or_else(|| {
                let base = if panel.overlay_open() {
                    OVERLAY_POLL
                } else {
                    motion::IDLE_POLL
                };
                // An open transcript is the one thing on screen that changes
                // between snapshots; the loop has to wake often enough to show
                // it without a key press.
                if live {
                    base.min(OUTPUT_TICK)
                } else {
                    base
                }
            });
            let mut dirty = false;
            if event::poll(timeout)? {
                // Drain the whole burst: a paste or a held key is one frame,
                // not one frame per key.
                loop {
                    let evt = event::read()?;
                    match evt {
                        Event::Key(key_event) => {
                            if !matches!(
                                key_event.kind,
                                crossterm::event::KeyEventKind::Press
                                    | crossterm::event::KeyEventKind::Repeat
                            ) {
                                continue;
                            }
                            let key = Key::from_key_event(key_event);
                            match apply_key(key, &mut panel, &mut hooks, width, height) {
                                Outcome::Continue => {
                                    // One clock serves every confirmation, and
                                    // it never extends itself.
                                    confirms.observe(&panel, Instant::now());
                                    dirty = true;
                                }
                                Outcome::Close => break 'panel,
                            }
                        }
                        Event::Paste(text) if !panel.overlay_open() => {
                            // A paste is text: it goes to the draft, and pulls
                            // the keyboard to INPUT to show where it landed.
                            panel.focus = Focus::Input;
                            for ch in text.chars() {
                                panel.insert_char(ch);
                            }
                            dirty = true;
                        }
                        Event::Resize(w, h) => {
                            // The grid, the side list and the key handlers all
                            // read the geometry, so a resize re-derives them.
                            width = w;
                            height = h;
                            screen = Screen::new(w, h);
                            shown = Screen::new(1, 1);
                            refresh(&mut panel, w, h);
                            dirty = true;
                        }
                        _ => {}
                    }
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }

            // An armed confirmation expires on its own, whichever it is.
            if confirms.expire(&mut panel, Instant::now()) {
                dirty = true;
            }

            // So does a panel hint: it answers one key press, and a line that
            // outlives it crowds the timeline it sits under.
            if panel.expire_hint(HINT_TTL) {
                dirty = true;
            }

            // Incremental events: folded in without a rebuild.
            let mut appended = false;
            for event in hooks.poll_events() {
                match event {
                    PanelEvent::Message { sup, text } => {
                        // An incremental line is the shell's own, so it belongs
                        // in the timeline the next snapshot rebuilds; the panel
                        // only has to paint it until then.
                        let line = crate::state::TimelineItem::Message {
                            who: if sup {
                                crate::state::Who::Sup
                            } else {
                                crate::state::Who::You
                            },
                            text,
                            at: clock(),
                        };
                        panel.snapshot.timeline.push(line);
                        panel.reanchor();
                        appended = true;
                        dirty = true;
                    }
                    PanelEvent::Changed => dirty = true,
                }
            }
            // A line appended here grows the timeline exactly like one that
            // arrived in a snapshot, so the browsing window must be re-anchored
            // the same way — otherwise the line being read drifts under the
            // cursor until the next slow tick catches up.
            if appended {
                refresh(&mut panel, width, height);
            }

            // The slow tick: the shell's own pass and a fresh snapshot.
            if last_tick.elapsed() >= SLOW_TICK {
                last_tick = Instant::now();
                if hooks.on_idle() {
                    dirty = true;
                }
                let fresh = hooks.snapshot();
                let changed = fresh != panel.base;
                if changed {
                    panel.apply_snapshot(fresh);
                    refresh(&mut panel, width, height);
                    dirty = true;
                }
                // The transcript is normally pulled by the fast tick below;
                // one more read here keeps it in step with a snapshot that
                // just changed the roster underneath it.
                if refresh_hub_output(&mut panel, &hooks) {
                    follow_hub_tail(&mut panel, width, height);
                    dirty = true;
                }
            }

            // The fast tick: the selected agent's live transcript. Only an
            // open inspector on a running agent is worth a repaint between
            // snapshots; anything else waits for the slow tick.
            if last_output_tick.elapsed() >= OUTPUT_TICK {
                last_output_tick = Instant::now();
                if hub_live(&panel) && refresh_hub_output(&mut panel, &hooks) {
                    follow_hub_tail(&mut panel, width, height);
                    dirty = true;
                }
            }

            let animated = motion.next_frame(started.elapsed()).is_some();
            if dirty || animated {
                repaint(
                    &panel,
                    &palette,
                    &mut screen,
                    &mut shown,
                    &mut stdout,
                    &mut motion,
                    started,
                )?;
            }
        }

        // Leaving the alternate screen happens here, while the panel still
        // owns the terminal handle.
        let _ = stdout.write_all(LEAVE_ALT.as_bytes());
        let _ = stdout.write_all(SHOW_CURSOR.as_bytes());
        let _ = stdout.flush();
        drop(stdout);
        drop(quiet);
        Ok(())
    })();

    // Raw mode is the terminal's, not fd 1's, so it is restored outside.
    let _ = terminal::disable_raw_mode();
    result
}

/// Paint the frame and write its diff, then apply the motion layer.
pub(super) fn repaint(
    panel: &Panel,
    palette: &Palette,
    screen: &mut Screen,
    shown: &mut Screen,
    out: &mut dyn Write,
    motion: &mut Motion,
    started: Instant,
) -> io::Result<()> {
    crate::view::draw(panel, palette, screen);
    motion.decorate(screen, panel, started.elapsed());
    let diff = if shown.width() == screen.width() && shown.height() == screen.height() {
        screen.diff(shown)
    } else {
        screen.render_full()
    };
    write_diff(out, &diff)?;
    // The painted grid becomes the baseline; the old baseline is what the next
    // frame clears and overwrites, so neither is allocated again.
    std::mem::swap(screen, shown);
    if (screen.width(), screen.height()) != (shown.width(), shown.height()) {
        *screen = Screen::new(shown.width(), shown.height());
    }
    Ok(())
}

/// Write one diff wrapped in synchronized-output markers.
fn write_diff(out: &mut dyn Write, diff: &Diff) -> io::Result<()> {
    out.write_all(SYNC_BEGIN.as_bytes())?;
    out.write_all(&diff.bytes)?;
    out.write_all(SYNC_END.as_bytes())?;
    out.flush()
}

/// `HH:MM`, for the lines this loop appends itself.
///
/// The shell's own `clock_at` formats in the local timezone; a loop-local
/// UTC conversion made every incrementally appended line disagree with the
/// snapshot's timestamps by the UTC offset, so both read the same clock.
pub(super) fn clock() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    crate::view::clock_at_secs(now)
}

/// Re-derive everything the layout owns that keys read: the SIDE row list and
/// the CHAT window. Both are geometry, so they are refreshed on every resize,
/// snapshot and focus change instead of being recomputed per key.
///
/// The CHAT window is written back from the frame that was painted, not from
/// the anchor the last key wrote: a pinned card offsets it, and a browsing
/// window moves with the timeline's growth. Keys that act on the view — `↑`
/// starting from the visible row, `y`/`n` refusing a card that is off screen —
/// therefore describe what the person is actually looking at.
pub(super) fn refresh(panel: &mut Panel, width: u16, height: u16) {
    panel.set_side_items(crate::view::side_items(panel, width, height));
    let geom = crate::view::layout(panel, width, height);
    panel.sync_chat(&geom.chat.window());
}

/// Show one line of panel feedback in CHAT's title tail.
///
/// The line is *not* pushed into the timeline: a snapshot rebuilds the timeline
/// from the shell's own history every 500 ms, so a panel-owned entry would have
/// to be re-appended on every frame — and re-appending is what put an old hint
/// below newer lines and let the same hint appear twice. [`Panel::say`] keeps a
/// single transient string instead, which the layout paints in CHAT's title tail
/// and the loop expires on its own.
pub(super) fn say(panel: &mut Panel, text: &str) {
    panel.say(text);
}
