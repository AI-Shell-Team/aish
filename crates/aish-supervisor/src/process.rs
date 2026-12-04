//! Signalling a worker's whole process group.
//!
//! A worker is spawned in a group of its own (`Command::process_group(0)`), so
//! its pid is also its pgid. Killing the pid alone is not enough: a worker that
//! runs a shell command, a `node` shim or an agent launcher leaves children
//! behind, and those grandchildren keep spending tokens while the board says the
//! ticket is stopped. Observed exactly that way: the direct child died, the
//! `sleep` underneath it did not, and a stop looked like a no-op.
//!
//! One function, one rule: the group is what a stop signals.
//!
//! Every worker in this workspace is spawned with `.process_group(0)`, so `pid`
//! is both the child and its group. That is what makes this safe to call from
//! the supervisor: the group contains the worker and nothing else.

/// Kill the process group whose id is `pid`.
///
/// Best effort by design: `ESRCH` means the group is already gone, which is the
/// state the caller wanted. `pid == 0` (our own group) and our own pid are
/// refused, because a caller that passed the wrong number would otherwise take
/// the supervisor down with the worker.
pub fn kill_group(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // SAFETY: `killpg` looks a group up by id and sends a signal; it has no
    // memory safety surface, and a group that no longer exists is an error we
    // deliberately ignore.
    unsafe {
        libc::killpg(pid as libc::pid_t, libc::SIGKILL);
    }
}
