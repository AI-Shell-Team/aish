//! The resident supervisor daemon: IPC protocol, server loop and client.
//!
//! The supervisor state machine ([`aish_supervisor::Supervisor`]) is a leaf
//! crate with no shell dependency; this module moves it into its own process
//! so work outlives the REPL. The shell talks to it over a Unix socket with
//! newline-delimited JSON (one request line → one response line, ids matched),
//! the same wire shape the sandbox daemon uses.
//!
//! Process shape:
//! - same binary, hidden flag `--supervisor-daemon`
//! - socket at `$XDG_RUNTIME_DIR/aish/supervisor.sock` (0600)
//! - discovery sidecar `~/.local/share/aish/supervisor-daemon.json`
//! - the daemon is the only writer of `supervisor.db`

mod client;
mod server;
mod state;
#[cfg(test)]
mod tests;
mod wire;

pub use client::*;
pub use server::*;
pub use state::*;
pub use wire::*;
