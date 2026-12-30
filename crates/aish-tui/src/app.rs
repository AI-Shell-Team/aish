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

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

use crate::state::{Detail, SessionResult, Snapshot};

mod chat_key;
mod hub_keys;
mod input_key;
mod keys;
mod proactive_key;
mod runtime;
mod side_key;

pub use self::runtime::{run, run_proactive};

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

#[cfg(test)]
mod tests;
