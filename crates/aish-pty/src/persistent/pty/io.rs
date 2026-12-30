use std::os::fd::RawFd;
use std::time::{Duration, Instant};

/// Write all of `buf`, retrying `EINTR` and waiting for `EAGAIN` instead of
/// failing immediately.
///
/// The PTY master is non-blocking (reads use `select`), so a busy shell can
/// temporarily fill the PTY input queue. Treating `EAGAIN` as fatal drops the
/// command payload — the shell then sees a truncated line, or a `source` path
/// whose file has already been cleaned up, and never starts the command.
pub(super) fn write_all_waiting<F, W>(
    buf: &[u8],
    mut write_once: F,
    mut wait_writable: W,
) -> Result<(), i32>
where
    F: FnMut(&[u8]) -> Result<usize, i32>,
    W: FnMut() -> bool,
{
    let mut remaining = buf;
    while !remaining.is_empty() {
        match write_once(remaining) {
            Ok(0) => return Err(libc::EIO),
            Ok(written) => remaining = &remaining[written.min(remaining.len())..],
            Err(errno) if errno == libc::EINTR => continue,
            Err(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
                if !wait_writable() {
                    return Err(libc::ETIMEDOUT);
                }
            }
            Err(errno) => return Err(errno),
        }
    }
    Ok(())
}

/// Wait until `fd` is writable or `timeout` elapses. Returns false on timeout
/// or an error other than `EINTR`.
pub(super) fn wait_fd_writable(fd: RawFd, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = remaining.as_millis().min(i32::MAX as u128).max(1) as libc::c_int;
        let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
        if ready > 0 {
            return true;
        }
        if ready == 0 {
            return false;
        }
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if errno != libc::EINTR {
            return false;
        }
    }
}

// ---- Remote command execution helpers ----

/// Execute a command on the remote host via PTY and capture its output.
pub(super) fn execute_remote_command(master_fd: i32, command: &str) -> String {
    let mut cmd_bytes = command.as_bytes().to_vec();
    cmd_bytes.push(b'\r');
    unsafe {
        libc::write(
            master_fd,
            cmd_bytes.as_ptr() as *const libc::c_void,
            cmd_bytes.len(),
        );
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut output = Vec::new();
    let mut drain_buf = [0u8; 4096];
    let mut idle_count: u32 = 0;
    let mut timed_out = false;
    loop {
        if std::time::Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(master_fd, &mut rfds);
        }
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 100_000,
        };
        let sel = unsafe {
            libc::select(
                master_fd + 1,
                &mut rfds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if sel > 0 && unsafe { libc::FD_ISSET(master_fd, &rfds) } {
            let n = unsafe {
                libc::read(
                    master_fd,
                    drain_buf.as_mut_ptr() as *mut libc::c_void,
                    drain_buf.len(),
                )
            };
            if n > 0 {
                output.extend_from_slice(&drain_buf[..n as usize]);
                idle_count = 0;
            } else {
                break;
            }
        } else {
            idle_count += 1;
            // Only start counting idle after receiving first byte
            if !output.is_empty() && idle_count >= 3 {
                break;
            }
        }
    }

    // On timeout, cancel the remote command and drain remaining output
    // to restore the shell to a clean prompt state.
    if timed_out {
        unsafe {
            libc::write(master_fd, b"\x03".as_ptr() as *const libc::c_void, 1);
        }
        drain_pty(master_fd, Duration::from_millis(500));
    }

    let raw = String::from_utf8_lossy(&output).to_string();
    strip_remote_output(&raw, command)
}

/// Drain any remaining bytes from the PTY master fd for up to `timeout`.
fn drain_pty(master_fd: i32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    loop {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let mut rfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut rfds);
            libc::FD_SET(master_fd, &mut rfds);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let mut tv = libc::timeval {
            tv_sec: remaining.as_secs() as libc::time_t,
            tv_usec: remaining.subsec_micros() as libc::suseconds_t,
        };
        let sel = unsafe {
            libc::select(
                master_fd + 1,
                &mut rfds,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut tv,
            )
        };
        if sel > 0 && unsafe { libc::FD_ISSET(master_fd, &rfds) } {
            let n =
                unsafe { libc::read(master_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        } else {
            break;
        }
    }
}

/// Strip command echo and ANSI codes from remote command output.
fn strip_remote_output(raw: &str, command: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !((0x40..=0x7E).contains(&bytes[i])) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else if bytes[i] == b'\r' {
            i += 1;
        } else {
            clean.push(bytes[i] as char);
            i += 1;
        }
    }

    let mut lines: Vec<&str> = clean.lines().collect();
    let cmd_trimmed = command.trim();
    if !lines.is_empty() && lines[0].contains(cmd_trimmed) {
        lines.remove(0);
    }
    while let Some(last) = lines.last() {
        if last.is_empty() || last.contains('$') || last.contains('#') || last.contains('~') {
            lines.pop();
        } else {
            break;
        }
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    use nix::unistd::pipe;

    use crate::persistent::child::set_nonblocking;

    #[test]
    fn write_all_waiting_retries_eagain_until_reader_drains() {
        use std::io::Read;

        let (read_end, write_end) = pipe().expect("pipe");
        set_nonblocking(&write_end).expect("nonblocking write end");
        let write_fd = write_end.as_raw_fd();

        // Fill the pipe until write reports EAGAIN; the payload below can only
        // be delivered once the reader drains this backlog.
        let filler = [b'f'; 4096];
        let mut queued = 0usize;
        loop {
            let n = unsafe { libc::write(write_fd, filler.as_ptr().cast(), filler.len()) };
            if n > 0 {
                queued += n as usize;
                continue;
            }
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            assert_eq!(errno, libc::EAGAIN, "expected a full pipe");
            break;
        }

        let payload = b"--tail-payload--";
        let total = queued + payload.len();
        let reader = std::thread::spawn(move || {
            let mut file = std::fs::File::from(read_end);
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).expect("read pipe");
            bytes
        });

        let result = write_all_waiting(
            payload,
            |remaining| {
                let n =
                    unsafe { libc::write(write_fd, remaining.as_ptr().cast(), remaining.len()) };
                if n >= 0 {
                    Ok(n as usize)
                } else {
                    Err(std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO))
                }
            },
            || wait_fd_writable(write_fd, Duration::from_secs(2)),
        );
        assert_eq!(result, Ok(()), "write must wait for EAGAIN to clear");
        drop(write_end);

        let bytes = reader.join().expect("reader thread");
        assert_eq!(bytes.len(), total);
        assert_eq!(&bytes[queued..], payload);
    }
}
