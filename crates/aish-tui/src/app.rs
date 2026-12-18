//! The fullscreen event loop: keys in, frames out.
//!
//! One state machine (`state::Panel`), one grid, one timing source. The loop
//! sleeps in `event::poll`; the motion layer decides how long it may sleep
//! (`motion::Motion::next_frame`) and the 500 ms slow tick refreshes the
//! snapshot. When nothing moves and nobody types, the panel costs no CPU.
//!
//! The shell reaches in through [`AppHooks`]: `snapshot()` replaces the console
//! data wholesale, `poll_events()` folds cheap deltas in between snapshots, and
//! the action hooks fire once per key.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal;

use crate::motion::{self, Motion};
use crate::quiet::{Quiet, RawWriter};
use crate::render::Palette;
use crate::screen::{Diff, Screen};
use crate::state::{AutoRow, Detail, Focus, Panel, Section, SessionResult, SessionState, Snapshot};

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
const CONFIRM_TTL: Duration = Duration::from_secs(3);

/// How long a panel hint stays on screen.
///
/// The board contract (F7.9) is "about four seconds, then gone": long enough
/// to read a short sentence, short enough that it never reads as part of the
/// conversation. The next key supersedes it either way.
const HINT_TTL: Duration = Duration::from_secs(4);

/// A key the loop acts on, translated from crossterm.
///
/// One variant per *meaning*, not per keystroke: `j` and `↓` are both [`Key::Down`],
/// so the dispatcher below can never grow a second copy of the movement rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Ctrl+C: leave the panel.
    Close,
    /// Esc: back to INPUT, or close an overlay.
    Cancel,
    /// Enter.
    Submit,
    /// Tab.
    Next,
    /// Shift+Tab.
    Previous,
    /// Text an action key does not claim.
    Char(char),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    /// `[`: previous pending card.
    PrevCard,
    /// `]`: next pending card.
    NextCard,
    /// `y`: approve the selected card, once.
    Approve,
    /// `Y`: approve the same action for the rest of this ticket.
    ApproveTicket,
    /// `n`: deny the selected card.
    Deny,
    /// `x`: stop a session (press twice).
    Stop,
    /// `a`: answer a question or accept finished work, depending on the row.
    Answer,
    /// `d`: delete a session for good (press twice).
    ///
    /// A meaning of its own rather than a stronger [`Key::Stop`]: `x` leaves a
    /// session resumable, `d` does not, so the handlers have to be able to tell
    /// them apart to ask the right question and to refuse the wrong row.
    Remove,
    /// `?`: help.
    Help,
    /// `Ctrl+U`: kill to the start of the draft.
    KillToStart,
    /// `Ctrl+W`: kill the word before the cursor.
    KillWord,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// `Alt+A` / `Ctrl+S`: open the Agent Hub.
    OpenHub,
    /// `Ctrl+P`: open the proactive panel.
    ///
    /// `p` also opens it from CHAT and SIDE; INPUT keeps `p` as text so typing
    /// a word that begins with it never opens an overlay.
    OpenProactive,
    /// Ctrl+O: unfold or fold the tool card under the hub's cursor.
    ///
    /// The chord the PTY card's fold line names. `e` does the same thing for
    /// the dialog composer, where a chord would be typed as text.
    Expand,
    /// A key with no meaning here.
    Ignore,
}

impl Key {
    /// Translate a key event.
    pub fn from_key_event(key: KeyEvent) -> Self {
        // Ctrl+C always means "get me out", even mid-sentence.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Key::Close;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('u') => Key::KillToStart,
                KeyCode::Char('w') => Key::KillWord,
                // The reference's legacy binding: the hub is the one screen
                // that shows every agent, so it gets a chord that cannot be
                // typed by accident.
                KeyCode::Char('s') => Key::OpenHub,
                // The PTY card's fold line says `Ctrl+O`; the hub's fold line
                // is the same line, so the chord has to work here too. `e`
                // stays, because a chord cannot be typed while the dialog
                // composer has focus.
                KeyCode::Char('o') => Key::Expand,
                KeyCode::Char('p') | KeyCode::Char('P') => Key::OpenProactive,
                _ => Key::Ignore,
            };
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            return match key.code {
                KeyCode::Char('a') => Key::OpenHub,
                _ => Key::Ignore,
            };
        }
        match key.code {
            KeyCode::Esc => Key::Cancel,
            KeyCode::Enter => Key::Submit,
            KeyCode::Tab => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    Key::Previous
                } else {
                    Key::Next
                }
            }
            KeyCode::BackTab => Key::Previous,
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Home => Key::Home,
            KeyCode::End => Key::End,
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Delete => Key::Delete,
            KeyCode::Char('j') => Key::Char('j'),
            KeyCode::Char('k') => Key::Char('k'),
            KeyCode::Char('[') => Key::PrevCard,
            KeyCode::Char(']') => Key::NextCard,
            KeyCode::Char('y') => Key::Approve,
            KeyCode::Char('Y') => Key::ApproveTicket,
            KeyCode::Char('n') => Key::Deny,
            KeyCode::Char('x') => Key::Stop,
            KeyCode::Char('a') => Key::Answer,
            KeyCode::Char('d') => Key::Remove,
            KeyCode::Char('?') => Key::Help,
            KeyCode::Char(ch) => Key::Char(ch),
            _ => Key::Ignore,
        }
    }

    /// The character this key types, if any. Only plain characters count: a
    /// modified key is a command, not text.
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

/// What became of a submitted draft.
///
/// The panel clears the composer *after* the shell answers, not before, so the
/// difference between "taken" and "refused" has to travel back with the reply.
/// A refused line that consumed the draft was a message the person watched
/// vanish, and a refusal painted in the success style was worse still: the
/// snapshot then had no such message, so the screen claimed a send that never
/// happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submission {
    /// The supervisor took the line. The composer is consumed, and `reply`
    /// (empty = nothing to add) is written into CHAT.
    Accepted(String),
    /// The line was not sent. The composer keeps the draft and its cursor
    /// exactly as typed, and `notice` (empty = the shell already said it
    /// durably) is the immediate explanation shown under the timeline.
    Rejected(String),
}

/// What the app needs from the shell.
///
/// Every method is an *action*: it is called once per key that names it, and
/// its return value is written back into CHAT as a supervisor line, so feedback
/// always lands where the conversation is instead of in a toast. The two
/// submission methods answer with a [`Submission`] instead, because the panel
/// has to know whether the line was taken before it clears the composer.
pub trait AppHooks {
    /// The current view of the supervisor, pulled on the slow tick and after
    /// every action. Replaces the console data wholesale; UI-owned state
    /// (focus, selection, draft, scroll) survives.
    fn snapshot(&self) -> Snapshot;

    /// Cheap incremental data between snapshots. Pulled once per loop
    /// iteration; the default is "none".
    fn poll_events(&self) -> Vec<PanelEvent> {
        Vec::new()
    }

    /// Advance the shell's own work (a supervisor pass). Called on the slow
    /// tick. Returning `true` means something changed and the frame must be
    /// repainted.
    fn on_idle(&mut self) -> bool {
        false
    }

    /// Send `text` to the supervisor as conversation.
    ///
    /// The shell answers with [`Submission::Accepted`] (the draft is consumed
    /// and the reply line, if any, lands in CHAT) or [`Submission::Rejected`]
    /// (the draft stays in the composer and the notice explains why). A
    /// `String` reply could not tell the two apart, which is how a refused
    /// line was cleared from the composer and reported as sent.
    fn submit(&mut self, text: &str) -> Submission;

    /// Start work from `text` without a supervisor turn in between.
    ///
    /// The panel uses this for the very first thing the person says: with an
    /// empty timeline there is no conversation to continue, so the draft is a
    /// task and not a reply. Every later submission goes to
    /// [`AppHooks::submit`], because from then on the supervisor is the one
    /// deciding what to dispatch. Same acceptance contract as `submit`.
    fn new_task(&mut self, text: &str) -> Submission;

    /// Answer a card: approve it, or deny it.
    fn decide(&mut self, card: &str, approve: bool) -> String;

    /// [`Self::decide`], saying how long an approval stands.
    ///
    /// Defaults to the one-shot answer so a front end that predates scopes —
    /// and every test double — keeps working; the shell overrides it, and `Y`
    /// is the key that passes [`aish_core::ApprovalScope::Ticket`].
    fn decide_scoped(
        &mut self,
        card: &str,
        approve: bool,
        scope: aish_core::ApprovalScope,
    ) -> String {
        let _ = scope;
        self.decide(card, approve)
    }

    /// Remove a scheduled task. Returns the supervisor's reply line.
    ///
    /// A timer fires on its own, so removing one is the only way to stop it:
    /// the panel asks for confirmation first, and this reaches the same
    /// `unschedule` the `/schedule` command uses.
    fn unschedule(&mut self, id: &str) -> String;

    /// Stop a session.
    fn stop_session(&mut self, id: &str) -> String;

    /// Delete a session for good, agent instance and all.
    ///
    /// The panel asks twice and says it cannot be undone, because that is what
    /// this is: the ticket, its durable row and its whole history go, with no
    /// tombstone left behind, so there is no resume to fall back on. A stop
    /// ([`AppHooks::stop_session`]) is the reversible way to make a session
    /// stop working, and the default here says so rather than silently doing
    /// nothing.
    fn delete_session(&mut self, id: &str) -> String {
        format!("▲ {id} {}", aish_i18n::t("shell.board.cannot_delete"))
    }

    /// Revive a settled session from its result card (the hub's `r`).
    ///
    /// A revive is a new generation of the same session: the card is the only
    /// context it starts from, which is why the hub can offer it for `idle`,
    /// `done` and `failed` rows and never for a running one.
    fn revive_session(&mut self, id: &str) -> String {
        format!("▲ {id} {}", aish_i18n::t("shell.board.cannot_revive"))
    }

    /// Answer the question a `◆ 等回答` session is parked on (`a` in SIDE).
    ///
    /// `text` is what the person typed into the answer composer. The default
    /// says the row cannot be answered, which is the honest fallback for a
    /// host that has no supervisor client.
    fn answer_session(&mut self, id: &str, text: &str) -> String {
        let _ = text;
        format!("▲ {id} {}", aish_i18n::t("shell.board.cannot_answer"))
    }

    /// Send `text` to a running worker as another turn in the same session.
    ///
    /// This is what makes the hub's dialog a conversation rather than a
    /// transcript: the worker keeps its model history, its tools and its
    /// approval channel, so a follow-up costs a turn instead of a respawn that
    /// would forget everything already learned.
    ///
    /// The return says whether it reached a worker that can take one. A host
    /// that cannot converse — a one-shot child, a worker that has exited, a
    /// backend with no such channel — returns `false`, and the panel says the
    /// message did not go rather than pretending it did. A follow-up that
    /// silently vanished reads to the person as a worker ignoring them.
    fn converse_session(&mut self, id: &str, text: &str) -> bool {
        let _ = (id, text);
        false
    }

    /// Accept a `◆ 待验收` session's finished work (`a` in SIDE).
    ///
    /// Accepting ends the ticket and releases its dependents; the default
    /// explains itself instead of doing nothing.
    fn accept_session(&mut self, id: &str) -> String {
        format!("▲ {id} {}", aish_i18n::t("shell.board.cannot_accept"))
    }

    /// How many acceptance criteria the work behind `id` was judged against.
    ///
    /// The number is the ticket's contract, not a count the panel can derive:
    /// `a` accepts finished work, and the person agreeing to it should see how
    /// many things were promised. `None` when the host cannot say — the panel
    /// then says the count was not reported rather than inventing one.
    fn review_criteria(&self, id: &str) -> Option<usize> {
        let _ = id;
        None
    }

    /// Recent worker output for `id`, newest last. The hub's inspector shows
    /// it under `Output`; an empty vector means nothing has been written yet.
    fn output_tail(&self, id: &str) -> Vec<String> {
        let _ = id;
        Vec::new()
    }

    /// The structured transcript for `id`, newest last.
    ///
    /// The same information as [`Self::output_tail`] but shaped: a tool call is
    /// a block with its argument summary, a result carries `ok`, and prose can
    /// be rendered as markdown. A host without a block ring returns an empty
    /// vector and the hub falls back to the plain tail.
    fn output_blocks(&self, id: &str) -> Vec<aish_core::OutputBlock> {
        let _ = id;
        Vec::new()
    }

    /// The durable result card for `id`, when the session left one.
    ///
    /// Shown as Result / Acceptance / Artifacts sections in the hub inspector,
    /// so a finished session's report is readable even after its transcript
    /// ring has rotated away.
    fn output_result(&self, id: &str) -> Option<SessionResult> {
        let _ = id;
        None
    }

    /// The detail overlay for one row id (a card, an auto entry, an agenda
    /// item, a session or a watch item). `None` when the shell has nothing more
    /// to say.
    fn open_detail(&self, id: &str) -> Option<Detail>;

    /// Record the person's reaction to one proactive decision.
    ///
    /// The shell maps the action onto [`aish_supervisor::proactive::ProactiveFeedbackKind`]
    /// and returns the line the panel shows. The default explains that this
    /// host cannot send one instead of pretending the feedback was recorded.
    fn proactive_feedback(
        &mut self,
        signal: &str,
        kind: crate::state::ProactiveFeedbackKind,
    ) -> String {
        let _ = (signal, kind);
        crate::text::proactive_feedback_failed(&crate::text::proactive_unavailable())
    }
}

/// One incremental change between snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelEvent {
    /// A new line in CHAT, already worded.
    Message {
        /// True for the supervisor, false for the person.
        sup: bool,
        /// The words.
        text: String,
    },
    /// Something the shell changed that the next `snapshot()` carries; the
    /// panel just repaints.
    Changed,
}

