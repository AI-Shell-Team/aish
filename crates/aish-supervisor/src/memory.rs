//! The supervisor's own durable memory: what was done, what was decided, what
//! the person prefers, and what this machine's environment is.
//!
//! The board contract keeps a worker's execution out of the supervisor's
//! context. This module is the other half of that rule: the *conclusions* the
//! board reaches are worth keeping across turns, restarts and session switches,
//! but only as bounded one-line facts — never as a worker's transcript.
//!
//! Two lifetimes are involved and they must not be conflated:
//!
//! - **Dialogue** (`aish_shell::board_brain::Conversation`) is session-scoped. It
//!   is reset when the person resumes or forks a session, because the turns of
//!   the previous conversation are not context for the new one.
//! - **This memory** is board-scoped. It survives `/resume`, `/fork` and a
//!   restart: an entry records the session that produced it as *provenance*,
//!   never as a filter, so "what did we decide last week" still answers after
//!   the shell mints a new session uuid.
//!
//! What is stored, and what is deliberately not:
//!
//! - one line per fact — a task outcome is its title and the verdict on its
//!   card, never the worker's answer;
//! - nothing that looks like a credential: every entry passes the shell's
//!   secret scanner on the way in **and** on the way out, because the file is
//!   user-editable and a hand-added key would otherwise reach the planner;
//! - a bounded amount of it: per-entry, per-kind and per-file caps are enforced
//!   on read and on write, oldest first.
//!
//! The file sits next to `config.yaml` and `MEMORY.md` (one `AISH_CONFIG_DIR`
//! override applies to all of them), is written atomically under a `flock`
//! sidecar, and is created owner-only.

mod render;
mod scan;
mod store;
#[cfg(test)]
mod tests;
mod types;

pub use render::*;
pub use scan::*;
pub use types::*;
