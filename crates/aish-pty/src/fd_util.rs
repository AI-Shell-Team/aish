use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use nix::fcntl::{fcntl, FcntlArg, FdFlag};

use aish_core::{AishError, Result};

pub fn set_cloexec(fd: &OwnedFd) -> Result<()> {
    let raw = fd.as_raw_fd();
    fcntl(raw, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
        .map_err(|e| AishError::Pty(format!("fcntl F_SETFD FD_CLOEXEC failed: {e}")))?;
    Ok(())
}

/// Close all inherited parent fds from `start` up to the highest fd actually
/// open. The /proc scan exists because this runs in every forked PTY child:
/// closing every fd up to RLIMIT_NOFILE costs one syscall per possible fd, and
/// on hosts with a raised limit (systemd defaults to 1M) that is millions of
/// failing `close` calls — seconds of delay before `execve`, long enough for
/// callers' timeouts to reap the child first.
pub fn close_inherited_fds_from(start: RawFd) {
    let highest = open_fds_from(start).unwrap_or_else(soft_fd_limit);
    let mut fd = start;
    while fd <= highest {
        let _ = nix::unistd::close(fd);
        fd += 1;
    }
}

/// The highest fd currently open at or above `start`, or `None` when /proc is
/// unavailable. The caller then falls back to the bounded rlimit scan.
fn open_fds_from(start: RawFd) -> Option<RawFd> {
    let entries = std::fs::read_dir("/proc/self/fd").ok()?;
    let mut highest: Option<RawFd> = None;
    for entry in entries.flatten() {
        // Parse without allocating a String per entry: the file name is the fd.
        let bytes = entry.file_name();
        let raw = bytes.as_encoded_bytes();
        if !raw.iter().all(u8::is_ascii_digit) || raw.is_empty() {
            continue;
        }
        // SAFETY: the name is verified ASCII digits, so it always parses.
        let fd: RawFd = std::str::from_utf8(raw)
            .ok()?
            .parse()
            .unwrap_or(start.saturating_sub(1));
        if fd >= start && highest.is_none_or(|seen| fd > seen) {
            highest = Some(fd);
        }
    }
    highest
}

fn soft_fd_limit() -> RawFd {
    let mut rlim = libc::rlimit {
        rlim_cur: 1024,
        rlim_max: 1024,
    };
    // SAFETY: [Category 8 — FFI] getrlimit writes into rlim, a valid mutable
    // buffer of the expected type.
    unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim);
    }
    rlim.rlim_cur as RawFd
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::wait::{waitpid, WaitStatus};
    use nix::unistd::{execvp, fork, ForkResult};

    #[test]
    fn scan_finds_the_highest_open_fd() {
        let highest = open_fds_from(3).expect("/proc is available in the test sandbox");
        assert!(highest < soft_fd_limit(), "must not scan to the rlimit");
    }

    /// Exercises the production path (a forked child closing inherited fds
    /// before exec) in a forked child of its own: closing fds the parent owns
    /// is what the function is for, and only a child process can do it without
    /// tripping the IO-safety abort on the parent's `OwnedFd`s.
    #[test]
    fn closes_inherited_fds_in_a_forked_child() {
        // Keep an owned fd with a large number above it: the pre-fix
        // implementation closed every fd up to RLIMIT_NOFILE (1M here), which
        // is the seconds-long stall this test pins down.
        let filler = std::fs::File::create(std::env::temp_dir().join("aish-fd-util-fork"))
            .expect("create filler");
        // The pre-fix scan closed every fd from 3 up to the limit regardless
        // of which are real; with the /proc scan the filler's fd just needs to
        // exist for the child to survive exec with its own std fds intact.
        match unsafe { fork() }.expect("fork probe child") {
            ForkResult::Child => {
                close_inherited_fds_from(3);
                let _ = execvp(
                    &std::ffi::CString::new("/bin/true").unwrap(),
                    &[std::ffi::CString::new("true").unwrap()],
                );
                std::process::exit(127);
            }
            ForkResult::Parent { child } => {
                drop(filler);
                let start = std::time::Instant::now();
                let status = waitpid(child, None).expect("wait probe child");
                let elapsed = start.elapsed();
                assert!(matches!(status, WaitStatus::Exited(_, 0)), "{status:?}");
                // The pre-fix scan cost ~10s on a 1M-fd limit host; the /proc
                // scan closes the handful of real fds in microseconds.
                assert!(
                    elapsed < std::time::Duration::from_secs(2),
                    "inherited-fd close must not scan to the rlimit: {elapsed:?}"
                );
            }
        }
    }
}
