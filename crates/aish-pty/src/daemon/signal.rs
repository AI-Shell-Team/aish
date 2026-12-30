//! SIGCHLD self-pipe, fd helpers, and OSC 5151 scrollback stripping.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use aish_core::{AishError, Result};
use libc::{self, c_int};
use nix::unistd::Pid;

// ---------------------------------------------------------------------------
// Signal handling (SIGCHLD via self-pipe)
// ---------------------------------------------------------------------------

/// Self-pipe for receiving SIGCHLD in the select loop.
pub(super) struct SigchldPipe {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
}

// SAFETY: [Category 9 — incorrect Send/Sync + Category 8 — FFI]
// `SIGCHLD_WRITE_FD` is a process-global fd written from an async-signal
// handler. Access is safe because: (1) only one signal handler runs at a time
// per thread (POSIX guarantee), (2) the value is set once during install()
// before the handler is registered and only reset to -1 in Drop after the
// handler is unregistered, (3) `libc::write` is async-signal-safe per
// POSIX.1-2017 §2.4.1.
static mut SIGCHLD_WRITE_FD: c_int = -1;

extern "C" fn sigchld_handler(_sig: c_int) {
    // SAFETY: [Category 8 — FFI] [Category 9 — Send/Sync]
    // `write()` is async-signal-safe (POSIX). The guard `>= 0` check and the
    // single-byte write are non-branching and cannot allocate, satisfying the
    // async-signal-safety constraints. See `SIGCHLD_WRITE_FD` comment above.
    unsafe {
        if SIGCHLD_WRITE_FD >= 0 {
            let buf = [1u8];
            libc::write(SIGCHLD_WRITE_FD, buf.as_ptr() as *const _, 1);
        }
    }
}

impl SigchldPipe {
    pub(super) fn install() -> Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: [Category 8 — FFI] `pipe()` writes two c_int into the
        // 8-byte array `fds`. The pointer is valid and properly aligned.
        let ret = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if ret != 0 {
            return Err(AishError::Pty(format!(
                "pipe() for SIGCHLD failed: {}",
                io::Error::last_os_error()
            )));
        }

        // Set both ends non-blocking
        for fd in &fds {
            set_fd_nonblocking(*fd)?;
        }
        // Set close-on-exec
        for fd in &fds {
            set_fd_cloexec(*fd)?;
        }

        // SAFETY: [Category 13 — unsafe contract] `from_raw_fd` takes
        // ownership of an fd that was just created by `pipe()` and not yet
        // owned by any `OwnedFd`. The fd is valid (pipe succeeded). After
        // this, `fds[0]`/`fds[1]` must not be used directly — the `OwnedFd`
        // drops will close them.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // SAFETY: [Category 9 — Send/Sync] Store the write fd number for the
        // signal handler. This runs before `sigaction` registers the handler,
        // so no concurrent signal can race. The `OwnedFd` `write_fd` is kept
        // alive in the struct to prevent the fd from being reused.
        unsafe {
            SIGCHLD_WRITE_FD = fds[1];
        }

        // Install signal handler
        // SAFETY: [Category 4 — Uninitialized memory] `sigaction` is a POD
        // C struct; `zeroed()` produces a valid zero-initialised instance
        // whose fields we overwrite immediately below.
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = sigchld_handler as *const () as usize;
        sa.sa_flags = libc::SA_RESTART | libc::SA_NOCLDSTOP;
        // SAFETY: [Category 8 — FFI] `sigaction` with SIGCHLD installs our
        // handler. `&sa` is a valid pointer to the initialised struct.
        let ret = unsafe { libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut()) };
        if ret != 0 {
            // SAFETY: [Category 9 — Send/Sync] Disarm the global before
            // returning; the handler is not yet installed (sigaction failed),
            // so no race is possible.
            unsafe {
                SIGCHLD_WRITE_FD = -1;
            }
            return Err(AishError::Pty(format!(
                "sigaction(SIGCHLD) failed: {}",
                io::Error::last_os_error()
            )));
        }

        Ok(Self {
            read_fd,
            _write_fd: write_fd,
        })
    }

    pub(super) fn read_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    /// Drain the self-pipe (acknowledge SIGCHLD).
    pub(super) fn drain(&self) {
        let mut buf = [0u8; 64];
        let _ = nix::unistd::read(self.read_fd.as_raw_fd(), &mut buf);
    }

    /// Reap all zombie children (non-blocking).
    pub(super) fn reap_children(&self) -> bool {
        let mut any_reaped = false;
        loop {
            match nix::sys::wait::waitpid(
                Pid::from_raw(-1),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG),
            ) {
                Ok(nix::sys::wait::WaitStatus::Exited(pid, _code)) => {
                    tracing::debug!("reaped child pid={pid}");
                    any_reaped = true;
                }
                Ok(nix::sys::wait::WaitStatus::Signaled(pid, _sig, _)) => {
                    tracing::debug!("reaped signaled child pid={pid}");
                    any_reaped = true;
                }
                Ok(_) => break,
                Err(nix::errno::Errno::ECHILD) => break,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    tracing::warn!("waitpid error: {e}");
                    break;
                }
            }
        }
        any_reaped
    }
}

