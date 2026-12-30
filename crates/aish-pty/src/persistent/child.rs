use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::Duration;

use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::sys::signal::{kill, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{close, dup2, execvp, getuid, Pid};

use aish_core::AishError;

use crate::fd_util::close_inherited_fds_from;

/// Bash rc wrapper script embedded at compile time.
const BASH_RC_WRAPPER: &str = include_str!("../bash_rc_wrapper.sh");

// Interactive commands where Ctrl-C should be forwarded as character, not SIGINT.
const SESSION_COMMANDS: &[&str] = &["ssh", "telnet", "mosh", "nc", "netcat", "ftp", "sftp"];

// Commands that need a real terminal (PTY) for interactive use.
const INTERACTIVE_COMMANDS: &[&str] = &[
    "vim", "vi", "nano", "emacs", "ssh", "telnet", "mosh", "htop", "top", "btop", "iotop", "less",
    "more", "most", "man", "screen", "tmux", "mc", "ranger",
];

// ---- Child process ----

pub(super) fn child_main(
    slave_fd: RawFd,
    control_write_fd: RawFd,
    rcfile_path: &str,
    cwd: &str,
) -> ! {
    unsafe { libc::setsid() };
    unsafe { libc::ioctl(slave_fd, libc::TIOCSCTTY, 0) };

    let _ = dup2(slave_fd, libc::STDIN_FILENO);
    let _ = dup2(slave_fd, libc::STDOUT_FILENO);
    let _ = dup2(slave_fd, libc::STDERR_FILENO);

    if slave_fd > 2 {
        let _ = close(slave_fd);
    }

    // Set CWD.
    //
    // Env and cwd are applied with the raw libc calls, not
    // `std::env::set_var` / `set_current_dir`: both take process-wide locks
    // the forked child may have inherited in a held state (a thread of the
    // parent held them at fork time), and a child that then blocks on such a
    // lock never reaches `execve` — it hangs until something kills it.
    let cwd_c = std::ffi::CString::new(cwd).unwrap_or_default();
    // SAFETY: no threads exist in this child; `cwd_c` is NUL-terminated.
    unsafe { libc::chdir(cwd_c.as_ptr()) };

    // SAFETY: same single-threaded-child reasoning; both strings are
    // NUL-terminated literals. The key is `TERM`, the value the terminal type:
    // writing the value into the key slot would leave TERM unset and add a
    // junk variable named `xterm-256color`.
    unsafe {
        libc::setenv(c"TERM".as_ptr(), c"xterm-256color".as_ptr(), 1);
    }

    // dup2 control_write_fd to fd 3 if it's not already.
    if control_write_fd != 3 {
        let rc = dup2(control_write_fd, 3);
        if rc.is_err() {
            let msg = b"aish: dup2 control_write_fd to fd 3 failed\n";
            unsafe {
                libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len());
            }
            unsafe {
                libc::_exit(126);
            }
        }
        let _ = close(control_write_fd);
    }
    // SAFETY: single-threaded child; NUL-terminated literal key and value.
    unsafe {
        let key = c"AISH_CONTROL_FD";
        let value = c"3";
        libc::setenv(key.as_ptr(), value.as_ptr(), 1);
    }

    let c_shell = CString::new("/bin/bash").unwrap();
    let c_rcfile = CString::new(rcfile_path).unwrap();
    let c_interactive = CString::new("-i").unwrap();
    let c_rcfile_flag = CString::new("--rcfile").unwrap();

    let args = vec![c_shell.clone(), c_rcfile_flag, c_rcfile, c_interactive];

    // Defense-in-depth: close inherited parent fds (master, control_read, etc.)
    // above fd 3. CLOEXEC (set in start()) already closes them at exec time;
    // this loop is a backup in case a future fd is added without CLOEXEC.
    close_inherited_fds_from(4);

    let _ = execvp(&c_shell, &args);

    // execvp failed.
    unsafe {
        libc::_exit(127);
    }
}

