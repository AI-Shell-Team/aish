//! Persistent PTY session support: a long-lived bash process behind a PTY,
//! with terminal/PS1 cleanup, remote SSH context probing, interactive
//! dialogs, and child-process helpers split into submodules.

mod child;
mod dialogs;
mod pty;
mod remote;
mod ssh_output;
mod terminal;

#[cfg(test)]
mod test_support;

pub use child::{is_interactive_command, shell_quote_escape};
pub use pty::{pty_exec_active, PersistentPty};
pub(crate) use terminal::follow_terminal_resize;
