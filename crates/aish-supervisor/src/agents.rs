//! External coding agents the supervisor can dispatch a ticket to.
//!
//! The supervisor does not do the work itself: it decides *what* must happen
//! and then hands the ticket to a worker. The cheapest worker is aish's own
//! model loop; when a ticket is too large for that, or when aish's loop fails,
//! the ticket escalates to a coding agent already installed on this machine.
//!
//! Only agents that can run headless are listed. An interactive TUI cannot be
//! driven by a supervisor: it would take the terminal over, which is exactly
//! what the fullscreen panel must never allow.
//!
//! Everything here is a plain `Command` against the filesystem, so a test can
//! point `PATH` at a stub and observe the argv an agent would receive.
//!
//! Three things this module refuses to guess:
//!
//! 1. **Where an agent is.** A daemon does not inherit a login shell's `PATH`
//!    (see [`fallback_dirs`]), so "not installed" was the answer for tools the
//!    person uses every day.
//! 2. **Whether it can actually run.** A file with an execute bit is not an
//!    agent: an unauthenticated `codex` exits non-zero, a `omp` built against a
//!    dead provider answers with an error. [`preflight`] runs each binary once
//!    with a harmless prompt and remembers what happened, so a broken agent is
//!    discovered in seconds instead of after a 600 s ticket.
//! 3. **What it is allowed to do.** These tools have no channel back to the
//!    approval gate, so the policy has to be decided in argv before the process
//!    starts — that is [`Consent`], derived from `supervisor.autonomy`.

mod argv;
mod model;
mod parse;
mod probe;
mod run;
#[cfg(test)]
mod tests;

pub use model::*;
pub use parse::*;
pub use probe::*;
pub use run::*;
