//! PTY daemon: long-lived process that holds a bash PTY session.
//!
//! The daemon survives client (aish) disconnects, keeping the bash process
//! and any running commands alive. When a client reconnects (attaches), the
//! daemon replays buffered scrollback output and resumes live streaming.
//!
//! Architecture:
//! - Single-threaded select() event loop
//! - Watches: PTY master_fd, control_fd, optional client socket, SIGCHLD self-pipe
//! - Non-blocking client socket I/O with FrameReader/FrameWriter
//! - Scrollback ring buffer for detach→reattach replay

#[path = "daemon/loop.rs"]
mod daemon_loop;
mod registry;
mod role;
mod signal;

#[cfg(test)]
mod takeover_tests;
#[cfg(test)]
mod tests;

pub use self::daemon_loop::run_pty_daemon_shell;
pub use self::registry::{
    check_daemon_alive, discover_sessions, kill_session, pty_session_dir, pty_socket_dir,
    rename_session, DaemonSessionInfo,
};