/// Whether any second-press confirmation is armed.
#[cfg(test)]
fn confirm_armed(panel: &Panel) -> bool {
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
struct ConfirmWindow {
    armed_at: Option<Instant>,
}

impl ConfirmWindow {
    /// Track the confirmations after one key press.
    fn observe(&mut self, panel: &Panel, now: Instant) {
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
    fn expire(&mut self, panel: &mut Panel, now: Instant) -> bool {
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
/// caller when that panel is closed.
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
                                    // `run_proactive` returns to its caller as
                                    // soon as the panel that opened it closes.
                                    if start_proactive && panel.proactive_panel.is_none() {
                                        break 'panel;
                                    }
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
fn repaint(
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
fn clock() -> String {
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
fn refresh(panel: &mut Panel, width: u16, height: u16) {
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
fn say(panel: &mut Panel, text: &str) {
    panel.say(text);
}

/// Apply one key. Returns the outcome the loop acts on.
fn apply_key<H: AppHooks>(
    key: Key,
    panel: &mut Panel,
    hooks: &mut H,
    width: u16,
    height: u16,
) -> Outcome {
    if key == Key::Close {
        return Outcome::Close;
    }

    // The hub owns the whole keyboard while it is open: it is a screen, not a
    // pane, so nothing behind it may act on a key.
    if panel.hub.is_some() {
        hub_key(key, panel, hooks, width, height);
        return Outcome::Continue;
    }

    // The hub's open key works from any pane: it is a screen over the console,
    // not a fourth focus, so a person never has to walk to a particular pane
    // first.
    if key == Key::OpenHub {
        let mut hub = crate::hub::Hub::open(&panel.snapshot, panel.side_sel.as_deref());
        // A hub that opens with no transcript shows `Output —` in the column
        // the split view exists to fill, and nothing in `hub_key` runs for
        // this key to correct it.
        sync_hub_output(&mut hub, &panel.snapshot, hooks);
        panel.hub = Some(hub);
        return Outcome::Continue;
    }

    // The proactive panel owns the keyboard while it is open: its keys must
    // never decide a card or move the focus behind it.
    if panel.proactive_panel.is_some() {
        proactive_key(key, panel, hooks);
        refresh(panel, width, height);
        return Outcome::Continue;
    }

    // Ctrl+P opens the proactive panel from any pane, closing any smaller
    // overlay first rather than stacking two overlays.
    if key == Key::OpenProactive {
        panel.open_proactive();
        return Outcome::Continue;
    }

    // An overlay owns the keyboard until it closes (§3): every other key is
    // swallowed, so a stray `y` can never decide a card behind it.
    if panel.overlay_open() {
        match key {
            Key::Cancel | Key::Submit | Key::Help | Key::Char('q') => panel.close_overlays(),
            // Long content scrolls: a full command with its rationale does not
            // fit 60% of any screen, and a detail that cannot be read to the end
            // is a detail that hides the thing the user pressed Enter for.
            Key::Up | Key::Char('k') => {
                panel.detail_scroll = panel.detail_scroll.saturating_sub(1);
            }
            Key::Down | Key::Char('j') => {
                panel.detail_scroll = panel.detail_scroll.saturating_add(1);
            }
            Key::PageUp => {
                panel.detail_scroll = panel.detail_scroll.saturating_sub(10);
            }
            Key::PageDown => {
                panel.detail_scroll = panel.detail_scroll.saturating_add(10);
            }
            _ => {}
        }
        return Outcome::Continue;
    }

    match key {
        Key::Next | Key::Previous => {
            // An open answer composer owns the keyboard: `Tab` used to walk the
            // focus away mid-answer, leaving the half-typed words in a buffer
            // the INPUT pane then owned — where an `Esc` cleared them and a
            // later Enter in SIDE sent whatever had been typed since as the
            // answer. The composer now has its own buffer, and `Tab` says so
            // instead of silently moving the focus.
            if panel.answering.is_some() {
                say(panel, &crate::text::answer_owns_the_keyboard());
                return Outcome::Continue;
            }
            let focus = if key == Key::Next {
                panel.focus.next()
            } else {
                panel.focus.previous()
            };
            enter_focus(panel, focus, width, height);
            return Outcome::Continue;
        }
        Key::Cancel => {
            if panel.confirm_stop.take().is_some() {
                return Outcome::Continue;
            }
            if panel.confirm_unschedule.take().is_some() {
                return Outcome::Continue;
            }
            if panel.confirm_delete.take().is_some() {
                return Outcome::Continue;
            }
            // An open answer composer is dismissed by Esc before the focus rule
            // runs: Esc must mean "abandon this answer", never "move the
            // keyboard" while a question's reply is half-typed. `close_answer`
            // drops the answer words and restores the parked conversation
            // draft, so abandoning an answer never costs a half-typed message.
            if panel.answering.is_some() {
                let id = panel.answering.clone().unwrap_or_default();
                panel.close_answer();
                say(panel, &crate::text::answer_abandoned(&id));
                return Outcome::Continue;
            }
            panel.focus = Focus::Input;
            return Outcome::Continue;
        }
        _ => {}
    }

    match panel.focus {
        Focus::Input => input_key(key, panel, hooks),
        Focus::Chat => chat_key(key, panel, hooks),
        Focus::Side => side_key(key, panel, hooks),
    }
    // One refresh for every key: a key can move the selection, append a line or
    // change what the hook returned, and the geometry keys read (SIDE rows, the
    // CHAT scroll bound) must describe the frame the *next* key acts on.
    refresh(panel, width, height);
    Outcome::Continue
}

/// Move focus, applying the per-pane entry rules (§3): CHAT lands on the oldest
/// pending card, and any focus change disarms a pending stop.
fn enter_focus(panel: &mut Panel, focus: Focus, width: u16, height: u16) {
    panel.confirm_stop = None;
    panel.confirm_unschedule = None;
    panel.confirm_delete = None;
    match focus {
        Focus::Chat => {
            panel.focus_chat();
            // The selection may have moved to a card above the fold; refresh so
            // the scroll bound matches the frame the next key will act on.
            refresh(panel, width, height);
        }
        other => {
            panel.focus = other;
            refresh(panel, width, height);
        }
    }
}

/// The largest meaningful inspector scroll for the selected agent.
///
/// A free function rather than a closure: the key handler mutates the hub's
/// scroll in the same arm that reads this bound, and a closure would hold the
/// hub borrowed across the write.
fn hub_scroll_max(
    hub: &crate::hub::Hub,
    snapshot: &Snapshot,
    text_width: u16,
    body_rows: u16,
) -> u16 {
    let showing_selected = hub.output_id.as_deref() == hub.selected.as_deref();
    let output: &[String] = if showing_selected { &hub.output } else { &[] };
    let blocks: &[aish_core::OutputBlock] = if showing_selected { &hub.blocks } else { &[] };
    // The dialog drops the metadata sections, so its row count differs from
    // the inspector's even at the same width: measuring the bound with the
    // inspector's rows would let `PgDn` bank rows the painter never draws.
    let rows = if hub.screen == crate::hub::HubScreen::Dialog {
        crate::hub::dialog(
            hub.selected(snapshot),
            blocks,
            output,
            text_width,
            &hub.expanded,
        )
    } else {
        crate::hub::inspector(
            hub.selected(snapshot),
            blocks,
            output,
            text_width,
            &hub.expanded,
            hub.result.as_ref(),
        )
    };
    crate::hub::max_scroll(&rows, text_width, body_rows)
}

/// Whether the open inspector is watching an agent that is running right now.
///
/// Only a running agent produces new transcript, and only an open inspector
/// with a resolved id reads one; every other frame can wait for the slow tick.
fn hub_live(panel: &Panel) -> bool {
    let Some(hub) = panel.hub.as_ref() else {
        return false;
    };
    if hub.output_id.is_none() {
        return false;
    }
    // `Listening` as well as `Running`: an ACP worker (omp, opencode) stays
    // resident between turns, and its transcript keeps growing while the person
    // reads it — a follow-up prompt's tool calls arrive with no state change to
    // announce them. Gating the fast tick on `Running` alone left an omp dialog
    // frozen at whatever the last snapshot happened to carry.
    hub.selected(&panel.snapshot)
        .is_some_and(|row| matches!(row.state, SessionState::Running | SessionState::Listening))
}

/// Re-read the selected agent's live transcript on the fast tick.
///
/// The inspector shows a worker's output, which is not part of the snapshot: it
/// is a pair of rings the shell keeps appending to (structured blocks when the
/// worker has them, plain lines otherwise). The read is a mutex + slice copy,
/// so it cannot stall the frame loop. Returns whether anything changed.
fn refresh_hub_output<H: AppHooks>(panel: &mut Panel, hooks: &H) -> bool {
    let Some(hub) = panel.hub.as_mut() else {
        return false;
    };
    let Some(id) = hub.output_id.clone() else {
        return false;
    };
    let blocks = hooks.output_blocks(&id);
    let tail = hooks.output_tail(&id);
    let result = hooks.output_result(&id);
    let changed = blocks != hub.blocks || tail != hub.output || result != hub.result;
    if changed {
        hub.blocks = blocks;
        hub.output = tail;
        hub.result = result;
    }
    changed
}

/// Move a following dialog to its newest row.
///
/// Called after the transcript grows: the reply arrives at the bottom, and a
/// dialog that stays where it was shows the person the top of a conversation
/// while the answer they are waiting for is painted below the frame. The bound
/// depends on the terminal, so it is computed here rather than stored: a resize
/// changes it.
fn follow_hub_tail(panel: &mut Panel, width: u16, height: u16) {
    let Some(hub) = panel.hub.as_mut() else {
        return;
    };
    if !hub.following || hub.screen != crate::hub::HubScreen::Dialog {
        return;
    }
    let snapshot = panel.snapshot.clone();
    let text_width = crate::hub::dialog_text_width(width);
    // The same body height `hub_key` measures its scroll bound against.
    let body_rows = height.saturating_sub(3);
    hub.scroll = hub_scroll_max(hub, &snapshot, text_width, body_rows);
}

/// The hub's keys. Every key the hub does not name is swallowed: the screen
/// behind it must never act on a keystroke meant for the roster.
///
/// `Esc` walks back one screen at a time — filter, then detail, then the
/// console — so the selection (the hub's id anchor) survives every step.
fn hub_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H, width: u16, height: u16) {
    let Some(mut hub) = panel.hub.take() else {
        return;
    };
    let snapshot = panel.snapshot.clone();
    let split = crate::hub::split(width);
    let text_width = if hub.screen == crate::hub::HubScreen::Dialog {
        crate::hub::dialog_text_width(width)
    } else {
        crate::hub::inspector_text_width(width)
    };
    let body_rows = height.saturating_sub(3);
    // Feedback the hub writes back to CHAT, applied after the hub is restored
    // (the panel owns the hint row, the hub owns the screen).
    let mut note: Option<String> = None;
    let mut close = false;

    // A filter being typed owns printable keys: `/` is what starts it, and
    // every other key would otherwise be a command the person cannot see.
    if hub.filtering {
        match key {
            Key::Char(ch) => hub.filter_push(ch, &snapshot),
            Key::Backspace => hub.filter_backspace(&snapshot),
            Key::Submit => hub.filtering = false,
            Key::Cancel => hub.filter_clear(&snapshot),
            _ => {}
        }
        panel.hub = Some(hub);
        return;
    }

    // A dialog message being composed owns the keyboard: the screen behind it
    // must never act on a keystroke meant for the worker.
    if let Some(id) = panel.conversing.clone() {
        match key {
            Key::Char(ch) => panel.insert_char(ch),
            // `from_key_event` turns `y`, `n`, `a`, `x`, `d` and `?` into
            // commands, so a composer that matched only `Key::Char` could not
            // type them — the most ordinary letters in a sentence. The INPUT
            // pane already types them through `text_of`; this is the same rule.
            other if typed_char(other).is_some() => {
                if let Some(ch) = typed_char(other) {
                    panel.insert_char(ch);
                }
            }
            Key::Backspace => panel.backspace(),
            Key::Delete => panel.delete_forward(),
            Key::Left => panel.move_cursor(-1),
            Key::Right => panel.move_cursor(1),
            Key::Home => panel.jump_cursor(false),
            Key::End => panel.jump_cursor(true),
            Key::KillToStart => panel.kill_to_start(),
            Key::KillWord => panel.kill_word(),
            Key::Submit => {
                let Some(text) = panel.take_converse() else {
                    // An empty Enter must not reach the worker; the composer
                    // stays open so the person can type something.
                    panel.hub = Some(hub);
                    return;
                };
                if hooks.converse_session(&id, &text) {
                    panel.close_converse();
                    // The answer is about to arrive below; be there when it
                    // does. Sending is a deliberate act, so following resumes
                    // even if the person had scrolled back to read something.
                    hub.following = true;
                } else {
                    // The worker cannot take a follow-up. Say so and put the
                    // words back: reporting a message as sent when it was not
                    // reads as a worker that ignored the person.
                    panel.draft = text;
                    panel.cursor = panel.draft.chars().count();
                    note = Some(crate::text::cannot_converse(&id));
                }
            }
            Key::Cancel => panel.close_converse(),
            _ => {}
        }
        panel.hub = Some(hub);
        if let Some(text) = note {
            say(panel, &text);
        }
        return;
    }

    // An armed `x` is answered first: the same key confirms, anything else
    // disarms and falls through to the normal handler.
    if let Some(armed) = hub.confirm_stop.take() {
        if key == Key::Stop {
            note = Some(hooks.stop_session(&armed));
            panel.hub = Some(hub);
            say(panel, &note.unwrap_or_default());
            return;
        }
        if key == Key::Cancel {
            panel.hub = Some(hub);
            return;
        }
    }
    // An armed `d` follows the same rule and is checked on its own: the two
    // ask for different things, so only `d` may confirm a delete and only `x`
    // a stop.
    if let Some(armed) = hub.confirm_delete.take() {
        if key == Key::Remove {
            note = Some(hooks.delete_session(&armed));
            panel.hub = Some(hub);
            say(panel, &note.unwrap_or_default());
            return;
        }
        if key == Key::Cancel {
            panel.hub = Some(hub);
            return;
        }
    }

    // The inspector scrolls; the roster moves the cursor. A narrow screen in
    // inspector mode scrolls, because the roster is not on screen.
    let scrolling = matches!(
        hub.screen,
        crate::hub::HubScreen::Detail | crate::hub::HubScreen::Dialog
    ) || (!split && hub.narrow_detail);

    match key {
        Key::Cancel => match hub.screen {
            // Back one screen, cursor intact: the dialog returns to the
            // detail it was opened from, not to the roster, so `Esc` still
            // means "undo the step I just took".
            crate::hub::HubScreen::Dialog => {
                hub.screen = crate::hub::HubScreen::Detail;
                hub.scroll = 0;
            }
            crate::hub::HubScreen::Detail => {
                // Back to the roster, cursor intact.
                hub.screen = crate::hub::HubScreen::Roster;
                hub.scroll = 0;
            }
            crate::hub::HubScreen::Roster if !split && hub.narrow_detail => {
                hub.narrow_detail = false;
            }
            crate::hub::HubScreen::Roster if !hub.filter.is_empty() => {
                hub.filter_clear(&snapshot);
            }
            crate::hub::HubScreen::Roster => close = true,
        },
        // `Tab` is the narrow-screen swap; on a wide screen both columns are
        // already up, so it has nothing to do.
        Key::Next | Key::Previous if !split && hub.screen == crate::hub::HubScreen::Roster => {
            hub.narrow_detail = !hub.narrow_detail;
        }
        Key::Next | Key::Previous => {}
        Key::Up | Key::Char('k') => {
            if scrolling {
                hub.scroll = hub.scroll.saturating_sub(1);
                // Reading back through a transcript is a decision to stop
                // following it: a line being read must not slide away as the
                // worker keeps talking.
                hub.following = false;
            } else {
                hub.step(&snapshot, -1);
            }
        }
        Key::Down | Key::Char('j') => {
            if scrolling {
                let max = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.scroll = hub.scroll.saturating_add(1).min(max);
                // Reaching the bottom is the same as asking to follow.
                hub.following = hub.scroll >= max;
            } else {
                hub.step(&snapshot, 1);
            }
        }
        Key::PageUp => {
            if scrolling {
                hub.scroll = hub.scroll.saturating_sub(10);
                hub.following = false;
            } else {
                hub.step(&snapshot, -crate::hub::page_step());
            }
        }
        Key::PageDown => {
            if scrolling {
                let max = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.scroll = hub.scroll.saturating_add(10).min(max);
                hub.following = hub.scroll >= max;
            } else {
                hub.step(&snapshot, crate::hub::page_step());
            }
        }
        Key::Home => {
            if scrolling {
                hub.scroll = 0;
                hub.following = false;
            } else {
                hub.jump(&snapshot, false);
            }
        }
        Key::End => {
            if scrolling {
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                // Back at the newest row: follow it again, so the reply that
                // arrives next is on screen without another key.
                hub.following = true;
            } else {
                hub.jump(&snapshot, true);
            }
        }
        Key::Submit => match hub.screen {
            // The dialog is the conversation with nothing else on screen, so
            // from the detail the same key that opened it goes one step
            // further in; from the roster it stays the detail.
            crate::hub::HubScreen::Detail => {
                hub.screen = crate::hub::HubScreen::Dialog;
                sync_hub_output(&mut hub, &snapshot, hooks);
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.following = true;
            }
            // Opening the detail is the hub's own screen change; the transcript
            // buffers follow the cursor via `sync_hub_output`, so this arm only
            // has to say which screen is up.
            crate::hub::HubScreen::Roster if hub.selected(&snapshot).is_some() => {
                hub.screen = crate::hub::HubScreen::Detail;
            }
            // Re-entering the dialog must not rewind: the buffers already hold
            // this agent and the scroll position is the reader's place.
            crate::hub::HubScreen::Dialog => {}
            _ => note = Some(crate::text::no_agent()),
        },
        // `t` reaches the conversation in one step from the roster, for a
        // person who wants to read rather than to inspect.
        Key::Char('t') if hub.screen == crate::hub::HubScreen::Roster => {
            if hub.selected(&snapshot).is_some() {
                hub.screen = crate::hub::HubScreen::Dialog;
                // Point the transcript buffers at this agent *before* measuring
                // the bottom: `sync_hub_output` runs again at the end of this
                // function and resets `scroll`, so a bound computed here would
                // be measured against whatever the previous selection held.
                sync_hub_output(&mut hub, &snapshot, hooks);
                // At the newest row, following it. `scroll = 0` is the *top* of
                // the transcript, which for a conversation that has been going
                // for a while is not where the person wants to be.
                hub.scroll = hub_scroll_max(&hub, &snapshot, text_width, body_rows);
                hub.following = true;
            } else {
                note = Some(crate::text::no_agent());
            }
        }
        // Typing in a live dialog starts the message. `i` used to be the only
        // way in, which is a mode a person has to already know about — and the
        // hint line was the only place that said so. The scroll keys keep their
        // meaning because scrolling a transcript is the other thing a dialog is
        // for; every other key is a character the composer opens for.
        other
            if hub.screen == crate::hub::HubScreen::Dialog
                && hub
                    .selected(&snapshot)
                    .is_some_and(|row| row.state == SessionState::Listening)
                && typed_char(other).is_some() =>
        {
            if let Some(id) = hub.selected(&snapshot).map(|row| row.id.clone()) {
                let ch = typed_char(other).unwrap_or_default();
                panel.open_converse(&id);
                panel.insert_char(ch);
                panel.hub = Some(hub);
                return;
            }
        }
        // `e` or `Ctrl+O` unfolds the tool results on screen, or folds them
        // again.
        Key::Char('e') | Key::Expand => {
            let blocks = std::mem::take(&mut hub.blocks);
            hub.toggle_expanded(&blocks);
            hub.blocks = blocks;
        }
        // `y`/`n` decide a card, and a hub screen has no card to decide. The
        // keys were swallowed silently, which reads as a broken keyboard rather
        // than as a screen with nothing to approve.
        Key::Approve | Key::ApproveTicket | Key::Deny
            if hub.screen == crate::hub::HubScreen::Dialog =>
        {
            note = Some(crate::text::approvals_live_in_chat());
        }
        // `i` opens the dialog composer: type another message for this agent.
        Key::Char('i') if hub.screen == crate::hub::HubScreen::Dialog => {
            match hub.selected(&snapshot) {
                Some(row) => {
                    let id = row.id.clone();
                    panel.open_converse(&id);
                }
                None => note = Some(crate::text::no_agent()),
            }
        }
        Key::Char('/') if hub.screen == crate::hub::HubScreen::Roster => {
            hub.filtering = true;
        }
        Key::Char('/') => {}
        Key::Char('r') => match hub.selected(&snapshot) {
            Some(row) if crate::hub::can_revive(row.state) => {
                let id = row.id.clone();
                note = Some(hooks.revive_session(&id));
            }
            Some(row) => note = Some(crate::hub::revive_refusal(row.state).to_string()),
            None => note = Some(crate::text::no_agent()),
        },
        // A dialog is a conversation, not a roster. `d` and `x` armed a delete
        // and a stop from there too, so a stray letter while reading could
        // destroy the session being read. They belong to the screens that list
        // sessions, where the thing to be destroyed is visible. This arm has to
        // come first: the two below it match every `Key::Stop` / `Key::Remove`.
        Key::Remove | Key::Stop if hub.screen == crate::hub::HubScreen::Dialog => {
            note = Some(crate::text::session_actions_live_in_roster());
        }
        Key::Stop => match hub.selected(&snapshot) {
            Some(row) if crate::hub::can_stop(row.state) => {
                let id = row.id.clone();
                hub.confirm_stop = Some(id.clone());
                note = Some(crate::text::confirm_stop(&id));
            }
            Some(row) => note = Some(crate::hub::stop_refusal(row.state).to_string()),
            None => note = Some(crate::text::no_agent()),
        },
        Key::Remove => match hub.selected(&snapshot) {
            // Deleting a running agent is allowed: the supervisor cancels the
            // turn before it drops the rows, so the refusal a stop has for a
            // settled row has no counterpart here.
            Some(row) => {
                let id = row.id.clone();
                hub.confirm_delete = Some(id.clone());
                note = Some(crate::hub::delete_question(&id));
            }
            None => note = Some(crate::text::no_agent()),
        },
        Key::Help => note = Some(crate::text::hub_help()),
        _ => {}
    }

    // The inspector paints the transcript only for the agent `output_id` names,
    // so a cursor that moved without this leaves the column reading `Output —`
    // while the roster is being browsed: the one thing the split view exists to
    // show would need a trip through the detail screen to appear at all.
    if !close {
        sync_hub_output(&mut hub, &snapshot, hooks);
        panel.hub = Some(hub);
    }
    if let Some(text) = note {
        say(panel, &text);
    }
}

/// Point the hub's transcript buffers at the selected agent.
///
/// A no-op when they already belong to it, so a key that does not move the
/// cursor costs nothing; `refresh_hub_output` keeps the same pair current on
/// the fast tick for an agent that is still running.
fn sync_hub_output<H: AppHooks>(hub: &mut crate::hub::Hub, snapshot: &Snapshot, hooks: &H) {
    let selected = hub.selected(snapshot).map(|row| row.id.clone());
    if hub.output_id == selected {
        return;
    }
    hub.output_id = selected.clone();
    hub.scroll = 0;
    // Indices into the previous agent's blocks mean nothing here: the same
    // index in a different transcript is a different result, so a card that
    // was unfolded would unfold an unrelated one.
    hub.expanded.clear();
    match selected {
        Some(id) => {
            hub.output = hooks.output_tail(&id);
            hub.blocks = hooks.output_blocks(&id);
            hub.result = hooks.output_result(&id);
        }
        None => {
            hub.output.clear();
            hub.blocks.clear();
            hub.result = None;
        }
    }
}

/// INPUT's keys (§3).
fn input_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    match key {
        Key::Char(ch) => panel.insert_char(ch),
        Key::Left => panel.move_cursor(-1),
        Key::Right => panel.move_cursor(1),
        Key::Home => panel.jump_cursor(false),
        Key::End => panel.jump_cursor(true),
        Key::Backspace => panel.backspace(),
        Key::Delete => panel.delete_forward(),
        Key::KillToStart => panel.kill_to_start(),
        Key::KillWord => panel.kill_word(),
        Key::Up => {
            if panel.draft.is_empty() {
                panel.scroll_chat(1);
            }
        }
        Key::Down => {
            if panel.draft.is_empty() {
                panel.scroll_chat(-1);
            }
        }
        Key::PageUp => {
            if panel.draft.is_empty() {
                panel.scroll_chat(10);
            }
        }
        Key::PageDown => {
            if panel.draft.is_empty() {
                panel.scroll_chat(-10);
            }
        }
        // A `?` in a message is a question mark, not a request for help.
        Key::Help => {
            if panel.draft.is_empty() {
                panel.help = true;
            } else {
                panel.insert_char('?');
            }
        }
        Key::Submit => {
            // A blank Enter never reaches the supervisor; it only tidies the
            // composer, because whitespace is not a message.
            if panel.draft.trim().is_empty() {
                let _ = panel.take_draft();
            } else {
                // Nothing has happened yet: the draft is the first task, not a
                // reply to a supervisor that has not spoken.
                let cold = !panel.has_conversation();
                let outcome = if cold {
                    hooks.new_task(&panel.draft)
                } else {
                    hooks.submit(&panel.draft)
                };
                // The person's own line is the shell's to record: it keeps the
                // dialogue the planner reads, so echoing it here as well showed
                // the same sentence twice as soon as the next snapshot merged
                // both copies. Re-reading the snapshot is what makes the line
                // appear at once instead of on the next slow tick.
                //
                // The draft is consumed only after the shell has taken it: a
                // refused line (a planner round still in flight, a guard
                // block) stays in the composer, so the person can send it
                // again instead of retyping it — and a refusal is never
                // painted in the success style, because the snapshot has no
                // such message.
                panel.apply_snapshot(hooks.snapshot());
                match outcome {
                    Submission::Accepted(reply) => {
                        let _ = panel.take_draft();
                        say(panel, &reply);
                        panel.follow_chat();
                    }
                    Submission::Rejected(notice) => {
                        // An empty notice means the shell already said why in
                        // CHAT (a durable note), so there is nothing to add —
                        // and clearing the hint here would erase an unrelated
                        // line the person is still reading.
                        if !notice.is_empty() {
                            say(panel, &notice);
                        }
                    }
                }
            }
        }
        // `[` and `]` are ordinary characters here.
        Key::PrevCard => panel.insert_char('['),
        Key::NextCard => panel.insert_char(']'),
        // Everything else types its own character.
        other => {
            if let Some(ch) = text_of(other) {
                panel.insert_char(ch);
            }
        }
    }
}

/// The character a key contributes to a draft, if it is one.
///
/// `from_key_event` turns `y`, `n`, `a`, `x`, `d`, `?`, `[` and `]` into
/// commands, so a draft cannot ask "is this a `Key::Char`" — "append" would
/// arrive as `Char('p')`, `Answer`, `Char('p')`… and the `a` would be lost.
fn typed_char(key: Key) -> Option<char> {
    match key {
        Key::Char(ch) => Some(ch),
        Key::PrevCard => Some('['),
        Key::NextCard => Some(']'),
        other => text_of(other),
    }
}

/// The character a bare letter key contributes when the pane has no command
/// for it.
fn text_of(key: Key) -> Option<char> {
    Some(match key {
        Key::Approve => 'y',
        Key::ApproveTicket => 'Y',
        Key::Deny => 'n',
        Key::Stop => 'x',
        Key::Answer => 'a',
        Key::Remove => 'd',
        // `?` asks for help on a pane with nothing typed; in a draft it is a
        // question mark, which is what a question to a worker is full of.
        Key::Help => '?',
        _ => return None,
    })
}

/// CHAT's keys (§3).
fn chat_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    // A selected proactive card owns its feedback keys inline. With no selected
    // proactive card the keys fall through to the existing pane behaviour
    // (typing in INPUT, or card deny for `n`).
    if let Some(kind) = inline_feedback_kind(key) {
        if let Some(signal) = panel
            .selected_card()
            .and_then(|card| card.proactive_signal.clone())
        {
            if panel.card_hidden {
                panel.card_pin = true;
                panel.free_scroll = false;
                say(panel, &crate::text::card_out_of_view());
                return;
            }
            let reply = hooks.proactive_feedback(&signal, kind);
            say(panel, &reply);
            return;
        }
    }
    match key {
        Key::Up | Key::Char('k') => panel.scroll_chat(1),
        Key::Down | Key::Char('j') => panel.scroll_chat(-1),
        Key::PageUp => panel.scroll_chat(10),
        Key::PageDown => panel.scroll_chat(-10),
        Key::End | Key::Char('G') => panel.follow_chat(),
        Key::PrevCard => panel.step_card(-1),
        Key::NextCard => panel.step_card(1),
        Key::Approve | Key::ApproveTicket | Key::Deny => {
            let Some(card) = panel.selected_card() else {
                say(panel, &crate::text::no_card_selected());
                return;
            };
            // `y`/`n` must never decide a card the person cannot see. The
            // selection can point at a card that a hand scroll pushed off
            // screen; approving it blind would answer a question that was never
            // read. Bring it into view instead and say so, so the second press
            // decides what is now on screen.
            if panel.card_hidden {
                panel.card_pin = true;
                panel.free_scroll = false;
                say(panel, &crate::text::card_out_of_view());
                return;
            }
            let id = card.id.clone();
            let approve = key != Key::Deny;
            let scope = if key == Key::ApproveTicket {
                aish_core::ApprovalScope::Ticket
            } else {
                aish_core::ApprovalScope::Once
            };
            let reply = hooks.decide_scoped(&id, approve, scope);
            // Adopt the decision locally before re-anchoring. `reanchor_cards`
            // reads `self.snapshot`, which still lists this card as pending
            // until the next slow tick, so without this the selection stayed on
            // it and a second `y`/`n` inside 500 ms answered the same card
            // twice. Marking it `Submitted` drops it out of `pending()`, so the
            // re-anchor hands the cursor to the next card that still needs an
            // answer — and the card can never be decided a second time, because
            // `selected_card` no longer returns it.
            panel.mark_submitted(&id);
            panel.reanchor();
            // A decision can select an older pending card while the shell
            // appends the result at the timeline's end. Keep that new result
            // visible instead of letting the old card's pin hide it.
            panel.follow_chat();
            say(panel, &reply);
        }
        Key::Submit => {
            let Some(card) = panel.selected_card() else {
                say(panel, &crate::text::no_card_selected());
                return;
            };
            let id = card.id.clone();
            match hooks.open_detail(&id) {
                Some(detail) => {
                    panel.detail = Some(detail);
                    panel.detail_scroll = 0;
                }
                // A silent Enter reads as a broken key: say why nothing opened.
                None => say(panel, &crate::text::no_detail(&id)),
            }
        }
        Key::Stop => say(panel, &crate::text::stop_only_side()),
        Key::Remove => say(panel, &crate::text::delete_only_side()),
        Key::Help => panel.help = true,
        Key::Char('p') => panel.open_proactive(),
        // A printable character pulls the keyboard back to INPUT and types
        // there, so typing never dead-ends in a scrollable pane. The action
        // keys above are matched first, which is what keeps `y`/`n`/`u`/`x`
        // out of the draft when they mean something here.
        Key::Char(ch) => {
            panel.focus = Focus::Input;
            panel.insert_char(ch);
        }
        _ => {}
    }
}

/// The inline proactive-feedback action a CHAT key means, if any.
fn inline_feedback_kind(key: Key) -> Option<crate::state::ProactiveFeedbackKind> {
    use crate::state::ProactiveFeedbackKind;
    match key {
        Key::Char('u') => Some(ProactiveFeedbackKind::Useful),
        Key::Char('N') => Some(ProactiveFeedbackKind::NotUseful),
        Key::Char('s') => Some(ProactiveFeedbackKind::NotNow),
        Key::Char('m') => Some(ProactiveFeedbackKind::MuteCategory),
        Key::Char('M') => Some(ProactiveFeedbackKind::UnmuteCategory),
        _ => None,
    }
}

/// SIDE's keys (§3).
fn side_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    // An open answer composer is answered first: Enter sends it, Esc closes
    // it, anything else keeps typing into it. The composer owns the keyboard
    // for as long as it is open, which is what keeps a later `a` on another
    // row from repointing the answer mid-sentence.
    if let Some(armed) = panel.answering.clone() {
        match key {
            Key::Submit => {
                let answer = panel.take_answer();
                panel.close_answer();
                match answer {
                    Some(text) => {
                        let reply = hooks.answer_session(&armed, &text);
                        say(panel, &reply);
                    }
                    None => say(panel, &crate::text::empty_answer(&armed)),
                }
                return;
            }
            Key::Cancel => {
                // Abandon the answer, not the conversation: `close_answer` drops
                // the answer words and restores the parked conversation draft.
                panel.close_answer();
                say(panel, &crate::text::answer_abandoned(&armed));
                return;
            }
            Key::Close => return,
            _ => {
                // Typing, backspace, motion: the composer is an INPUT editor
                // parked on the SIDE focus.
                panel.insert_or_edit(key);
                return;
            }
        }
    }
    // An armed stop is answered first: `x` confirms, anything else disarms.
    if let Some(armed) = panel.confirm_stop.clone() {
        if key == Key::Stop {
            let reply = hooks.stop_session(&armed);
            panel.confirm_stop = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_stop = None;
        if key == Key::Cancel {
            return;
        }
    }
    // The unschedule confirmation follows the same rule, and is checked
    // separately so a stop can never be confirmed by a schedule row.
    if let Some(armed) = panel.confirm_unschedule.clone() {
        if key == Key::Stop {
            let reply = hooks.unschedule(&armed);
            panel.confirm_unschedule = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_unschedule = None;
        if key == Key::Cancel {
            return;
        }
    }
    // A hard delete is answered by `d` and nothing else: `x` confirms a stop,
    // which is a different promise (the session comes back with a resume), so
    // arming one must never let the other fire.
    if let Some(armed) = panel.confirm_delete.clone() {
        if key == Key::Remove {
            let reply = hooks.delete_session(&armed);
            panel.confirm_delete = None;
            say(panel, &reply);
            return;
        }
        panel.confirm_delete = None;
        if key == Key::Cancel {
            return;
        }
    }
    match key {
        Key::Up | Key::Char('k') => panel.step_side(-1),
        Key::Down | Key::Char('j') => panel.step_side(1),
        Key::PageUp => panel.step_side_section(-1),
        Key::PageDown => panel.step_side_section(1),
        Key::Stop => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            // A scheduled task is removed by `x` too: it is the one row whose
            // whole purpose is to run later, so stopping it is the action its
            // selection implies. A session is the other.
            if item.section == Section::Auto {
                let id = item.id.clone();
                let scheduled = panel
                    .snapshot
                    .auto
                    .iter()
                    .any(|row| matches!(row, AutoRow::Schedule(timer) if timer.id == id));
                if !scheduled {
                    say(panel, &crate::text::stop_only_schedule_or_session());
                    return;
                }
                panel.confirm_unschedule = Some(id.clone());
                say(panel, &crate::text::confirm_unschedule(&id));
                return;
            }
            if item.section != Section::Sessions {
                say(panel, &crate::text::stop_only_sessions());
                return;
            }
            let id = item.id.clone();
            let idle = panel
                .snapshot
                .sessions
                .iter()
                .any(|row| row.id == id && row.state == SessionState::Idle);
            if idle {
                say(panel, &crate::text::idle_nothing_to_stop(&id));
                return;
            }
            panel.confirm_stop = Some(id.clone());
            say(panel, &crate::text::confirm_stop(&id));
        }
        // `d` removes a session for good, and only a SESSIONS row can be one.
        // An AGENDA row is a ticket in the agenda, not a session object; a
        // timer is scheduled work. Neither has a session to delete, so each
        // says why instead of arming a confirmation that could only fail later.
        Key::Remove => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            if item.section == Section::Auto {
                say(panel, &crate::text::delete_only_timer());
                return;
            }
            if item.section != Section::Sessions {
                say(panel, &crate::text::delete_only_sessions());
                return;
            }
            let id = item.id.clone();
            // A deleted session cannot be resumed, so the row says that once
            // before arming: the second press is the person agreeing to lose
            // it, not discovering it.
            panel.confirm_delete = Some(id.clone());
            say(panel, &crate::hub::delete_question(&id));
        }
        Key::Submit => {
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            let id = item.id.clone();
            // A scheduled task is one line on the column; the overlay is the
            // only place its full text is readable. The data is already in the
            // snapshot, so this is a projection, not another read.
            if item.section == Section::Auto {
                let detail = panel.snapshot.auto.iter().find_map(|row| match row {
                    AutoRow::Schedule(row) if row.id == id => {
                        Some(crate::text::schedule_detail(row))
                    }
                    _ => None,
                });
                match detail {
                    Some(detail) => {
                        panel.detail = Some(detail);
                        panel.detail_scroll = 0;
                    }
                    None => say(panel, &crate::text::no_detail(&id)),
                }
                return;
            }
            // An agent row opens the Agent Hub's full-screen detail: the small
            // overlay cannot show a worker's live output, and the hub is where
            // the same row is read in full.
            // A SESSIONS row is already a session label; an AGENDA row is a
            // ticket id whose `session` column names the agent working it.
            // Every other section keeps the overlay.
            let agent = match item.section {
                Section::Sessions => panel.snapshot.sessions.iter().any(|row| row.id == id),
                Section::Agenda => panel
                    .snapshot
                    .agenda
                    .iter()
                    .any(|row| row.id == id && !row.session.is_empty()),
                _ => false,
            };
            if agent {
                let mut hub = crate::hub::Hub::open(&panel.snapshot, Some(&id));
                hub.screen = crate::hub::HubScreen::Detail;
                hub.output = hub
                    .selected
                    .as_deref()
                    .map(|session| hooks.output_tail(session))
                    .unwrap_or_default();
                hub.blocks = hub
                    .selected
                    .as_deref()
                    .map(|session| hooks.output_blocks(session))
                    .unwrap_or_default();
                hub.output_id = hub.selected.clone();
                panel.hub = Some(hub);
                return;
            }
            match hooks.open_detail(&id) {
                Some(detail) => {
                    panel.detail = Some(detail);
                    panel.detail_scroll = 0;
                }
                None => say(panel, &crate::text::no_detail(&id)),
            }
        }
        Key::Approve | Key::Deny => say(panel, &crate::text::approvals_live_in_chat()),
        Key::Answer => {
            // `a` means two different acts, decided by the row the person is
            // on: a `◆ 等回答` session is answered (composer opens), a
            // `◆ 待验收` session's finished work is accepted. Any other row
            // has no answer to give, and says so instead of opening a
            // composer that could only be refused later.
            let Some(item) = panel.selected_side() else {
                say(panel, &crate::text::no_side_row());
                return;
            };
            if item.section != Section::Sessions {
                say(panel, &crate::text::answer_only_sessions());
                return;
            }
            let id = item.id.clone();
            let state = panel
                .snapshot
                .sessions
                .iter()
                .find(|row| row.id == id)
                .map(|row| row.state);
            match state {
                Some(SessionState::Answer) => {
                    panel.open_answer(&id);
                    // Focus stays on SIDE: the answering block at the top of
                    // this handler owns every key while the composer is open
                    // and forwards typing to the draft, so Enter can never be
                    // mistaken for an ordinary conversation submit. The
                    // conversation's own draft is parked by `open_answer`, so
                    // neither `Tab` nor an INPUT `Esc` can destroy either one.
                    say(panel, &crate::text::answering_prompt(&id));
                }
                Some(SessionState::Review) => {
                    // Accepting finished work is the one press that ends the
                    // ticket, so the line names the work and how many criteria
                    // were promised: "accept the job" without saying what is
                    // being accepted is what left the board silent. The shell's
                    // own confirmation is spoken first, then this line, because
                    // a durable note in CHAT is not on screen while the panel
                    // owns it — and a cleared hint would say nothing at all.
                    let row = panel.snapshot.sessions.iter().find(|row| row.id == id);
                    let work = match row.map(|row| row.task.trim()).filter(|t| !t.is_empty()) {
                        Some(task) => format!("{id} · {task}"),
                        None => id.clone(),
                    };
                    let promise = match hooks.review_criteria(&id) {
                        Some(count) => crate::text::accept_criteria(&work, count),
                        None => crate::text::accept_criteria_unknown(&work),
                    };
                    let reply = hooks.accept_session(&id);
                    // A refusal is the more important line: it says the work
                    // was not accepted, and dropping it for the criteria count
                    // would report an acceptance that did not happen. The shell
                    // prefixes every refusal with `▲`.
                    let refused = reply.trim_start().starts_with('▲');
                    say(panel, &reply);
                    if !refused {
                        say(panel, &promise);
                    }
                }
                _ => say(panel, &crate::text::answer_needs_wait_row(&id)),
            }
        }
        Key::Help => panel.help = true,
        Key::Char('p') => panel.open_proactive(),
        Key::PrevCard | Key::NextCard => {
            // `[`/`]` are text here: pull the keyboard back to INPUT.
            panel.focus = Focus::Input;
            panel.insert_char(if key == Key::PrevCard { '[' } else { ']' });
        }
        Key::Char(ch) => {
            panel.focus = Focus::Input;
            panel.insert_char(ch);
        }
        _ => {}
    }
}

/// The proactive panel's keys.
///
/// The panel always has one selected decision when the bounded log is
/// non-empty (newest by default), so `u`/`n`/`s`/`m`/`M` act on that row.
/// With no decisions every feedback key only explains itself and never calls
/// the shell: a reaction without a signal id has nothing to attach to.
fn proactive_key<H: AppHooks>(key: Key, panel: &mut Panel, hooks: &mut H) {
    use crate::state::ProactiveFeedbackKind;
    match key {
        Key::Cancel | Key::Submit | Key::Help | Key::Char('q') | Key::OpenProactive => {
            panel.close_overlays();
        }
        Key::Up | Key::Char('k') => panel.step_proactive(-1),
        Key::Down | Key::Char('j') => panel.step_proactive(1),
        Key::PageUp => panel.step_proactive(-5),
        Key::PageDown => panel.step_proactive(5),
        Key::Char('u') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::Useful),
        // `n` is translated to `Key::Deny` globally; in this overlay it is the
        // not-useful feedback key rather than a card denial.
        Key::Deny => proactive_feedback(panel, hooks, ProactiveFeedbackKind::NotUseful),
        Key::Char('s') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::NotNow),
        Key::Char('m') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::MuteCategory),
        Key::Char('M') => proactive_feedback(panel, hooks, ProactiveFeedbackKind::UnmuteCategory),
        _ => {}
    }
}

