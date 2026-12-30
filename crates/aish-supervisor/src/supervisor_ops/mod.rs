//! Domain submodules that together implement [`Supervisor`].
//!
//! Each file holds one `impl Supervisor` block. The type and its state live at
//! the crate root so every submodule shares the same private fields; methods
//! called across submodules are `pub(super)` (or `pub(crate)` when another
//! crate module calls them).

mod decisions;
mod proactive;
mod state_io;
mod tickets;
mod watch_timers;