// ---- Helpers ----

pub(super) fn set_nonblocking(fd: &OwnedFd) -> aish_core::Result<()> {
    let raw = fd.as_raw_fd();
    let flags = fcntl(raw, FcntlArg::F_GETFL)
        .map_err(|e| AishError::Pty(format!("fcntl F_GETFL failed: {e}")))?;
    let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(raw, FcntlArg::F_SETFL(flags))
        .map_err(|e| AishError::Pty(format!("fcntl F_SETFL O_NONBLOCK failed: {e}")))?;
    Ok(())
}

pub(super) fn sync_window_size(src_fd: RawFd, dst_fd: RawFd) -> nix::Result<()> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(src_fd, libc::TIOCGWINSZ, &mut ws) };
    if rc >= 0 {
        unsafe {
            libc::ioctl(dst_fd, libc::TIOCSWINSZ, &ws);
        }
    }
    Ok(())
}

pub(super) fn kill_pg(pid: Pid, sig: Signal) -> nix::Result<()> {
    kill(Pid::from_raw(-pid.as_raw()), sig)
}

/// Get the foreground process group currently attached to the PTY.
/// On the master fd this returns the foreground group of the PTY session
/// (e.g. a pager like `less` invoked by `nmcli -p`). Returns None if the
/// ioctl is unsupported or the PTY has no foreground group yet.
pub(super) fn pty_foreground_pgrp(master_fd: RawFd) -> Option<Pid> {
    let mut pgrp: libc::pid_t = 0;
    let rc = unsafe { libc::ioctl(master_fd, libc::TIOCGPGRP, &mut pgrp) };
    if rc == 0 && pgrp > 0 {
        Some(Pid::from_raw(pgrp))
    } else {
        None
    }
}

/// Forcefully cancel the foreground job of the PTY. Interactive pagers
/// (`less`/`more`/`man`) swallow SIGINT, so after the Ctrl+C byte is sent we
/// escalate to SIGTERM/SIGKILL against the foreground process group. The
/// bash process group (`child_pid`) is never killed directly: bash is the
/// long-lived session leader and must survive so the next command can run.
pub(super) fn force_cancel_pty_foreground(master_fd: RawFd, child_pid: Pid) {
    if let Some(fg) = pty_foreground_pgrp(master_fd) {
        if fg != child_pid {
            let _ = kill_pg(fg, Signal::SIGTERM);
            std::thread::sleep(Duration::from_millis(100));
            // Re-check the foreground group before escalating: SIGTERM usually
            // terminates the pager, after which bash reclaims the foreground
            // (group == child_pid) or starts a new job. Only send SIGKILL when
            // the same foreground group is still active, so we never signal a
            // recycled or unrelated PGID.
            if pty_foreground_pgrp(master_fd) == Some(fg) {
                let _ = kill_pg(fg, Signal::SIGKILL);
            }
        }
    }
}

pub(super) fn child_has_exited(pid: Pid) -> bool {
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => return true,
            Ok(WaitStatus::StillAlive) => return false,
            Ok(_) => return false,
            Err(nix::errno::Errno::ECHILD) => return true,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
}

pub(super) fn wait_for_child_exit(pid: Pid, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if child_has_exited(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child_has_exited(pid)
}

pub(super) fn reap_child(pid: Pid) {
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => return,
            Ok(WaitStatus::StillAlive) | Ok(_) => match waitpid(pid, None) {
                Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => return,
                Err(nix::errno::Errno::ECHILD) => return,
                Err(nix::errno::Errno::EINTR) => continue,
                _ => return,
            },
            Err(nix::errno::Errno::ECHILD) => return,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return,
        }
    }
}

