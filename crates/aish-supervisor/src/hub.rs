//! Sessions as first-class objects: create, query, resume, stop, delete.
//!
//! The board's SESSIONS column and the supervisor's dialogue both speak about
//! "a session" — independent work a supervisor started, each with a stable id
//! a person can come back to. A [ticket](crate::domain::Ticket) already *is*
//! that object: it has a content-addressed id, durable rows, an assignment
//! history and a result. So this module adds no second registry; it names the
//! lifecycle a ticket goes through when a person treats it as a session, and
//! derives every field from the ticket facts exactly once.
//!
//! Two rules are worth stating because each one is a bug this module exists to
//! prevent:
//!
//! 1. **The id is the session id.** No second namespace: a `s1` label on the
//!    board and a `tk-…` in the store resolve to the same object, so a resume
//!    cannot attach to "the wrong session".
//! 2. **Restoring hands over a card, never a transcript.** A resumed session
//!    starts from the previous result card (≤400 tokens). Execution detail
//!    never re-enters a worker's prompt, which is the same rule the board's
//!    context maintenance already follows (one ticket, one turn).
//!
//! Stopping and deleting answer different questions, and the difference is the
//! whole reason both exist:
//!
//! - **Stop** ([`crate::Supervisor::stop_session`]) cancels the running turn and
//!   keeps the session on the board as `idle`, resumable from its result card.
//!   Nothing is lost, so a person who stopped a mistaken turn can get back to
//!   it.
//! - **Delete** ([`crate::Supervisor::delete_session`]) removes the session for
//!   good: the ticket, its queued effects, its live row and its durable row all
//!   go, and **no tombstone is left behind**. A worker still running is
//!   cancelled first (the same signal a stop uses, plus `session::retire`
//!   rather than a fence, so a turn still unwinding from the cancelled call
//!   cannot recreate the row). A delete is therefore never undone: a later
//!   resume of that id is `UnknownTicket`, not a revival.
//!
//! The consequence of a hard delete is deliberate and has to be stated: because
//! ids are content-addressed ([`session_base_id`]), the next request that says
//! the same thing in the same conversation mints the **same** id again, and it
//! is a brand-new session with no memory of the deleted one. That is the
//! accepted trade for an explicit clean-up — the person asked for the row to be
//! gone — and it is why a model may only *delete by an id it was shown*, never
//! invent one, and why "stop" stays the non-destructive way out.

mod actions;
mod ops;
mod projection;
mod session;
#[cfg(test)]
mod tests;

pub use actions::*;
pub use projection::*;
pub use session::*;