/// Send one feedback action for the selected proactive decision.
fn proactive_feedback<H: AppHooks>(
    panel: &mut Panel,
    hooks: &mut H,
    kind: crate::state::ProactiveFeedbackKind,
) {
    let Some(decision) = panel.selected_proactive() else {
        say(panel, &crate::text::proactive_no_decision_selected());
        return;
    };
    let signal = decision.signal_id.clone();
    let reply = hooks.proactive_feedback(&signal, kind);
    say(panel, &reply);
}

/// What one key means for the loop.
enum Outcome {
    /// Keep going.
    Continue,
    /// Leave the panel.
    Close,
}

#[cfg(test)]
mod tests {
    /// `d` and `x` do not arm a delete or a stop from inside a dialog.
    ///
    /// A dialog is where a person reads and types; a stray letter there used to
    /// arm the destruction of the session being read.
    #[test]
    fn a_dialog_does_not_arm_a_delete_or_a_stop() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Remove, &mut panel, &mut hooks);
        press(Key::Stop, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the dialog is open");
        assert!(
            hub.confirm_delete.is_none(),
            "a dialog must not arm a delete: {:?}",
            hub.confirm_delete
        );
        assert!(
            hub.confirm_stop.is_none(),
            "a dialog must not arm a stop: {:?}",
            hub.confirm_stop
        );
        // The roster still arms both, so the guard is scoped to the dialog.
        press(Key::Cancel, &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);
        while panel.hub.is_some() {
            press(Key::Cancel, &mut panel, &mut hooks);
        }
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Remove, &mut panel, &mut hooks);
        assert!(
            panel.hub.as_ref().unwrap().confirm_delete.is_some(),
            "the roster still arms a delete"
        );
    }

    /// A word whose first letter is a command key opens the composer and keeps
    /// that letter.
    ///
    /// `a` arrives as `Key::Answer`, not `Key::Char('a')`, so a branch that
    /// matched only `Key::Char` opened the composer through another path and
    /// dropped the first letter — "append" typed as "ppend".
    #[test]
    fn typing_a_word_that_starts_with_a_command_key_keeps_its_first_letter() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        for row in &mut panel.snapshot.sessions {
            row.state = SessionState::Listening;
        }
        press(Key::Char('t'), &mut panel, &mut hooks);
        for key in [
            Key::Answer,
            Key::Char('p'),
            Key::Char('p'),
            Key::Char('e'),
            Key::Char('n'),
            Key::Char('d'),
        ] {
            press(key, &mut panel, &mut hooks);
        }
        assert!(panel.conversing.is_some(), "the composer is open");
        assert_eq!(panel.draft, "append", "no letter is lost on the way in");
    }

    /// `Y` is the ticket-scoped approval, and still a capital Y in a draft.
    #[test]
    fn shift_y_approves_for_the_rest_of_the_ticket() {
        let event = KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE);
        assert_eq!(Key::from_key_event(event), Key::ApproveTicket);
        assert_eq!(typed_char(Key::ApproveTicket), Some('Y'));
    }

    /// `y`, `n`, `a`, `x`, `d`, `?`, `[` and `]` are all characters in a draft.
    #[test]
    fn every_command_key_is_a_character_in_a_draft() {
        for (key, ch) in [
            (Key::Approve, 'y'),
            (Key::ApproveTicket, 'Y'),
            (Key::Deny, 'n'),
            (Key::Answer, 'a'),
            (Key::Stop, 'x'),
            (Key::Remove, 'd'),
            (Key::Help, '?'),
            (Key::PrevCard, '['),
            (Key::NextCard, ']'),
        ] {
            assert_eq!(typed_char(key), Some(ch), "{key:?} types {ch:?}");
        }
        // And the keys that are not characters stay out of a draft.
        assert_eq!(typed_char(Key::Submit), None);
        assert_eq!(typed_char(Key::Cancel), None);
        assert_eq!(typed_char(Key::Up), None);
    }

    /// A dialog opens at its newest row, following it.
    ///
    /// `scroll = 0` is the *top* of the transcript. A conversation that has been
    /// going for a while would open on its first lines, with the reply the
    /// person is waiting for below the frame.
    #[test]
    fn a_dialog_opens_at_the_newest_row_and_follows_it() {
        let mut hooks = roster();
        hooks.blocks = (0..40)
            .map(|n| aish_core::OutputBlock {
                kind: aish_core::BlockKind::Text,
                text: format!("line {n}"),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            })
            .collect();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the dialog is open");
        assert!(hub.following, "a dialog follows its newest row");
        assert!(
            hub.scroll > 0,
            "and opens at the bottom, not the top: {}",
            hub.scroll
        );
    }

    /// Scrolling back stops following; `End` takes it up again.
    ///
    /// A line being read must not slide away as the worker keeps talking.
    #[test]
    fn scrolling_back_stops_following_and_end_resumes_it() {
        let mut hooks = roster();
        hooks.blocks = (0..40)
            .map(|n| aish_core::OutputBlock {
                kind: aish_core::BlockKind::Text,
                text: format!("line {n}"),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            })
            .collect();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Up, &mut panel, &mut hooks);
        assert!(
            !panel.hub.as_ref().unwrap().following,
            "reading back is a decision to stop following"
        );
        press(Key::End, &mut panel, &mut hooks);
        assert!(
            panel.hub.as_ref().unwrap().following,
            "End returns to the newest row and follows it"
        );
    }

    /// A composer can type the letters the board uses as keys.
    ///
    /// `from_key_event` turns `y`, `n`, `a`, `x`, `d` and `?` into commands, so a
    /// composer that matched only `Key::Char` silently dropped them — the most
    /// ordinary letters in a sentence.
    #[test]
    fn the_composer_types_the_board_s_command_keys() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('i'), &mut panel, &mut hooks);
        for key in [
            Key::Approve,
            Key::Deny,
            Key::Answer,
            Key::Stop,
            Key::Remove,
            Key::Help,
        ] {
            press(key, &mut panel, &mut hooks);
        }
        assert_eq!(
            panel.draft, "ynaxd?",
            "each command key types its own character in the composer"
        );
    }

    /// Typing in a live dialog opens the composer, so `i` is not a mode to learn.
    #[test]
    fn typing_in_a_live_dialog_opens_the_composer() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        // A listening row is the one that can take a message.
        for row in &mut panel.snapshot.sessions {
            row.state = SessionState::Listening;
        }
        press(Key::Char('t'), &mut panel, &mut hooks);
        assert!(
            panel.conversing.is_none(),
            "opening the dialog is not typing"
        );
        press(Key::Char('h'), &mut panel, &mut hooks);
        assert!(
            panel.conversing.is_some(),
            "the first character opens the composer"
        );
        assert_eq!(panel.draft, "h", "and it lands in it");
    }

    /// The scroll keys keep scrolling a live dialog instead of typing.
    #[test]
    fn j_and_k_still_scroll_a_live_dialog() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        for row in &mut panel.snapshot.sessions {
            row.state = SessionState::Listening;
        }
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('j'), &mut panel, &mut hooks);
        assert!(
            panel.conversing.is_none(),
            "scrolling must not open the composer"
        );
        assert!(panel.draft.is_empty(), "and must not type");
    }

    use super::*;
    use crate::state::{
        AgendaItem, AgendaState, AutoHeading, AutoRow, CardKind, CardState, DecisionCard, Header,
        ScheduleKind, ScheduleRow, SessionRow, SessionState, TimelineItem, Who,
    };
    use crate::view::layout;

    const W: u16 = 120;
    const H: u16 = 30;

    /// F7.14: one key press must reach a finished frame in under 16 ms.
    ///
    /// The measurement covers the panel's own work — layout, paint into the
    /// cell grid, diff against the previous frame — which is the part a key
    /// waits for. The write itself is a sink here; the real terminal write is
    /// byte-for-byte what the diff carries, so its cost is the I/O budget,
    /// not a redraw budget.
    ///
    /// The bound is generous on purpose (a busy CI box must not flake), while
    /// still catching the regression it exists for: a whole-frame re-render
    /// per key was measured an order of magnitude over the line.
    #[test]
    fn a_key_press_paints_and_diffs_inside_the_frame_budget() {
        pin_locale();
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        let palette = Palette::default();
        let mut screen = Screen::new(W, H);
        let mut shown = Screen::new(W, H);
        let mut out: Vec<u8> = Vec::new();
        let mut motion = Motion::default();
        let started = Instant::now();

        // One first frame to establish the baseline, then the worst ordinary
        // key: a chat scroll repaints the whole column through the diff path.
        repaint(
            &panel,
            &palette,
            &mut screen,
            &mut shown,
            &mut out,
            &mut motion,
            started,
        )
        .expect("first frame");
        let before = out.len();
        press(Key::PageUp, &mut panel, &mut hooks);
        repaint(
            &panel,
            &palette,
            &mut screen,
            &mut shown,
            &mut out,
            &mut motion,
            started,
        )
        .expect("scroll frame");

        let elapsed = started.elapsed();
        assert!(out.len() > before, "the scroll frame wrote a diff");
        assert!(
            elapsed < Duration::from_millis(16),
            "key-to-frame took {elapsed:?}, the budget is 16 ms"
        );
    }

    /// F7.14: opening the panel (first frame, full render) must stay under
    /// 50 ms. `start`+`refresh`+`render_full` is what Shift+Tab pays before
    /// the first picture lands.
    #[test]
    fn the_first_frame_is_a_full_render_inside_the_open_budget() {
        pin_locale();
        let mut hooks = long_chat();
        let panel = start(&mut hooks);
        let palette = Palette::default();
        let started = Instant::now();

        let mut screen = Screen::new(W, H);
        crate::view::draw(&panel, &palette, &mut screen);
        let full = screen.render_full();
        let bytes = full.bytes.len();
        assert!(bytes > 0, "a full render must carry the picture");

        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(50),
            "opening the panel took {elapsed:?}, the budget is 50 ms"
        );
    }

    /// The clock the loop stamps onto appended lines reads the local
    /// timezone, the same clock the snapshot rows carry (F7.11).
    #[test]
    fn the_loop_clock_reads_local_time() {
        // Two independent formatters, one assertion: the loop clock and the
        // view formatter must produce the same string for the same instant,
        // whatever the machine's UTC offset is.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let direct = chrono::DateTime::from_timestamp(now as i64, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
        assert_eq!(clock(), direct);
        assert_eq!(crate::view::clock_at_secs(now), direct);
    }

    #[derive(Default)]
    struct FakeHooks {
        snapshot: Snapshot,
        submitted: Vec<String>,
        new_tasks: Vec<String>,
        decided: Vec<(String, bool)>,
        unscheduled: Vec<String>,
        stopped: Vec<String>,
        deleted: Vec<String>,
        revived: Vec<String>,
        answered: Vec<(String, String)>,
        accepted: Vec<String>,
        criteria: Option<usize>,
        output: Vec<String>,
        blocks: Vec<aish_core::OutputBlock>,
        detail: Option<Detail>,
        /// When set, `submit`/`new_task` refuse the line, as a planner round
        /// already in flight does.
        refuse: Option<&'static str>,
        /// Follow-ups the dialog composer sent, and whether the host took them.
        conversed: Vec<(String, String)>,
        /// What `converse_session` answers: a worker that cannot take one.
        can_converse: bool,
        /// Proactive feedback actions the panel dispatched.
        proactive_feedback: Vec<(String, crate::state::ProactiveFeedbackKind)>,
    }

    impl AppHooks for FakeHooks {
        fn snapshot(&self) -> Snapshot {
            self.snapshot.clone()
        }
        fn submit(&mut self, text: &str) -> Submission {
            if let Some(notice) = self.refuse {
                return Submission::Rejected(notice.to_string());
            }
            self.submitted.push(text.to_string());
            Submission::Accepted(format!("✓ 收到 {text}"))
        }
        fn new_task(&mut self, text: &str) -> Submission {
            if let Some(notice) = self.refuse {
                return Submission::Rejected(notice.to_string());
            }
            self.new_tasks.push(text.to_string());
            Submission::Accepted(format!("→ 已排入 {text}"))
        }
        fn decide(&mut self, card: &str, approve: bool) -> String {
            self.decided.push((card.to_string(), approve));
            if approve {
                "✓ 已批准".to_string()
            } else {
                "✗ 已拒绝".to_string()
            }
        }
        fn unschedule(&mut self, id: &str) -> String {
            self.unscheduled.push(id.to_string());
            format!("✓ 已取消 {id}")
        }
        fn stop_session(&mut self, id: &str) -> String {
            self.stopped.push(id.to_string());
            format!("■ 已停止 {id}")
        }
        fn delete_session(&mut self, id: &str) -> String {
            self.deleted.push(id.to_string());
            format!("␡ 已永久删除 {id}")
        }
        fn revive_session(&mut self, id: &str) -> String {
            self.revived.push(id.to_string());
            format!("▶ 已恢复 {id}")
        }
        fn answer_session(&mut self, id: &str, text: &str) -> String {
            self.answered.push((id.to_string(), text.to_string()));
            format!("✉ 已作答 {id}")
        }
        fn accept_session(&mut self, id: &str) -> String {
            self.accepted.push(id.to_string());
            format!("✓ 已接受 {id}")
        }
        fn review_criteria(&self, _id: &str) -> Option<usize> {
            self.criteria
        }
        fn output_tail(&self, _id: &str) -> Vec<String> {
            self.output.clone()
        }
        fn output_blocks(&self, _id: &str) -> Vec<aish_core::OutputBlock> {
            self.blocks.clone()
        }
        fn open_detail(&self, _id: &str) -> Option<Detail> {
            self.detail.clone()
        }
        fn converse_session(&mut self, id: &str, text: &str) -> bool {
            self.conversed.push((id.to_string(), text.to_string()));
            self.can_converse
        }
        fn proactive_feedback(
            &mut self,
            signal: &str,
            kind: crate::state::ProactiveFeedbackKind,
        ) -> String {
            self.proactive_feedback.push((signal.to_string(), kind));
            crate::text::proactive_feedback_ok(kind)
        }
    }

    fn card(id: &str, state: CardState) -> TimelineItem {
        TimelineItem::Card(DecisionCard {
            id: id.to_string(),
            kind: CardKind::DangerousTool,
            ticket: "s2".to_string(),
            risk: "HIGH".to_string(),
            what: format!("action {id}"),
            why: "why".to_string(),
            state,
            at: "14:05".to_string(),
            proactive_signal: None,
        })
    }

    fn proactive_card(id: &str, signal: Option<&str>) -> TimelineItem {
        TimelineItem::Card(DecisionCard {
            id: id.to_string(),
            kind: CardKind::Proactive,
            ticket: String::new(),
            risk: String::new(),
            what: "打开工单".to_string(),
            why: "依据：磁盘接近上限".to_string(),
            state: CardState::Pending,
            at: "14:05".to_string(),
            proactive_signal: signal.map(str::to_string),
        })
    }

    fn busy() -> FakeHooks {
        FakeHooks {
            snapshot: Snapshot {
                header: Header {
                    sessions_max: 4,
                    ..Header::default()
                },
                timeline: vec![
                    TimelineItem::Message {
                        who: Who::You,
                        text: "rotate the token".to_string(),
                        at: "14:04".to_string(),
                    },
                    card("d1", CardState::Pending),
                    card("d2", CardState::Pending),
                ],
                sessions: vec![SessionRow {
                    id: "s1".to_string(),
                    backend: "aish".to_string(),
                    task: "① backup".to_string(),
                    state: SessionState::Running,
                    ctx_percent: 0.4,
                    tools: Vec::new(),
                    tool: "read_file".to_string(),
                    idle: String::new(),
                }],
                watch: Vec::new(),
                proactive: Default::default(),
                auto: Vec::new(),
                agenda: Vec::new(),
                agenda_hidden: 0,
            },
            ..FakeHooks::default()
        }
    }

    /// Enter the panel with `hooks`' snapshot applied.
    /// Pin the panel's language for this thread.
    ///
    /// The key handlers now print translated lines, so a test that asserted on
    /// the Chinese wording would pass on a Chinese desktop and fail on CI.
    /// One `set_locale` per thread: the manager is thread-local, and re-parsing
    /// six YAML files per key press would dominate the suite's runtime.
    fn pin_locale() {
        thread_local! {
            static PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        PINNED.with(|pinned| {
            if !pinned.replace(true) {
                aish_i18n::set_locale("zh-CN");
            }
        });
    }

    fn start(hooks: &mut FakeHooks) -> Panel {
        let mut panel = Panel::default();
        panel.apply_snapshot(hooks.snapshot());
        refresh(&mut panel, W, H);
        panel
    }

    /// A snapshot with enough CHAT rows to scroll: 200 one-line messages.
    fn long_chat() -> FakeHooks {
        let mut hooks = busy();
        hooks.snapshot.timeline = (0..200)
            .map(|index| TimelineItem::Message {
                who: Who::Sup,
                text: format!("line {index}"),
                at: "14:04".to_string(),
            })
            .collect();
        hooks
    }

    fn press(key: Key, panel: &mut Panel, hooks: &mut FakeHooks) -> Outcome {
        pin_locale();
        apply_key(key, panel, hooks, W, H)
    }

    /// Type a whole string into the draft, one key at a time.
    fn type_str(text: &str, panel: &mut Panel, hooks: &mut FakeHooks) {
        for ch in text.chars() {
            press(Key::Char(ch), panel, hooks);
        }
    }

    #[test]
    fn ctrl_c_closes_from_any_pane() {
        let ctrl = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(Key::from_key_event(ctrl), Key::Close);
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        for focus in Focus::ALL {
            panel.focus = focus;
            assert!(
                matches!(press(Key::Close, &mut panel, &mut hooks), Outcome::Close),
                "Ctrl+C must close from {focus:?}"
            );
        }
    }

    #[test]
    fn tab_cycles_the_three_panes_and_shift_tab_reverses() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        assert_eq!(panel.focus, Focus::Input);
        for expected in [Focus::Chat, Focus::Side, Focus::Input] {
            press(Key::Next, &mut panel, &mut hooks);
            assert_eq!(panel.focus, expected);
        }
        for expected in [Focus::Side, Focus::Chat, Focus::Input] {
            press(Key::Previous, &mut panel, &mut hooks);
            assert_eq!(panel.focus, expected);
        }
    }

    #[test]
    fn the_shift_tab_event_is_the_previous_key() {
        let back = KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT);
        assert_eq!(Key::from_key_event(back), Key::Previous);
        let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(Key::from_key_event(back_tab), Key::Previous);
    }

    #[test]
    fn esc_returns_to_input_from_every_pane() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        for focus in [Focus::Chat, Focus::Side] {
            panel.focus = focus;
            press(Key::Cancel, &mut panel, &mut hooks);
            assert_eq!(panel.focus, Focus::Input);
        }
    }

    #[test]
    fn typing_in_input_edits_the_draft() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        type_str("héllo", &mut panel, &mut hooks);
        assert_eq!(panel.draft, "héllo");
        assert_eq!(panel.cursor, 5);
        press(Key::Left, &mut panel, &mut hooks);
        press(Key::Backspace, &mut panel, &mut hooks);
        assert_eq!(panel.draft, "hélo");
    }

    #[test]
    fn the_first_message_starts_a_task_and_the_next_one_talks() {
        let mut hooks = FakeHooks::default();
        let mut panel = start(&mut hooks);
        type_str("write the docs", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(hooks.new_tasks, vec!["write the docs".to_string()]);
        assert!(hooks.submitted.is_empty(), "a cold timeline starts work");

        // The shell records the person's line in the dialogue the planner
        // reads, so the panel re-reads the snapshot instead of echoing it. A
        // fake shell that does not post it therefore leaves the timeline cold,
        // and the next draft is still a task — which is the honest behaviour:
        // the panel must not invent a conversation the shell does not have.
        type_str("and the README", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            hooks.new_tasks,
            vec!["write the docs".to_string(), "and the README".to_string()]
        );
        assert!(hooks.submitted.is_empty());
    }

    /// Once the shell has posted a line, the next draft is a reply rather than
    /// a new task.
    #[test]
    fn a_warm_timeline_makes_the_next_draft_a_reply() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        type_str("and the README", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(hooks.submitted, vec!["and the README".to_string()]);
        assert!(hooks.new_tasks.is_empty(), "the board already has a task");
    }

    #[test]
    fn an_empty_draft_does_not_reach_the_supervisor() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.submitted.is_empty());
        assert!(panel.draft.is_empty(), "the composer stays ready");

        type_str("  ", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.submitted.is_empty(), "whitespace is not a message");
    }

    #[test]
    fn a_submitted_draft_consumes_the_composer_and_shows_the_reply() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        let before = panel.snapshot.timeline.len();
        type_str("rotate", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(hooks.submitted, vec!["rotate".to_string()]);
        assert!(panel.draft.is_empty());
        // The person's line belongs to the shell's dialogue, so the panel does
        // not add it: the fake shell posts nothing, and the timeline is
        // unchanged. The reply is the panel's own, so it is the hint.
        assert_eq!(panel.snapshot.timeline.len(), before);
        assert_eq!(panel.hint.as_deref(), Some("✓ 收到 rotate"));
    }

    /// A refused line is not sent, so the composer keeps it: the person can
    /// press Enter again once the planner round ends instead of retyping the
    /// message from memory.
    #[test]
    fn a_refused_draft_stays_in_the_composer() {
        let mut hooks = busy();
        hooks.refuse = Some("请等待当前回合完成");
        let mut panel = start(&mut hooks);
        type_str("rotate", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.submitted.is_empty(), "a refusal is not a send");
        assert_eq!(panel.draft, "rotate", "the draft survives the refusal");
        assert_eq!(panel.cursor, 6, "the cursor survives with it");
        // The refusal is the explanation, not a success line.
        assert_eq!(panel.hint.as_deref(), Some("请等待当前回合完成"));
    }

    /// A refused first message is still a task, not a reply: the cold timeline
    /// must not be warmed by a line that never reached the supervisor.
    #[test]
    fn a_refused_first_message_stays_a_task() {
        let mut hooks = FakeHooks {
            refuse: Some("请等待当前回合完成"),
            ..FakeHooks::default()
        };
        let mut panel = start(&mut hooks);
        type_str("write the docs", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.new_tasks.is_empty());
        assert_eq!(panel.draft, "write the docs");
    }

    /// A refusal with no explanation of its own (the shell already said it in
    /// CHAT) leaves the hint alone instead of painting an empty success line.
    #[test]
    fn a_silent_refusal_shows_no_hint() {
        let mut hooks = busy();
        hooks.refuse = Some("");
        let mut panel = start(&mut hooks);
        type_str("rotate", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(panel.draft, "rotate");
        assert!(panel.hint.is_none(), "no line was added: {:?}", panel.hint);
    }

    #[test]
    fn entering_chat_selects_the_oldest_pending_card() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d1"));
        panel.card_sel = None;
        press(Key::Next, &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Chat);
        assert_eq!(panel.card_sel.as_deref(), Some("d1"));
        assert!(!panel.free_scroll);
    }

    #[test]
    fn brackets_cycle_the_pending_cards() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d1"));
        press(Key::NextCard, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d2"));
        press(Key::NextCard, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d1"), "wraps");
        press(Key::PrevCard, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d2"), "wraps backwards");
    }

    #[test]
    fn y_and_n_answer_the_selected_card() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        assert_eq!(hooks.decided, vec![("d1".to_string(), true)]);
        // The decision is adopted locally, so the card leaves the pending set
        // and the selection moves to the next card that still needs an answer.
        assert_eq!(panel.card_sel.as_deref(), Some("d2"));
        press(Key::Deny, &mut panel, &mut hooks);
        assert_eq!(
            hooks.decided,
            vec![("d1".to_string(), true), ("d2".to_string(), false)],
            "the second press must answer the next card, not d1 again"
        );
    }

    /// A second `y`/`n` on the same card inside the slow tick must not reach
    /// the shell twice.
    ///
    /// The card stays pending in `snapshot` until the next slow tick, so before
    /// the local adoption `reanchor_cards` found it still pending, kept the
    /// selection on it, and the second press decided the same card again — the
    /// later answer silently overriding the earlier one.
    #[test]
    fn a_card_cannot_be_decided_twice_before_the_snapshot_arrives() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        press(Key::Deny, &mut panel, &mut hooks);
        assert_eq!(
            hooks.decided.iter().filter(|(id, _)| id == "d1").count(),
            1,
            "d1 was decided once: {:?}",
            hooks.decided
        );
        assert_eq!(
            panel
                .snapshot
                .card("d1")
                .map(|card| card.state)
                .expect("d1 is still on the board"),
            CardState::Submitted,
            "the panel adopts the decision before the shell reports it"
        );
    }

    #[test]
    fn answering_without_a_selected_card_only_explains_itself() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.snapshot.timeline = vec![card("d1", CardState::Approved)];
        panel.reanchor();
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        assert!(hooks.decided.is_empty(), "nothing may be decided blind");
        let hint = panel.hint.as_deref().expect("a hint");
        assert!(hint.contains("没有选中的待审批卡"), "{hint:?}");
    }

    #[test]
    fn action_keys_on_the_wrong_pane_never_become_text() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);

        // CHAT: `x` is SIDE's key, so it must not be typed.
        panel.focus_chat();
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(panel.draft.is_empty(), "CHAT's x is not text");
        assert_eq!(panel.focus, Focus::Chat);
        assert!(hooks.stopped.is_empty());

        // SIDE: `y`, `n` and `[` are CHAT's meanings; `y`/`n` must not be
        // typed and must not decide anything.
        panel.focus = Focus::Side;
        press(Key::Approve, &mut panel, &mut hooks);
        press(Key::Deny, &mut panel, &mut hooks);
        assert!(panel.draft.is_empty(), "SIDE's y/n are not text");
        assert!(hooks.decided.is_empty());

        // `[` in SIDE is text: the keyboard follows it to INPUT.
        press(Key::PrevCard, &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Input);
        assert_eq!(panel.draft, "[");
    }

    #[test]
    fn a_printable_key_in_chat_pulls_the_keyboard_to_input() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Char('a'), &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Input);
        assert_eq!(panel.draft, "a");
    }

    #[test]
    fn stopping_a_session_needs_two_presses() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(hooks.stopped.is_empty(), "the first press only arms");
        assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(hooks.stopped, vec!["s1".to_string()]);
        assert!(panel.confirm_stop.is_none());
    }

    /// A scheduled task is removed by `x` too, and only after a second press:
    /// a timer fires on its own, so an accidental key must not delete one.
    #[test]
    fn cancelling_a_scheduled_task_needs_two_presses() {
        let mut hooks = busy();
        hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
            id: "tm-1".to_string(),
            task: "check the CI".to_string(),
            kind: ScheduleKind::Goal,
            period: "30m".to_string(),
            due_in: 90,
            session: "s1".to_string(),

            once: false,
        })];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("tm-1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(
            hooks.unscheduled.is_empty(),
            "the first press only arms the confirmation"
        );
        assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(hooks.unscheduled, vec!["tm-1".to_string()]);
        assert!(panel.confirm_unschedule.is_none());
    }

    /// The two confirmations never cross: arming one never arms the other, so a
    /// session stop can never delete a timer and a timer cancel can never stop
    /// a session.
    #[test]
    fn the_two_confirmations_are_separate() {
        let mut hooks = busy();
        hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
            id: "tm-1".to_string(),
            task: "check".to_string(),
            kind: ScheduleKind::Goal,
            period: "1h".to_string(),
            due_in: 10,
            session: "s1".to_string(),

            once: false,
        })];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;

        // A session row arms `confirm_stop` only.
        panel.side_sel = Some("s1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
        assert!(panel.confirm_unschedule.is_none());

        // A schedule row arms `confirm_unschedule` only. The first Esc disarms
        // the session stop without leaving the pane.
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.confirm_stop.is_none());
        panel.side_sel = Some("tm-1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
        assert!(panel.confirm_stop.is_none());
        assert!(hooks.stopped.is_empty(), "no session was stopped");
    }

    /// Enter on a scheduled task opens its detail: the row is one truncated
    /// line, so the overlay is the only place its full text is readable.
    #[test]
    fn enter_opens_a_scheduled_task_detail() {
        let mut hooks = busy();
        hooks.snapshot.auto = vec![
            AutoRow::Heading(AutoHeading::Schedule),
            AutoRow::Schedule(ScheduleRow {
                id: "tm-1".to_string(),
                task: "check the CI on every push".to_string(),
                kind: ScheduleKind::Goal,
                period: "30m".to_string(),
                due_in: 90,
                session: "s1".to_string(),

                once: false,
            }),
        ];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("tm-1".to_string());
        press(Key::Submit, &mut panel, &mut hooks);
        let detail = panel.detail.as_ref().expect("a detail block");
        assert_eq!(detail.title, "定时任务");
        let keys: Vec<&str> = detail.lines.iter().map(|line| line.key.as_str()).collect();
        let join = keys.join(",");
        for field in ["任务", "周期", "下次", "会话"] {
            assert!(join.contains(field), "missing {field}: {join:?}");
        }
        let task = detail
            .lines
            .iter()
            .find(|line| line.key == "任务")
            .expect("the task line");
        assert_eq!(
            task.value, "check the CI on every push",
            "the untruncated task"
        );
        let due = detail
            .lines
            .iter()
            .find(|line| line.key == "下次")
            .expect("the due line");
        assert_eq!(due.value, "1m", "the countdown as the row prints it");
    }

    #[test]
    fn esc_disarms_a_pending_stop_before_leaving_the_pane() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.confirm_stop.is_none());
        assert_eq!(panel.focus, Focus::Side, "the first Esc only disarms");
        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Input);
    }

    #[test]
    fn changing_focus_disarms_a_pending_stop() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        assert!(panel.confirm_stop.is_none());
    }

    #[test]
    fn an_idle_session_has_nothing_to_stop() {
        let mut hooks = busy();
        hooks.snapshot.sessions[0].state = SessionState::Idle;
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(panel.confirm_stop.is_none());
        assert!(hooks.stopped.is_empty());
    }

    /// A hard delete takes two presses and says what it costs. The first press
    /// must reach nothing: a mistaken `d` on a session that cannot be resumed
    /// is the one key in this panel with no way back.
    #[test]
    fn deleting_a_session_needs_two_presses_and_says_it_is_permanent() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());

        press(Key::Remove, &mut panel, &mut hooks);
        assert!(hooks.deleted.is_empty(), "the first press only arms");
        assert_eq!(panel.confirm_delete.as_deref(), Some("s1"));
        assert!(panel.confirm_stop.is_none(), "a delete is not a stop");
        // The armed line is the confirmation: it names the key that completes
        // it and that the session will not come back.
        let hint = panel.hint.as_deref().expect("a hint");
        assert!(hint.contains("s1"), "{hint:?}");
        assert!(hint.contains('d'), "{hint:?}");

        press(Key::Remove, &mut panel, &mut hooks);
        assert_eq!(hooks.deleted, vec!["s1".to_string()]);
        assert!(panel.confirm_delete.is_none());
        assert!(hooks.stopped.is_empty(), "no stop was issued");
    }

    /// A delete can be taken by the wrong key or the wrong row, and each case
    /// has to leave nothing armed: `x` must never confirm a `d`.
    #[test]
    fn a_second_key_disarms_a_pending_delete() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Remove, &mut panel, &mut hooks);
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(panel.confirm_delete.is_none(), "x disarms d");
        assert!(hooks.deleted.is_empty() && hooks.stopped.is_empty());
        // `x` then arms a stop of its own, on the row it is looking at; that is
        // the separate confirmation doing its job, not `d` leaking through.
        assert_eq!(panel.confirm_stop.as_deref(), Some("s1"));
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.confirm_stop.is_none());

        press(Key::Remove, &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.confirm_delete.is_none(), "Esc disarms");
        assert_eq!(panel.focus, Focus::Side, "the first Esc only disarms");
        assert!(hooks.deleted.is_empty());
    }

    /// `d` is a session command: an AGENDA row names a ticket, a schedule row a
    /// timer and a verdict already happened, so none of them may arm a delete.
    #[test]
    fn d_refuses_rows_that_are_not_sessions() {
        let mut hooks = busy();
        hooks.snapshot.agenda = vec![crate::state::AgendaItem {
            id: "g1".to_string(),
            n: "①".to_string(),
            title: "backup".to_string(),
            session: "s1".to_string(),
            state: crate::state::AgendaState::Run,
            dep: String::new(),
            dep_met: false,
            progress: None,
            priority: 0,
        }];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("g1".to_string());
        press(Key::Remove, &mut panel, &mut hooks);
        assert!(panel.confirm_delete.is_none());
        assert!(hooks.deleted.is_empty());
        let hint = panel.hint.as_deref().expect("a hint");
        assert_eq!(hint, &crate::text::delete_only_sessions());
    }

    /// Leaving SIDE disarms the delete, exactly like the stop: an armed
    /// destructive key must not survive a walk to another pane.
    #[test]
    fn changing_focus_disarms_a_pending_delete() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());
        press(Key::Remove, &mut panel, &mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        assert!(panel.confirm_delete.is_none());
    }

    /// Stop and delete share one window: a stray second press minutes later
    /// must not confirm a destructive key the person has long forgotten.
    #[test]
    fn stop_and_delete_expire_on_the_shared_window() {
        let armed = Instant::now();
        for case in 0..2 {
            let mut panel = Panel::default();
            match case {
                0 => panel.confirm_stop = Some("s1".to_string()),
                _ => panel.confirm_delete = Some("s1".to_string()),
            }
            let mut window = ConfirmWindow::default();
            window.observe(&panel, armed);
            // A later key does not buy the confirmation a fresh window.
            window.observe(&panel, armed + CONFIRM_TTL / 2);
            assert!(
                !window.expire(&mut panel, armed + CONFIRM_TTL),
                "case {case} is still inside the window"
            );
            assert!(
                confirm_armed(&panel),
                "case {case} must stay armed inside the window"
            );
            assert!(
                window.expire(&mut panel, armed + CONFIRM_TTL + Duration::from_millis(1)),
                "case {case} must expire past the window"
            );
            assert!(!confirm_armed(&panel), "case {case} left something armed");
        }
    }

    /// An armed unschedule must expire like the other two, and the hint row
    /// must name it while it is armed.
    ///
    /// It used to sit outside the window *and* outside the hint row: nothing on
    /// screen said an `x` was armed, so an armed timer was indistinguishable
    /// from an unarmed one and a stray `x` minutes later silently cancelled the
    /// job. `the_hint_row_names_the_armed_unschedule` covers the hint half.
    #[test]
    fn a_timer_cancellation_expires_on_the_shared_window() {
        let armed = Instant::now();
        let mut panel = Panel {
            confirm_unschedule: Some("tm-1".to_string()),
            ..Panel::default()
        };
        let mut window = ConfirmWindow::default();
        window.observe(&panel, armed);
        assert!(
            !window.expire(&mut panel, armed + CONFIRM_TTL),
            "the timer confirmation is still inside the window"
        );
        assert_eq!(panel.confirm_unschedule.as_deref(), Some("tm-1"));
        assert!(
            window.expire(&mut panel, armed + CONFIRM_TTL + Duration::from_millis(1)),
            "the timer confirmation must expire past the window"
        );
        assert_eq!(
            panel.confirm_unschedule, None,
            "a stale arm turns a stray `x` into an unschedule"
        );
        // A session confirmation armed beside it expires on the same clock.
        panel.confirm_stop = Some("s1".to_string());
        window.observe(&panel, armed + Duration::from_millis(1));
        assert!(window.expire(
            &mut panel,
            armed + CONFIRM_TTL * 10 + Duration::from_millis(1)
        ));
        assert!(panel.confirm_stop.is_none(), "the stop expired");
        assert!(
            !confirm_armed(&panel),
            "nothing may stay armed past the window"
        );
    }

    /// `d` on a scheduled task is not a delete: the row says which key cancels
    /// it instead of the generic "sessions only".
    #[test]
    fn d_on_a_scheduled_task_points_at_x() {
        let mut hooks = busy();
        hooks.snapshot.auto = vec![AutoRow::Schedule(ScheduleRow {
            id: "tm-1".to_string(),
            task: "check the CI".to_string(),
            kind: ScheduleKind::Goal,
            period: "30m".to_string(),
            due_in: 90,
            session: String::new(),

            once: false,
        })];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("tm-1".to_string());
        press(Key::Remove, &mut panel, &mut hooks);
        assert!(panel.confirm_delete.is_none(), "nothing may be armed");
        let hint = panel.hint.as_deref().expect("a hint");
        assert!(hint.contains('x'), "the hint names the key: {hint:?}");
    }

    /// The hint row keeps offering `d` only while SIDE holds the keyboard, and
    /// the text is the locale's, not a literal.
    #[test]
    fn the_side_hint_row_names_the_delete_key() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        assert!(
            crate::text::hint(Focus::Side).contains('d'),
            "{}",
            crate::text::hint(Focus::Side)
        );
        assert!(
            !crate::text::hint(Focus::Chat).contains("d d"),
            "{}",
            crate::text::hint(Focus::Chat)
        );
    }

    #[test]
    fn enter_on_chat_opens_the_card_detail() {
        let mut hooks = busy();
        hooks.detail = Some(Detail::row("审批详情", &[("会话", "s2")]));
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(panel.detail.is_some());
        // Any key but the closing ones is swallowed while the overlay is up.
        press(Key::Char('z'), &mut panel, &mut hooks);
        assert_eq!(panel.draft, "", "an overlay swallows text");
        assert!(panel.detail.is_some());
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.detail.is_none());
    }

    #[test]
    fn question_mark_is_help_when_the_draft_is_empty_and_text_when_it_is_not() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Help, &mut panel, &mut hooks);
        assert!(panel.help);
        press(Key::Cancel, &mut panel, &mut hooks);
        type_str("ok", &mut panel, &mut hooks);
        press(Key::Help, &mut panel, &mut hooks);
        assert!(!panel.help, "a draft means a literal question mark");
        assert_eq!(panel.draft, "ok?");
    }

    #[test]
    fn help_opens_and_closes_without_leaking_keys() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Help, &mut panel, &mut hooks);
        assert!(panel.help);
        press(Key::Char('y'), &mut panel, &mut hooks);
        assert!(hooks.decided.is_empty(), "y is swallowed by the overlay");
        press(Key::Help, &mut panel, &mut hooks);
        assert!(!panel.help);
    }

    #[test]
    fn scrolling_chat_enters_free_scroll() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        assert!(!panel.free_scroll);
        press(Key::Up, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 1);
        assert!(panel.free_scroll);
        press(Key::End, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 0);
        assert!(!panel.free_scroll);
    }

    #[test]
    fn an_empty_draft_in_input_scrolls_chat_instead_of_moving_a_cursor() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        press(Key::Up, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 1);
        type_str("x", &mut panel, &mut hooks);
        press(Key::Up, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 1, "a draft keeps the arrows for editing");
    }

    #[test]
    fn pgup_and_pgdn_page_by_ten_rows() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        press(Key::PageUp, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 10);
        press(Key::PageDown, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 0);
        press(Key::PageDown, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 0, "never negative");
    }

    #[test]
    fn side_arrows_and_paging_walk_the_sections() {
        let mut hooks = busy();
        hooks.snapshot.agenda = vec![AgendaItem {
            id: "g1".to_string(),
            n: "①".to_string(),
            title: "backup".to_string(),
            session: "s1".to_string(),
            state: AgendaState::Run,
            dep: String::new(),
            dep_met: false,
            progress: None,
            priority: 0,
        }];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("g1".to_string());
        press(Key::PageDown, &mut panel, &mut hooks);
        assert_eq!(panel.side_sel.as_deref(), Some("s1"), "AGENDA → SESSIONS");
        press(Key::Down, &mut panel, &mut hooks);
        assert_eq!(panel.side_sel.as_deref(), Some("s1"), "only one session");
        press(Key::PageUp, &mut panel, &mut hooks);
        assert_eq!(panel.side_sel.as_deref(), Some("g1"), "SESSIONS → AGENDA");
        // `Home`/`End` are the draft cursor's keys: SIDE has no jump.
        press(Key::Home, &mut panel, &mut hooks);
        assert_eq!(panel.side_sel.as_deref(), Some("g1"));
    }

    #[test]
    fn typing_while_in_side_moves_the_keyboard_to_input() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        press(Key::Char('h'), &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Input);
        assert_eq!(panel.draft, "h");
    }

    #[test]
    fn ctrl_u_and_ctrl_w_kill_the_draft() {
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let ctrl_w = KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(Key::from_key_event(ctrl_u), Key::KillToStart);
        assert_eq!(Key::from_key_event(ctrl_w), Key::KillWord);
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        type_str("rotate the token", &mut panel, &mut hooks);
        press(Key::KillWord, &mut panel, &mut hooks);
        assert_eq!(panel.draft, "rotate the ");
        press(Key::KillToStart, &mut panel, &mut hooks);
        assert!(panel.draft.is_empty());
    }

    #[test]
    fn a_snapshot_that_drops_the_selected_card_reanchors() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("d1"));

        hooks.snapshot.timeline = vec![
            card("d1", CardState::Approved),
            card("d2", CardState::Pending),
        ];
        panel.apply_snapshot(hooks.snapshot());
        assert_eq!(
            panel.card_sel.as_deref(),
            Some("d2"),
            "a decided card must hand the cursor to the next pending one"
        );
    }

    #[test]
    fn the_question_mark_maps_to_help_not_to_text() {
        let event = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE);
        assert_eq!(Key::from_key_event(event), Key::Help);
    }

    #[test]
    fn j_and_k_type_in_input_but_move_in_the_other_panes() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        type_str("jk", &mut panel, &mut hooks);
        assert_eq!(panel.draft, "jk", "INPUT types j and k");

        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: "x".repeat(400),
            at: "14:05".to_string(),
        });
        panel.focus_chat();
        panel.draft.clear();
        press(Key::Char('k'), &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 1, "CHAT scrolls on k");
        assert!(panel.draft.is_empty());

        panel.focus = Focus::Side;
        press(Key::Char('j'), &mut panel, &mut hooks);
        assert_eq!(panel.focus, Focus::Side, "SIDE keeps the keyboard on j");
        assert!(panel.draft.is_empty());
    }

    #[test]
    fn typed_char_rejects_modified_keys() {
        let ctrl = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(Key::typed_char(&ctrl), None);
        let plain = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(Key::typed_char(&plain), Some('a'));
    }

    /// A panel hint is not a timeline entry: the 500 ms refresh replaces the
    /// timeline wholesale, so a hint that lived there was re-appended on every
    /// frame — an old hint drifted below newer lines, and the same hint could
    /// appear twice. It is a single transient row instead.
    #[test]
    fn a_panel_hint_never_enters_the_timeline() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        say(&mut panel, "✓ 记住我");

        // The shell hands over a snapshot with no knowledge of the panel's hint.
        panel.apply_snapshot(hooks.snapshot());
        let texts: Vec<&str> = panel
            .snapshot
            .timeline
            .iter()
            .filter_map(|item| match item {
                TimelineItem::Message { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            !texts.contains(&"✓ 记住我"),
            "the hint leaked into the timeline: {texts:?}"
        );
        assert_eq!(panel.hint.as_deref(), Some("✓ 记住我"), "the hint was lost");
    }

    /// A hint answers one key press, so it expires on its own instead of
    /// sitting under the timeline forever.
    #[test]
    fn a_panel_hint_expires() {
        let mut panel = Panel::default();
        panel.say("已停止 s1");
        assert!(panel.hint.is_some());
        // Nothing has elapsed yet: the hint is still readable.
        assert!(!panel.expire_hint(HINT_TTL));
        assert!(panel.hint.is_some());
        // An empty line clears it at once.
        panel.say("");
        assert!(panel.hint.is_none());
        assert!(panel.hint_at.is_none());
    }

    /// Submitting re-reads the snapshot instead of echoing the person's line
    /// itself: the shell records that line in the dialogue the planner reads, so
    /// a second copy in the panel showed the same sentence twice as soon as the
    /// next snapshot merged both.
    #[test]
    fn a_submitted_line_is_not_duplicated() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        type_str("rotate the staging token", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        let texts: Vec<&str> = panel
            .snapshot
            .timeline
            .iter()
            .filter_map(|item| match item {
                TimelineItem::Message { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts
                .iter()
                .filter(|text| **text == "rotate the staging token")
                .count(),
            0,
            "the panel echoed a line the shell owns: {texts:?}"
        );
        // The reply still lands, as the hint under the timeline.
        assert_eq!(
            panel.hint.as_deref(),
            Some("✓ 收到 rotate the staging token")
        );
    }

    #[test]
    fn chat_scroll_stops_at_the_first_row_and_resumes_following() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        for _ in 0..500 {
            press(Key::Up, &mut panel, &mut hooks);
        }
        assert_eq!(
            panel.chat_scroll, panel.chat_max,
            "holding up must stop at the oldest row, not bank 500"
        );
        // Scrolling back to the newest row resumes following it.
        for _ in 0..500 {
            press(Key::Down, &mut panel, &mut hooks);
        }
        assert_eq!(panel.chat_scroll, 0);
        assert!(
            !panel.free_scroll,
            "back at the bottom follows the live end"
        );
    }

    #[test]
    fn a_detail_overlay_scrolls_with_the_arrows() {
        let mut hooks = busy();
        hooks.detail = Some(Detail::row("审批详情", &[("动作", "x")]));
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(panel.detail.is_some());
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        assert_eq!(
            panel.detail_scroll, 2,
            "the overlay scrolls, it does not close"
        );
        press(Key::PageUp, &mut panel, &mut hooks);
        assert_eq!(panel.detail_scroll, 0);
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.detail.is_none());
        assert_eq!(panel.detail_scroll, 0, "closing resets the scroll");
    }

    #[test]
    fn enter_without_a_detail_says_so_instead_of_doing_nothing() {
        let mut hooks = busy();
        let mut panel = start(&mut hooks);
        press(Key::Next, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(panel.detail.is_none());
        let hint = panel.hint.as_deref().expect("a hint");
        assert!(hint.contains("没有更多详情"), "{hint:?}");
    }

    /// `y`/`n` must never decide a card the person cannot see. A hand scroll
    /// that pushed the selected card off screen leaves the selection pointing at
    /// it; answering blind would approve rows that were never read. The first
    /// press brings the card back and says so, the second decides.
    #[test]
    fn y_and_n_refuse_a_card_that_is_off_screen() {
        let mut hooks = long_chat();
        // A pending card at the very top, far above a window following the end.
        hooks
            .snapshot
            .timeline
            .insert(0, card("old", CardState::Pending));
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        // Follow the end, so the card at the top is off screen.
        panel.follow_chat();
        panel.card_sel = Some("old".to_string());
        refresh(&mut panel, W, H);
        assert!(panel.card_hidden, "the fixture must hide the card");

        press(Key::Approve, &mut panel, &mut hooks);
        assert!(
            hooks.decided.is_empty(),
            "an off-screen card must not be approved blind"
        );
        assert_eq!(
            panel.hint.as_deref(),
            Some(crate::text::card_out_of_view().as_str())
        );
        // The press pinned the card, so the next frame brings it into view.
        refresh(&mut panel, W, H);
        assert!(!panel.card_hidden, "the card was scrolled into view");

        press(Key::Approve, &mut panel, &mut hooks);
        assert_eq!(hooks.decided, vec![("old".to_string(), true)]);
    }

    #[test]
    fn deciding_a_card_returns_to_the_newest_chat_row() {
        let mut hooks = long_chat();
        hooks
            .snapshot
            .timeline
            .insert(0, card("old", CardState::Pending));
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        panel.card_sel = Some("old".to_string());
        refresh(&mut panel, W, H);
        assert!(!panel.card_hidden);
        assert!(panel.card_pin);

        press(Key::Approve, &mut panel, &mut hooks);

        assert_eq!(hooks.decided, vec![("old".to_string(), true)]);
        assert!(!panel.card_pin);
        assert_eq!(panel.chat_scroll, 0);
        assert!(!panel.free_scroll);
        let chat = layout(&panel, W, H).chat;
        assert_eq!(chat.scrolled, 0);
        assert!(chat.newest_message.is_some());
    }

    /// A browsing window must not drift when the timeline appends: the row
    /// being read stays at the same screen row. The refresh after an append
    /// compensates by the growth.
    #[test]
    fn an_appended_line_does_not_move_the_row_being_read() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        press(Key::Up, &mut panel, &mut hooks);
        press(Key::Up, &mut panel, &mut hooks);
        press(Key::Up, &mut panel, &mut hooks);
        let top_before = layout(&panel, W, H).chat.start;
        assert!(panel.free_scroll, "the fixture must be browsing");

        // A line arrives and the loop refreshes, exactly as the incremental
        // event path does.
        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: "appended".to_string(),
            at: "14:06".to_string(),
        });
        refresh(&mut panel, W, H);
        let top_after = layout(&panel, W, H).chat.start;
        assert_eq!(
            top_after, top_before,
            "the row being read must not move when a line is appended"
        );
    }

    /// Following the end is not browsing: an appended line keeps the window at
    /// the newest row rather than banking a scroll that freezes it.
    #[test]
    fn an_appended_line_keeps_following_the_end() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        assert_eq!(panel.chat_scroll, 0);
        panel.snapshot.timeline.push(TimelineItem::Message {
            who: Who::Sup,
            text: "appended".to_string(),
            at: "14:06".to_string(),
        });
        refresh(&mut panel, W, H);
        assert_eq!(panel.chat_scroll, 0, "the live end stays pinned");
        assert!(!panel.free_scroll);
    }

    /// A card arriving must not move a browsing window: only `[`/`]` and
    /// entering CHAT pin it, and neither happens on an ordinary snapshot.
    #[test]
    fn a_card_arriving_does_not_move_a_browsing_window() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        press(Key::Up, &mut panel, &mut hooks);
        let top_before = layout(&panel, W, H).chat.start;
        assert!(panel.free_scroll);

        // A new pending card arrives; the snapshot re-anchors the selection
        // onto it, but nothing pins the view.
        panel
            .snapshot
            .timeline
            .push(card("new", CardState::Pending));
        panel.apply_snapshot(panel.snapshot.clone());
        refresh(&mut panel, W, H);
        assert_eq!(panel.card_sel.as_deref(), Some("new"));
        let top_after = layout(&panel, W, H).chat.start;
        assert_eq!(
            top_after, top_before,
            "a card arriving must not move the window the person is reading"
        );
    }

    /// `[`/`]` ask to see the card, so it is brought into view even when it is
    /// above the fold — the one case a selection may move the window.
    #[test]
    fn stepping_the_card_scrolls_it_into_view() {
        let mut hooks = long_chat();
        hooks
            .snapshot
            .timeline
            .insert(0, card("old", CardState::Pending));
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        panel.follow_chat();
        panel.card_sel = None;
        refresh(&mut panel, W, H);
        assert!(layout(&panel, W, H).chat.card_hidden || panel.card_sel.is_none());

        press(Key::NextCard, &mut panel, &mut hooks);
        assert_eq!(panel.card_sel.as_deref(), Some("old"));
        let geom = layout(&panel, W, H).chat;
        assert!(geom.scrolled > 0, "the card must be scrolled into view");
        assert!(!geom.card_hidden, "and it must be fully on screen");
    }

    /// `End`/`G` return to the newest row from any scroll, so the live end is
    /// always one key away.
    #[test]
    fn end_returns_to_the_newest_row() {
        let mut hooks = long_chat();
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        press(Key::PageUp, &mut panel, &mut hooks);
        assert!(panel.chat_scroll > 0);
        press(Key::End, &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 0);
        assert!(!panel.free_scroll);
        press(Key::PageUp, &mut panel, &mut hooks);
        press(Key::Char('G'), &mut panel, &mut hooks);
        assert_eq!(panel.chat_scroll, 0, "G is End in CHAT");
    }

    // ── Agent Hub ───────────────────────────────────────────────────────────

    /// A roster of three agents in three lifecycle states, so the hub's
    /// per-state rules (revive, stop) can each be exercised.
    fn roster() -> FakeHooks {
        let mut hooks = busy();
        hooks.snapshot.sessions = vec![
            SessionRow {
                id: "s1".to_string(),
                backend: "aish".to_string(),
                task: "① backup".to_string(),
                state: SessionState::Running,
                ctx_percent: 0.4,
                tools: vec![crate::state::ToolCallRow {
                    name: "read_file".to_string(),
                    ok: Some(true),
                    at: "14:05".to_string(),
                }],
                tool: "read_file".to_string(),
                idle: String::new(),
            },
            SessionRow {
                id: "s2".to_string(),
                backend: "aish".to_string(),
                task: "② rotate".to_string(),
                state: SessionState::Done,
                ctx_percent: 0.12,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
            SessionRow {
                id: "s3".to_string(),
                backend: String::new(),
                task: "③ verify".to_string(),
                state: SessionState::Idle,
                ctx_percent: 0.0,
                tools: Vec::new(),
                tool: String::new(),
                idle: String::new(),
            },
        ];
        hooks
    }

    /// The roster plus one row parked on a question and one awaiting review:
    /// the `a` key's two targets.
    fn waiters() -> FakeHooks {
        let mut hooks = roster();
        hooks.snapshot.sessions.push(SessionRow {
            id: "s4".to_string(),
            backend: "aish".to_string(),
            task: "④ release".to_string(),
            state: SessionState::Answer,
            ctx_percent: 0.3,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        });
        hooks.snapshot.sessions.push(SessionRow {
            id: "s5".to_string(),
            backend: "aish".to_string(),
            task: "⑤ deploy".to_string(),
            state: SessionState::Review,
            ctx_percent: 0.5,
            tools: Vec::new(),
            tool: String::new(),
            idle: String::new(),
        });
        hooks
    }

    /// `a` on a `◆ 等回答` row opens the answer composer; what is typed goes
    /// to `answer_session` and not to the supervisor conversation.
    #[test]
    fn a_answers_a_session_waiting_on_a_question() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        assert_eq!(panel.answering.as_deref(), Some("s4"));
        assert!(hooks.answered.is_empty(), "the composer opens first");
        assert_eq!(panel.draft, "", "the answer starts empty");

        type_str("main branch", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            hooks.answered,
            vec![("s4".to_string(), "main branch".to_string())]
        );
        assert!(panel.answering.is_none(), "the composer closes on send");
        assert_eq!(panel.draft, "", "the draft is consumed by the answer");
    }

    /// Esc closes the answer composer without sending, and the ordinary
    /// composer keeps its own draft untouched.
    #[test]
    fn esc_closes_the_answer_composer_without_sending() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        type_str("wrong window", &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.answering.is_none());
        assert!(hooks.answered.is_empty(), "Esc never sends");
        assert_eq!(panel.draft, "", "the aborted answer is dropped");
    }

    /// A half-typed conversation line survives a whole answer round trip.
    ///
    /// The composer used to type into `panel.draft` itself, so answering
    /// consumed the conversation's words and abandoning an answer lost them.
    #[test]
    fn the_conversation_draft_survives_an_answer_round_trip() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Input;
        type_str("half a message", &mut panel, &mut hooks);

        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());
        press(Key::Answer, &mut panel, &mut hooks);
        assert_eq!(panel.draft, "", "the answer composer starts empty");
        type_str("main branch", &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);

        assert_eq!(
            hooks.answered,
            vec![("s4".to_string(), "main branch".to_string())],
            "only the answer reached the worker"
        );
        assert_eq!(
            panel.draft, "half a message",
            "the conversation draft is still there"
        );
    }

    /// `Tab` must not walk the focus away from an open answer composer.
    ///
    /// It used to, and the half-typed answer then lived in a buffer the INPUT
    /// pane owned: an `Esc` there cleared it, and coming back to SIDE and
    /// pressing Enter sent whatever had been typed since as the answer.
    #[test]
    fn tab_does_not_leave_an_open_answer_composer() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        type_str("main branch", &mut panel, &mut hooks);
        press(Key::Next, &mut panel, &mut hooks);

        assert_eq!(panel.focus, Focus::Side, "the composer keeps the keyboard");
        assert_eq!(panel.answering.as_deref(), Some("s4"));
        assert_eq!(panel.draft, "main branch", "the answer is intact");
        let hint = panel.hint.as_deref().expect("Tab says why");
        assert!(hint.contains("Tab"), "{hint:?}");

        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            hooks.answered,
            vec![("s4".to_string(), "main branch".to_string())]
        );
    }

    /// Abandoning an answer must not cost a half-typed conversation line.
    #[test]
    fn abandoning_an_answer_keeps_the_conversation_draft() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Input;
        type_str("half a message", &mut panel, &mut hooks);

        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());
        press(Key::Answer, &mut panel, &mut hooks);
        type_str("wrong window", &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);

        assert!(panel.answering.is_none());
        assert!(hooks.answered.is_empty(), "Esc never sends");
        assert_eq!(
            panel.draft, "half a message",
            "the conversation draft is restored, not cleared"
        );
    }

    /// Enter on the answer composer with nothing typed says so instead of
    /// sending an empty answer.
    #[test]
    fn an_empty_answer_is_not_sent() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s4".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.answered.is_empty());
        assert!(panel.answering.is_none(), "the composer closes either way");
    }

    /// `a` on a `◆ 待验收` row accepts the finished work in one press: the
    /// review is a decision the person has already read.
    #[test]
    fn a_accepts_a_session_awaiting_review() {
        let mut hooks = waiters();
        hooks.criteria = Some(3);
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s5".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        assert_eq!(hooks.accepted, vec!["s5".to_string()]);
        assert!(panel.answering.is_none(), "accepting opens no composer");
        // The reply names the work and how many criteria it promised: the
        // ticket row said only `◆ 待验收`, which is what left the person
        // accepting a job they could not name.
        let hint = panel
            .hint
            .as_deref()
            .expect("the acceptance names the work");
        assert!(hint.contains("s5"), "the row id: {hint:?}");
        assert!(hint.contains("deploy"), "the work: {hint:?}");
        assert!(hint.contains('3'), "the criterion count: {hint:?}");
        assert!(hint.contains("验收标准"), "the contract: {hint:?}");
    }

    /// The count is the ticket's contract; when the host cannot report one the
    /// line says so rather than printing a made-up zero.
    #[test]
    fn a_review_row_without_a_reported_count_says_so() {
        let mut hooks = waiters();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s5".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        assert_eq!(hooks.accepted, vec!["s5".to_string()]);
        let hint = panel.hint.as_deref().expect("a line");
        assert!(hint.contains("s5"), "{hint:?}");
        assert!(hint.contains("未上报"), "no invented count: {hint:?}");
    }

    /// `a` on a running or idle session has nothing to act on, and says so
    /// instead of opening a composer that could only be refused later.
    #[test]
    fn a_on_a_running_session_says_so() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s1".to_string());

        press(Key::Answer, &mut panel, &mut hooks);
        assert!(hooks.answered.is_empty());
        assert!(hooks.accepted.is_empty());
        assert!(panel.answering.is_none());
        assert!(
            panel.hint.is_some(),
            "the refusal is said: {:?}",
            panel.hint
        );
    }

    #[test]
    fn the_hub_opens_on_the_selected_side_row() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        panel.side_sel = Some("s2".to_string());
        press(Key::OpenHub, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the hub is open");
        assert_eq!(hub.selected.as_deref(), Some("s2"));
        assert_eq!(hub.screen, crate::hub::HubScreen::Roster);
    }

    #[test]
    fn the_hub_opens_on_the_first_agent_without_a_side_selection() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().and_then(|hub| hub.selected.clone()),
            Some("s1".to_string())
        );
    }

    /// A listening worker rides the fast tick, so an omp dialog keeps up.
    ///
    /// An ACP worker is resident between turns: its transcript grows while the
    /// person reads it, with no state change to announce the new lines.
    #[test]
    fn a_listening_session_is_live_for_the_transcript_tick() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("open");
        let id = hub.output_id.clone().expect("a transcript is anchored");
        {
            let hub_mut = panel.hub.as_mut().unwrap();
            hub_mut.selected = Some(id.clone());
        }
        // Force the row to `Listening` and confirm the tick gate admits it.
        for row in &mut panel.snapshot.sessions {
            if row.id == id {
                row.state = SessionState::Listening;
            }
        }
        assert!(
            hub_live(&panel),
            "a listening worker must refresh between snapshots"
        );
        for row in &mut panel.snapshot.sessions {
            if row.id == id {
                row.state = SessionState::Idle;
            }
        }
        assert!(!hub_live(&panel), "an idle session does not");
    }

    #[test]
    fn the_hub_roster_moves_and_clamps() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
        press(Key::Char('j'), &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s3"));
        press(Key::Down, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().selected.as_deref(),
            Some("s3"),
            "the last row is the floor"
        );
        press(Key::Home, &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s1"));
    }

    #[test]
    fn enter_opens_the_detail_and_esc_returns_with_the_selection() {
        let mut hooks = roster();
        hooks.output = vec!["line one".to_string(), "line two".to_string()];
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        {
            let hub = panel.hub.as_ref().expect("still open");
            assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
            assert_eq!(hub.output, vec!["line one", "line two"]);
            assert_eq!(hub.output_id.as_deref(), Some("s2"));
        }
        press(Key::Cancel, &mut panel, &mut hooks);
        {
            let hub = panel.hub.as_ref().expect("back on the roster");
            assert_eq!(hub.screen, crate::hub::HubScreen::Roster);
            assert_eq!(
                hub.selected.as_deref(),
                Some("s2"),
                "Esc keeps the selection"
            );
        }
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.hub.is_none(), "the second Esc closes the hub");
    }

    #[test]
    fn the_hub_swallows_keys_meant_for_the_console() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Approve, &mut panel, &mut hooks);
        press(Key::NextCard, &mut panel, &mut hooks);
        assert!(hooks.decided.is_empty(), "y must not decide a card");
        assert!(panel.draft.is_empty(), "and must not type either");
        assert!(panel.hub.is_some());
    }

    #[test]
    fn revive_and_stop_follow_the_lifecycle() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);

        // s1 is running: `r` is refused locally, `x` arms a stop.
        press(Key::Char('r'), &mut panel, &mut hooks);
        assert!(hooks.revived.is_empty(), "a running turn is not revived");
        assert!(panel
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("正在运行")));
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().confirm_stop.as_deref(),
            Some("s1")
        );
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(hooks.stopped, vec!["s1".to_string()]);

        // s2 is done: `r` revives it; `x` is refused.
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
        press(Key::Char('r'), &mut panel, &mut hooks);
        assert_eq!(hooks.revived, vec!["s2".to_string()]);

        // s3 is idle: `r` revives it, `x` is refused.
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
        press(Key::Char('r'), &mut panel, &mut hooks);
        assert_eq!(hooks.revived.len(), 2, "an idle session revives");
    }

    #[test]
    fn stop_needs_two_presses() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Stop, &mut panel, &mut hooks);
        assert!(hooks.stopped.is_empty(), "the first press only arms");
        assert_eq!(
            panel.hub.as_ref().unwrap().confirm_stop.as_deref(),
            Some("s1")
        );
        press(Key::Stop, &mut panel, &mut hooks);
        assert_eq!(hooks.stopped, vec!["s1".to_string()]);
        assert!(panel.hub.as_ref().unwrap().confirm_stop.is_none());
    }

    #[test]
    fn the_filter_narrows_the_roster_and_esc_clears_it() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('/'), &mut panel, &mut hooks);
        assert!(panel.hub.as_ref().unwrap().filtering);
        type_str("rot", &mut panel, &mut hooks);
        {
            let hub = panel.hub.as_ref().unwrap();
            assert_eq!(hub.filter, "rot");
            assert_eq!(hub.selected.as_deref(), Some("s2"));
        }
        // Enter leaves filter mode but keeps the filter.
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(!panel.hub.as_ref().unwrap().filtering);
        assert_eq!(panel.hub.as_ref().unwrap().filter, "rot");
        // Esc clears the filter before closing the hub.
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.hub.as_ref().unwrap().filter.is_empty());
        assert!(panel.hub.is_some());
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.hub.is_none());
    }

    #[test]
    fn a_vanished_agent_hands_the_cursor_to_its_neighbour() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));

        // s2 finishes and leaves the roster: the cursor takes the row that
        // slid into its slot, not the top of the list.
        let mut fresh = hooks.snapshot();
        fresh.sessions.retain(|row| row.id != "s2");
        panel.apply_snapshot(fresh);
        assert_eq!(
            panel.hub.as_ref().unwrap().selected.as_deref(),
            Some("s3"),
            "the cursor follows its slot"
        );
    }

    #[test]
    fn an_empty_roster_falls_back_to_the_roster_screen() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Detail
        );
        let mut fresh = hooks.snapshot();
        fresh.sessions.clear();
        panel.apply_snapshot(fresh);
        let hub = panel.hub.as_ref().unwrap();
        assert!(hub.selected.is_none());
        assert_eq!(
            hub.screen,
            crate::hub::HubScreen::Roster,
            "a detail for a vanished agent has nothing to show"
        );
    }

    /// `⏎` on a SESSIONS row opens the hub's full-screen detail, not the small
    /// overlay: the overlay cannot show a worker's live output.
    #[test]
    fn enter_on_a_side_session_opens_the_hub_detail() {
        let mut hooks = roster();
        hooks.output = vec!["live line".to_string()];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("s2".to_string());
        press(Key::Submit, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the hub opened");
        assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
        assert_eq!(hub.selected.as_deref(), Some("s2"));
        assert_eq!(hub.output, vec!["live line".to_string()]);
        assert_eq!(hub.output_id.as_deref(), Some("s2"));
        assert!(panel.detail.is_none(), "not the small overlay");
    }

    #[test]
    fn opening_the_detail_pulls_the_structured_blocks_too() {
        let mut hooks = roster();
        hooks.blocks = vec![aish_core::OutputBlock {
            kind: aish_core::BlockKind::Thinking,
            text: "weighing the risk".to_string(),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        }];
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the detail opened");
        assert_eq!(hub.blocks.len(), 1, "the block ring is read at open");
        assert_eq!(hub.blocks[0].text, "weighing the risk");
    }

    /// The split view shows a transcript without a trip through the detail.
    ///
    /// `output_id` used to be set only by `⏎`, and the inspector paints a
    /// transcript only for the agent it names — so browsing the roster left the
    /// right-hand column reading `Output —`, which is the one thing the split
    /// view exists to show.
    #[test]
    fn the_inspector_follows_the_cursor_without_opening_the_detail() {
        let mut hooks = roster();
        hooks.blocks = vec![aish_core::OutputBlock {
            kind: aish_core::BlockKind::User,
            text: "rotate the token".to_string(),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        }];
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the hub opened");
        assert_eq!(
            hub.screen,
            crate::hub::HubScreen::Roster,
            "still on the roster"
        );
        assert_eq!(
            hub.output_id.as_deref(),
            Some("s1"),
            "the transcript belongs to the cursor's agent"
        );
        assert_eq!(
            hub.blocks.len(),
            1,
            "the inspector has a transcript to paint"
        );

        // Moving the cursor hands the column to the new agent.
        press(Key::Down, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().unwrap();
        assert_eq!(hub.selected.as_deref(), Some("s2"));
        assert_eq!(
            hub.output_id.as_deref(),
            Some("s2"),
            "the transcript follows the cursor"
        );
    }

    /// Re-entering the detail keeps the scroll position the person left.
    ///
    /// The `⏎` arm used to refetch and rewind, so looking away and back lost
    /// the place in a long transcript.
    #[test]
    fn re_entering_the_detail_keeps_the_scroll_position() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Detail
        );
        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Roster
        );
        panel.hub.as_mut().unwrap().scroll = 7;
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().scroll,
            7,
            "the place in the transcript survives the round trip"
        );
    }

    /// An empty roster has no agent to read a transcript from.
    #[test]
    fn an_empty_roster_clears_the_transcript_buffers() {
        let mut hooks = roster();
        hooks.blocks = vec![aish_core::OutputBlock {
            kind: aish_core::BlockKind::Text,
            text: "stale".to_string(),
            tool: String::new(),
            ok: None,
            at: 0,

            ..Default::default()
        }];
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().blocks.len(), 1);
        let mut fresh = hooks.snapshot();
        fresh.sessions.clear();
        panel.apply_snapshot(fresh);
        press(Key::Down, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().unwrap();
        assert!(hub.output_id.is_none());
        assert!(
            hub.blocks.is_empty(),
            "a vanished agent must not keep painting its transcript: {:?}",
            hub.blocks
        );
    }

    /// The dialog is one key from the roster and one step past the detail.
    #[test]
    fn the_dialog_is_reached_by_t_from_the_roster() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the hub is open");
        assert_eq!(hub.screen, crate::hub::HubScreen::Dialog);
        assert_eq!(hub.selected.as_deref(), Some("s1"));
    }

    /// From the detail, `⏎` goes one step further in rather than doing nothing.
    #[test]
    fn enter_on_the_detail_opens_the_dialog() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Detail
        );
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Dialog
        );
    }

    /// `Esc` undoes one step: dialog → detail → roster → closed.
    ///
    /// The dialog must not fall straight back to the roster, or the key means
    /// two different jumps depending on which screen it was pressed on.
    #[test]
    fn escape_walks_back_from_the_dialog_one_screen_at_a_time() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Dialog
        );

        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Detail,
            "the dialog returns to the detail it was opened from"
        );

        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().screen,
            crate::hub::HubScreen::Roster
        );

        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.hub.is_none(), "then the hub closes");
    }

    /// The dialog keeps the selection, so `Esc` lands on the same agent.
    #[test]
    fn the_dialog_keeps_the_selection_across_the_walk_back() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
        press(Key::Cancel, &mut panel, &mut hooks);
        press(Key::Cancel, &mut panel, &mut hooks);
        assert_eq!(
            panel.hub.as_ref().unwrap().selected.as_deref(),
            Some("s2"),
            "the cursor did not move on the way back"
        );
    }

    /// The dialog scrolls, and its bound is its own.
    ///
    /// The dialog drops the metadata sections, so its row count is lower than
    /// the inspector's: a bound measured with the inspector's rows would let
    /// `PgDn` bank rows the painter never draws.
    #[test]
    fn the_dialog_scrolls_within_its_own_bound() {
        let mut hooks = roster();
        hooks.blocks = (0..40)
            .map(|n| aish_core::OutputBlock {
                kind: aish_core::BlockKind::Text,
                text: format!("line {n}"),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            })
            .collect();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        for _ in 0..20 {
            press(Key::Down, &mut panel, &mut hooks);
        }
        let hub = panel.hub.as_ref().unwrap();
        let max = hub_scroll_max(hub, &panel.snapshot, crate::hub::dialog_text_width(120), 27);
        assert!(hub.scroll > 0, "the dialog scrolled");
        assert!(
            hub.scroll <= max,
            "scroll {} must stay within the dialog's bound {max}",
            hub.scroll
        );
    }

    /// `⏎` on the dialog is a no-op, so it must not rewind the reader's place.
    ///
    /// `Esc` does reset the scroll — a screen that reopens at the top is the
    /// expected behaviour — so the position that has to survive is the one
    /// across a key that means nothing.
    #[test]
    fn pressing_enter_in_the_dialog_keeps_the_scroll_position() {
        let mut hooks = roster();
        hooks.blocks = (0..40)
            .map(|n| aish_core::OutputBlock {
                kind: aish_core::BlockKind::Text,
                text: format!("line {n}"),
                tool: String::new(),
                ok: None,
                at: 0,

                ..Default::default()
            })
            .collect();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        for _ in 0..5 {
            press(Key::Down, &mut panel, &mut hooks);
        }
        let before = panel.hub.as_ref().unwrap().scroll;
        assert!(before > 0);
        press(Key::Submit, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().unwrap();
        assert_eq!(hub.screen, crate::hub::HubScreen::Dialog);
        assert_eq!(hub.scroll, before, "a no-op key must not rewind");
    }

    /// The dialog composer sends a follow-up to the agent it was opened on.
    #[test]
    fn the_dialog_composer_sends_a_follow_up_to_the_selected_agent() {
        let mut hooks = roster();
        hooks.can_converse = true;
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        // Move the cursor on the roster: in the dialog `j`/`k` scroll the
        // transcript instead, so the selection has to be made first.
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        assert_eq!(panel.hub.as_ref().unwrap().selected.as_deref(), Some("s2"));
        press(Key::Char('i'), &mut panel, &mut hooks);
        assert_eq!(panel.conversing.as_deref(), Some("s2"));
        for ch in "go on".chars() {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            hooks.conversed,
            vec![("s2".to_string(), "go on".to_string())],
            "the message reached the selected agent verbatim"
        );
        assert!(
            panel.conversing.is_none(),
            "a delivered message closes the composer"
        );
    }

    /// A worker that cannot take a follow-up gets the words back.
    ///
    /// Reporting the message as sent when it was not reads as a worker that
    /// ignored the person, and the only way they find out is by waiting for an
    /// answer that never comes.
    #[test]
    fn an_undeliverable_follow_up_keeps_its_words_and_says_so() {
        let mut hooks = roster();
        hooks.can_converse = false;
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('i'), &mut panel, &mut hooks);
        for ch in "go on".chars() {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        press(Key::Submit, &mut panel, &mut hooks);
        assert_eq!(
            panel.conversing.as_deref(),
            Some("s1"),
            "the composer stays open"
        );
        assert_eq!(panel.draft, "go on", "the words come back");
        assert!(
            panel.cursor == panel.draft.chars().count(),
            "the cursor is at the end, ready to edit"
        );
    }

    /// The composer parks the conversation draft, so `Esc` loses nothing.
    #[test]
    fn abandoning_a_dialog_message_keeps_the_conversation_draft() {
        let mut hooks = roster();
        hooks.can_converse = true;
        let mut panel = start(&mut hooks);
        for ch in "half a line".chars() {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('i'), &mut panel, &mut hooks);
        assert_eq!(panel.draft, "", "the composer starts empty");
        for ch in "not this".chars() {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.conversing.is_none());
        assert_eq!(
            panel.draft, "half a line",
            "the conversation's words survived the round trip"
        );
    }

    /// An empty Enter must not reach the worker.
    #[test]
    fn an_empty_dialog_message_is_not_sent() {
        let mut hooks = roster();
        hooks.can_converse = true;
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('i'), &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(hooks.conversed.is_empty(), "nothing was sent");
        assert_eq!(panel.conversing.as_deref(), Some("s1"));
    }

    /// The composer owns the keyboard: hub keys must not act behind it.
    #[test]
    fn the_dialog_composer_owns_printable_keys() {
        let mut hooks = roster();
        hooks.can_converse = true;
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Char('t'), &mut panel, &mut hooks);
        press(Key::Char('i'), &mut panel, &mut hooks);
        // `x` would arm a stop and `d` a delete on the hub; inside the composer
        // they are just characters.
        for ch in "xd".chars() {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        assert_eq!(panel.draft, "xd");
        let hub = panel.hub.as_ref().unwrap();
        assert!(hub.confirm_stop.is_none(), "`x` did not arm a stop");
        assert!(hub.confirm_delete.is_none(), "`d` did not arm a delete");
    }

    /// The fast tick re-reads the ring and reports a change; a ring that has
    /// not moved reports nothing, so an idle worker does not repaint.
    #[test]
    fn the_fast_tick_follows_the_block_ring() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        press(Key::OpenHub, &mut panel, &mut hooks);
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(
            !refresh_hub_output(&mut panel, &hooks),
            "nothing changed yet"
        );

        hooks.blocks.push(aish_core::OutputBlock {
            kind: aish_core::BlockKind::ToolCall,
            text: "rotate --dry-run".to_string(),
            tool: "bash".to_string(),
            ok: None,
            at: 0,

            ..Default::default()
        });
        assert!(
            refresh_hub_output(&mut panel, &hooks),
            "a new block is a change"
        );
        assert_eq!(panel.hub.as_ref().unwrap().blocks.len(), 1);
        assert!(
            !refresh_hub_output(&mut panel, &hooks),
            "the same ring is not a change"
        );
    }

    /// Only an open inspector on a running agent is polled fast: a settled row
    /// produces no new transcript, and no inspector produces nothing at all.
    #[test]
    fn only_a_running_agent_with_an_open_inspector_is_live() {
        let mut hooks = roster();
        let mut panel = start(&mut hooks);
        assert!(!hub_live(&panel), "no hub, nothing live");

        press(Key::OpenHub, &mut panel, &mut hooks);
        // The split view reads a transcript as soon as it opens, so an agent
        // that is running is already live — the fast tick has to follow it.
        assert!(
            hub_live(&panel),
            "an open hub on a running agent is live from the first frame"
        );
        press(Key::Down, &mut panel, &mut hooks);
        press(Key::Submit, &mut panel, &mut hooks);
        let id = panel.hub.as_ref().unwrap().selected.clone().unwrap();
        let running = panel
            .snapshot
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .state
            == SessionState::Running;
        assert_eq!(hub_live(&panel), running);

        // A settled row stops the fast tick even with the inspector open.
        let Some(target) = panel.hub.as_ref().unwrap().selected.clone() else {
            return;
        };
        let mut fresh = hooks.snapshot();
        for row in &mut fresh.sessions {
            if row.id == target {
                row.state = SessionState::Done;
            }
        }
        panel.apply_snapshot(fresh);
        assert!(!hub_live(&panel), "a done agent produces nothing new");
    }

    /// An AGENDA row is a ticket id; `⏎` lands on the agent working it.
    #[test]
    fn enter_on_an_agenda_row_opens_the_agent_working_it() {
        let mut hooks = roster();
        hooks.snapshot.agenda = vec![crate::state::AgendaItem {
            id: "tk-plan-abc".to_string(),
            n: "②".to_string(),
            title: "rotate".to_string(),
            session: "s2".to_string(),
            state: crate::state::AgendaState::Run,
            dep: String::new(),
            dep_met: false,
            progress: None,
            priority: 0,
        }];
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("tk-plan-abc".to_string());
        press(Key::Submit, &mut panel, &mut hooks);
        let hub = panel.hub.as_ref().expect("the hub opened");
        assert_eq!(hub.screen, crate::hub::HubScreen::Detail);
        assert_eq!(hub.selected.as_deref(), Some("s2"));
    }

    /// The other sections keep the overlay: only agent rows are the hub's.
    #[test]
    fn enter_on_a_watch_row_keeps_the_overlay() {
        let mut hooks = roster();
        hooks.snapshot.watch = vec![crate::state::WatchRow {
            id: "w1".to_string(),
            name: "disk /".to_string(),
            value: "71%".to_string(),
            history: Vec::new(),
            bad: false,
            note: String::new(),
            at: "14:05".to_string(),
        }];
        hooks.detail = Some(Detail::row("监视 · disk /", &[("当前", "71%")]));
        let mut panel = start(&mut hooks);
        panel.focus = Focus::Side;
        panel.side_sel = Some("w1".to_string());
        press(Key::Submit, &mut panel, &mut hooks);
        assert!(panel.hub.is_none(), "a watch row is not an agent");
        assert!(panel.detail.is_some());
    }

    #[test]
    fn ctrl_s_and_alt_a_open_the_hub() {
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(Key::from_key_event(ctrl_s), Key::OpenHub);
        let alt_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT);
        assert_eq!(Key::from_key_event(alt_a), Key::OpenHub);
    }

    /// A narrow terminal (80 columns) is below `SPLIT_MIN_WIDTH`, so the hub
    /// draws one column and `Tab` swaps the inspector in and out.
    #[test]
    fn tab_swaps_the_narrow_inspector() {
        const NARROW: u16 = 80;
        let mut hooks = roster();
        let mut panel = Panel::default();
        panel.apply_snapshot(hooks.snapshot());
        refresh(&mut panel, NARROW, H);
        let narrow = |key: Key, panel: &mut Panel, hooks: &mut FakeHooks| {
            apply_key(key, panel, hooks, NARROW, H)
        };
        narrow(Key::OpenHub, &mut panel, &mut hooks);
        assert!(!panel.hub.as_ref().unwrap().narrow_detail, "roster first");
        narrow(Key::Next, &mut panel, &mut hooks);
        assert!(panel.hub.as_ref().unwrap().narrow_detail, "Tab shows it");
        narrow(Key::Next, &mut panel, &mut hooks);
        assert!(!panel.hub.as_ref().unwrap().narrow_detail, "Tab hides it");
    }

    fn proactive_decision(id: &str) -> crate::state::ProactiveDecision {
        crate::state::ProactiveDecision {
            signal_id: id.to_string(),
            category: "watch".to_string(),
            verdict: "act".to_string(),
            silent: false,
            depth: "notify".to_string(),
            outcome: "logged".to_string(),
            suppressed_by: String::new(),
            why: String::new(),
            created_at: "12:00".to_string(),
        }
    }

    fn proactive_hooks(ids: &[&str]) -> FakeHooks {
        let mut hooks = busy();
        hooks.snapshot.proactive = crate::state::ProactiveView {
            mode: "active".to_string(),
            categories_enabled: vec!["watch".to_string()],
            recent_log: ids.iter().map(|id| proactive_decision(id)).collect(),
            ..crate::state::ProactiveView::default()
        };
        hooks
    }

    #[test]
    fn ctrl_p_opens_the_proactive_panel_and_input_keeps_p_as_text() {
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert_eq!(Key::from_key_event(ctrl_p), Key::OpenProactive);

        let mut hooks = proactive_hooks(&["sig-1"]);
        let mut panel = start(&mut hooks);
        type_str("please", &mut panel, &mut hooks);
        assert_eq!(panel.draft, "please");
        assert!(
            panel.proactive_panel.is_none(),
            "typing p in INPUT must not open an overlay"
        );
        press(Key::OpenProactive, &mut panel, &mut hooks);
        assert!(panel.proactive_panel.is_some());
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(panel.proactive_panel.is_none());

        // `p` opens it from SIDE too; the composer keeps its parked draft.
        panel.focus = Focus::Side;
        press(Key::Char('p'), &mut panel, &mut hooks);
        assert!(panel.proactive_panel.is_some());
        assert_eq!(panel.draft, "please");
        press(Key::Cancel, &mut panel, &mut hooks);
        assert!(!panel.overlay_open());
    }

    #[test]
    fn proactive_feedback_keys_dispatch_the_selected_decision() {
        let mut hooks = proactive_hooks(&["sig-old", "sig-new"]);
        let mut panel = start(&mut hooks);
        press(Key::OpenProactive, &mut panel, &mut hooks);

        press(Key::Char('u'), &mut panel, &mut hooks);
        assert_eq!(
            hooks.proactive_feedback,
            vec![(
                "sig-new".to_string(),
                crate::state::ProactiveFeedbackKind::Useful
            )]
        );
        assert!(
            panel.hint.as_deref().is_some_and(|hint| hint
                == crate::text::proactive_feedback_ok(crate::state::ProactiveFeedbackKind::Useful)),
            "the confirmation is shown without a raw signal id: {:?}",
            panel.hint
        );

        // Move to the older decision; every action now targets it.
        press(Key::Up, &mut panel, &mut hooks);
        assert_eq!(
            Key::from_key_event(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            Key::Deny,
            "the real `n` key arrives as Deny"
        );
        for (key, kind) in [
            (Key::Deny, crate::state::ProactiveFeedbackKind::NotUseful),
            (Key::Char('s'), crate::state::ProactiveFeedbackKind::NotNow),
            (
                Key::Char('m'),
                crate::state::ProactiveFeedbackKind::MuteCategory,
            ),
            (
                Key::Char('M'),
                crate::state::ProactiveFeedbackKind::UnmuteCategory,
            ),
        ] {
            press(key, &mut panel, &mut hooks);
            let (signal, got) = hooks.proactive_feedback.last().unwrap();
            assert_eq!(signal, "sig-old");
            assert_eq!(*got, kind);
        }
        assert_eq!(hooks.proactive_feedback.len(), 5);
    }

    #[test]
    fn proactive_feedback_without_a_decision_never_reaches_the_shell() {
        let mut hooks = proactive_hooks(&[]);
        let mut panel = start(&mut hooks);
        press(Key::OpenProactive, &mut panel, &mut hooks);
        for key in [
            Key::Char('u'),
            Key::Deny,
            Key::Char('s'),
            Key::Char('m'),
            Key::Char('M'),
        ] {
            press(key, &mut panel, &mut hooks);
        }
        assert!(
            hooks.proactive_feedback.is_empty(),
            "no decision selected means no feedback call"
        );
        let expected = crate::text::proactive_no_decision_selected();
        assert_eq!(panel.hint.as_deref(), Some(expected.as_str()));
        assert!(
            panel.proactive_panel.is_some(),
            "the panel stays open to say why"
        );
    }

    /// Feedback keys outside the panel are ordinary keys, not silent actions.
    #[test]
    fn feedback_keys_do_not_fire_outside_the_proactive_panel() {
        let mut hooks = proactive_hooks(&["sig-1"]);
        let mut panel = start(&mut hooks);
        press(Key::Char('u'), &mut panel, &mut hooks);
        assert!(hooks.proactive_feedback.is_empty());
        assert_eq!(panel.draft, "u");
    }

    #[test]
    fn proactive_card_inline_feedback_dispatches_the_selected_signal() {
        let mut hooks = busy();
        hooks.snapshot.timeline = vec![proactive_card("d-pro", Some("sig-7"))];
        let mut panel = start(&mut hooks);
        panel.focus_chat();

        for (key, kind) in [
            (Key::Char('u'), crate::state::ProactiveFeedbackKind::Useful),
            (
                Key::Char('N'),
                crate::state::ProactiveFeedbackKind::NotUseful,
            ),
            (Key::Char('s'), crate::state::ProactiveFeedbackKind::NotNow),
            (
                Key::Char('m'),
                crate::state::ProactiveFeedbackKind::MuteCategory,
            ),
            (
                Key::Char('M'),
                crate::state::ProactiveFeedbackKind::UnmuteCategory,
            ),
        ] {
            press(key, &mut panel, &mut hooks);
            assert_eq!(
                hooks.proactive_feedback.last(),
                Some(&("sig-7".to_string(), kind))
            );
            assert!(
                panel
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains(&crate::text::proactive_feedback_label(kind))),
                "the confirmation is shown: {:?}",
                panel.hint
            );
            assert!(panel.draft.is_empty(), "feedback keys must not become text");
        }
        assert_eq!(hooks.proactive_feedback.len(), 5);
        assert_eq!(panel.focus, Focus::Chat);
    }

    #[test]
    fn proactive_card_keeps_deny_and_without_a_signal_falls_back_to_typing() {
        let mut hooks = busy();
        hooks.snapshot.timeline = vec![proactive_card("d-pro", None)];
        let mut panel = start(&mut hooks);
        panel.focus_chat();

        for ch in ['u', 'N', 's', 'm', 'M'] {
            press(Key::Char(ch), &mut panel, &mut hooks);
        }
        assert!(hooks.proactive_feedback.is_empty());
        assert_eq!(panel.draft, "uNsmM");
        assert_eq!(panel.focus, Focus::Input);

        let mut hooks = busy();
        hooks.snapshot.timeline = vec![proactive_card("d-pro", Some("sig-7"))];
        let mut panel = start(&mut hooks);
        panel.focus_chat();
        press(Key::Deny, &mut panel, &mut hooks);
        assert_eq!(hooks.decided, vec![("d-pro".to_string(), false)]);
        assert!(
            hooks.proactive_feedback.is_empty(),
            "`n` stays the card's deny key"
        );
    }
}