/// Write the rc wrapper as a unique file under `base` (normally the system
/// temp dir). No subdirectory is created: a shared `aish-rc` dir breaks when the
/// first creator (often root via `sudo aish`) owns it and later users cannot write.
fn write_rcfile_temp_in(base: &std::path::Path) -> aish_core::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let path = base.join(format!("aish-rc-{}-{}.sh", getuid(), uuid::Uuid::new_v4()));
    // Create with 0600 atomically so the file is never briefly world-readable.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| AishError::Pty(format!("failed to write rcfile temp: {e}")))?;
    f.write_all(BASH_RC_WRAPPER.as_bytes())
        .map_err(|e| AishError::Pty(format!("failed to write rcfile temp: {e}")))?;
    Ok(path)
}

/// Write the rc wrapper script to a temp file and return the path.
pub(super) fn write_rcfile_temp() -> aish_core::Result<std::path::PathBuf> {
    write_rcfile_temp_in(&std::env::temp_dir())
}

/// Simple shell quoting for embedding a command in a bash assignment.
pub fn shell_quote_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Pager-related environment variables neutralized for backend (tool/AI)
/// command execution. Commands such as `systemctl status`, `git log`, or
/// `man` launch an interactive pager (`less`) when their stdout is a TTY —
/// and the persistent PTY always is one — blocking until a key is pressed.
/// Forcing these to `cat` streams the output straight through without ever
/// blocking.
const BACKEND_PAGER_VARS: &[&str] = &["PAGER", "SYSTEMD_PAGER", "GIT_PAGER"];

/// Build `(prefix, suffix)` shell snippets that temporarily force the
/// variables in [`BACKEND_PAGER_VARS`] to `cat` while a backend command
/// runs, then restore their original values.
///
/// The prefix is prepended to the backend setup line, and the suffix is sent
/// separately after the sourced command finishes. The user command itself is
/// read from a private source file, so its syntax (including `&` and heredocs)
/// cannot be altered by either snippet. Both execute in the current shell, so
/// `cd` and other state changes persist. The separate restore line also lets
/// Bash recover pager variables after cancellation.
///
/// `${VAR-__AISH_UNSET__}` yields the `__AISH_UNSET__` sentinel when `VAR`
/// is unset, otherwise its current value (possibly empty), so the original
/// unset-vs-empty state is preserved exactly.
pub(super) fn backend_pager_override() -> (String, String) {
    let mut save = String::new();
    let mut export = String::new();
    let mut restore = String::new();
    let mut unsets = String::new();
    for (i, var) in BACKEND_PAGER_VARS.iter().enumerate() {
        save.push_str(&format!(" __AISH_PV{i}=${{{var}-__AISH_UNSET__}};"));
        export.push_str(&format!(" export {var}=cat;"));
        restore.push_str(&format!(
            " if [ \"$__AISH_PV{i}\" = __AISH_UNSET__ ]; then unset {var}; else export {var}=\"$__AISH_PV{i}\"; fi;"
        ));
        unsets.push_str(&format!(" __AISH_PV{i}"));
    }
    // Each side is one self-contained line (no leading/trailing separator):
    // the caller owns the newlines between prefix, command and suffix.
    let prefix = format!("{save}{export}");
    let suffix = format!("{restore} unset{unsets};");
    (prefix, suffix)
}

/// Check if a command needs a full interactive terminal.
pub fn is_interactive_command(command: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or("");
    let basename = first.rsplit('/').next().unwrap_or(first);
    if INTERACTIVE_COMMANDS.contains(&basename) {
        return true;
    }
    // sudo/su with interactive flags.
    if basename == "sudo" || basename == "su" {
        let lower = command.to_lowercase();
        if lower.contains("-i") || lower.contains("-s") || lower.contains("bash") {
            return true;
        }
    }
    false
}

/// Check if a command is an interactive session command (ssh/telnet etc.)
pub(super) fn is_session_command(command: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or("");
    let basename = first.rsplit('/').next().unwrap_or(first);
    SESSION_COMMANDS.contains(&basename)
}

#[cfg(test)]
mod tests;