impl Drop for SigchldPipe {
    fn drop(&mut self) {
        // SAFETY: [Category 9 — Send/Sync] Disarm the global so the signal
        // handler becomes a no-op. Drop runs after the select loop exits, so
        // no concurrent handler invocation reads the fd while it is being
        // closed by the `OwnedFd` drop that follows.
        unsafe {
            SIGCHLD_WRITE_FD = -1;
        }
        // Restore default SIGCHLD
        // SAFETY: [Category 4 — Uninitialized memory] `sigaction` is a POD
        // C struct; zero-initialise then set SIG_DFL before the call.
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = libc::SIG_DFL;
        // SAFETY: [Category 8 — FFI] `sigaction` restores the default
        // SIGCHLD disposition. `&sa` points to the initialised struct.
        unsafe {
            libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
        }
    }
}

// ---------------------------------------------------------------------------
// FD utility functions
// ---------------------------------------------------------------------------

pub(super) fn set_fd_nonblocking(fd: RawFd) -> Result<()> {
    // SAFETY: [Category 8 — FFI] `fcntl(F_GETFL)` reads the fd's status flags.
    // `fd` is a valid open fd passed by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(AishError::Pty(format!(
            "fcntl F_GETFL failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: [Category 8 — FFI] `fcntl(F_SETFL, …)` sets the fd's status
    // flags. `fd` is valid and `flags | O_NONBLOCK` is a well-formed bitmask.
    let ret = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if ret < 0 {
        return Err(AishError::Pty(format!(
            "fcntl F_SETFL failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

pub(super) fn set_fd_cloexec(fd: RawFd) -> Result<()> {
    // SAFETY: [Category 8 — FFI] `fcntl(F_GETFD)` reads the fd's descriptor
    // flags. `fd` is a valid open fd passed by the caller.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(AishError::Pty(format!(
            "fcntl F_GETFD failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: [Category 8 — FFI] `fcntl(F_SETFD, …)` sets the fd's descriptor
    // flags. `fd` is valid and `flags | FD_CLOEXEC` is a well-formed bitmask.
    let ret = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if ret < 0 {
        return Err(AishError::Pty(format!(
            "fcntl F_SETFD failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// OSC 5151 stripping for scrollback
// ---------------------------------------------------------------------------

/// The OSC 5151 prefix used by the inner aish shell to signal the outer
/// client (session switch / new / detach).
const OSC_5151_PREFIX: &[u8] = b"\x1b]5151;";

/// Strip OSC 5151 escape sequences from a chunk of PTY output.
///
/// These sequences are **ephemeral control signals** between the inner aish
/// shell and the outer client — they must never be stored in the scrollback
/// buffer. If they were, re-attaching to the session would replay them, and
/// the outer client's `OscScanner` would extract the old command and
/// re-trigger a session switch. With two sessions whose scrollback both
/// contain an OSC 5151, this creates an infinite switch loop.
///
/// This function removes complete `\x1b]5151;…\x07` and `\x1b]5151;…\x1b\\`
/// sequences. Live output is still forwarded to clients unchanged (the outer
/// client needs the raw bytes to detect switches); only the scrollback copy
/// is cleaned.
///
/// Chunk-boundary handling: if the OSC prefix appears without a terminator
/// (the sequence was split across two PTY reads — extremely rare for the
/// ~30-byte atomic `write!` that produces it), the remaining bytes are kept
/// as-is to avoid data loss. The outer client's defence-in-depth flag
/// (`skip_osc_commands`) handles this edge case.
pub(super) fn strip_osc_5151(data: &[u8]) -> Vec<u8> {
    // Fast path: no OSC 5151 prefix anywhere in this chunk.
    if data.len() < OSC_5151_PREFIX.len()
        || !data
            .windows(OSC_5151_PREFIX.len())
            .any(|w| w == OSC_5151_PREFIX)
    {
        return data.to_vec();
    }

    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if i + OSC_5151_PREFIX.len() <= data.len()
            && &data[i..i + OSC_5151_PREFIX.len()] == OSC_5151_PREFIX
        {
            // Found OSC 5151 start — scan forward for the terminator.
            let mut j = i + OSC_5151_PREFIX.len();
            let mut end = None;
            while j < data.len() {
                if data[j] == 0x07 {
                    end = Some(j + 1);
                    break;
                }
                if data[j] == 0x1b && j + 1 < data.len() && data[j + 1] == b'\\' {
                    end = Some(j + 2);
                    break;
                }
                j += 1;
            }
            match end {
                Some(e) => i = e, // skip the entire sequence
                None => {
                    // No terminator in this chunk — keep remaining bytes
                    // verbatim to avoid data loss (chunk-boundary edge case).
                    out.extend_from_slice(&data[i..]);
                    break;
                }
            }
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}
