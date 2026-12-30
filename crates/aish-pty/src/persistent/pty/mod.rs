#[path = "../../aish_completion.rs"]
mod aish_completion;
mod interactive;
mod interactive_response;
mod io;

use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::pty::openpty;
use nix::sys::signal::{kill, Signal};
use nix::sys::termios::{tcgetattr, tcsetattr, SetArg};
use nix::unistd::{fork, pipe, ForkResult, Pid};

use aish_core::AishError;
use tracing::debug;

use crate::command_state::CommandState;
use crate::control::{decode_control_chunk, BackendControlEvent};
use crate::fd_util::set_cloexec;
use crate::types::{CancelToken, CommandSource};

use self::io::{wait_fd_writable, write_all_waiting};
use super::child::{
    backend_pager_override, child_main, force_cancel_pty_foreground, kill_pg, pty_foreground_pgrp,
    reap_child, set_nonblocking, shell_quote_escape, sync_window_size, wait_for_child_exit,
    write_rcfile_temp,
};
use super::ssh_output::{
    clean_pty_output, command_has_unclosed_heredoc, looks_like_continuation_prompt,
};
use super::terminal::{follow_terminal_resize, write_stdout_all};

/// True while [`PersistentPty::execute_command`] owns stdin. The AI-stream
/// ESC watcher (shell layer) checks this and stops polling stdin, so key
/// presses during a backend command reach the PTY exec loop's own select —
/// Ctrl+O opens the live-output panel instead of being swallowed by the
/// watcher (which would silently no-op: expand history is only populated
/// at ToolExecutionEnd, after the command finishes).
static PTY_EXEC_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether a PersistentPty backend command currently owns stdin.
pub fn pty_exec_active() -> bool {
    PTY_EXEC_ACTIVE.load(Ordering::Acquire)
}

/// How long a cancelled backend command may take to report its terminal
/// prompt before the PTY returns control to the caller.
const CANCEL_PROMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Persistent PTY session managing a single long-lived bash process.
pub struct PersistentPty {
    master_fd: RawFd,
    control_fd: RawFd,
    child_pid: Pid,
    command_state: CommandState,
    control_buffer: String,
    #[allow(clippy::type_complexity)]
    output_callback: Option<Arc<dyn Fn(&[u8]) + Send + Sync>>,
    rows: u16,
    cols: u16,
    running: AtomicBool,
    /// Next backend command sequence number (decreasing negatives).
    next_backend_seq: i32,
    /// Shared output buffer for execute_command mode.
    exec_buffer: Arc<Mutex<Vec<u8>>>,
    /// Whether we are in exec mode (buffer output instead of forwarding).
    exec_mode: Arc<AtomicBool>,
    /// Monotonic id for tab-completion requests.
    next_completion_request_id: AtomicU64,
    /// Pager-restore line queued by `send_command`, flushed by
    /// `execute_command` after the command's terminal state (issue #541
    /// review: never queue it in the tty input queue behind the command).
    pending_pager_restore: Option<String>,
    /// Private source file and cancellation marker for the active backend command.
    /// Kept until the command and its deferred pager restore have completed.
    pending_backend_command_files: Option<BackendCommandFiles>,
    /// Forward window-size changes to the child PTY while a command runs
    /// (driven by `terminal_resize_mode`). Enabled by default; see
    /// `follow_terminal_resize` for why it matters to TUIs.
    follow_resize: bool,
}

struct BackendCommandFiles {
    script: std::path::PathBuf,
    cancel_marker: std::path::PathBuf,
}

impl BackendCommandFiles {
    fn create(command: &str) -> aish_core::Result<Self> {
        let id = uuid::Uuid::new_v4();
        let script = std::env::temp_dir().join(format!("aish-command-{id}.sh"));
        let cancel_marker = std::env::temp_dir().join(format!("aish-command-{id}.cancel"));
        let mut source = command.as_bytes().to_vec();
        if !source.ends_with(b"\n") {
            source.push(b'\n');
        }

        write_private_command_file(&script, &source)?;
        if let Err(err) = write_private_command_file(&cancel_marker, b"") {
            let _ = std::fs::remove_file(&script);
            return Err(err);
        }

        Ok(Self {
            script,
            cancel_marker,
        })
    }

    fn request_cancel(&self) -> std::io::Result<()> {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.cancel_marker)?
            .write_all(b"cancel")
    }
}

impl Drop for BackendCommandFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.script);
        let _ = std::fs::remove_file(&self.cancel_marker);
    }
}

fn write_private_command_file(path: &std::path::Path, contents: &[u8]) -> aish_core::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| AishError::Pty(format!("failed to create backend command file: {err}")))?;
    if let Err(err) = file.write_all(contents) {
        let _ = std::fs::remove_file(path);
        return Err(AishError::Pty(format!(
            "failed to write backend command file: {err}"
        )));
    }
    Ok(())
}

impl PersistentPty {
    /// Start a new persistent bash session.
    pub fn start(cwd: &str, rows: u16, cols: u16) -> aish_core::Result<Self> {
        // Write rcfile to a temp file (bash --rcfile needs a real file path).
        let rcfile_path = write_rcfile_temp()?;

        // Create control pipe.
        let (control_read, control_write) =
            pipe().map_err(|e| AishError::Pty(format!("failed to create control pipe: {e}")))?;

        // Create PTY.
        let pty_result =
            openpty(None, None).map_err(|e| AishError::Pty(format!("failed to openpty: {e}")))?;
        let master_fd = pty_result.master;
        let slave_fd = pty_result.slave;

        // Set master non-blocking.
        set_nonblocking(&master_fd)?;
        set_cloexec(&master_fd)?;

        // Set control pipe read end non-blocking.
        set_nonblocking(&control_read)?;
        set_cloexec(&control_read)?;

        // Sync terminal size.
        let stdin_fd = libc::STDIN_FILENO;
        let _ = sync_window_size(stdin_fd, master_fd.as_raw_fd());

        // Get raw fds for child.
        let slave_raw = slave_fd.as_raw_fd();
        let control_write_raw = control_write.as_raw_fd();
        let rcfile_path_clone = rcfile_path.to_string_lossy().to_string();

        // Fork.
        let child_pid =
            match unsafe { fork() }.map_err(|e| AishError::Pty(format!("fork failed: {e}")))? {
                ForkResult::Parent { child } => {
                    drop(slave_fd);
                    drop(control_write);
                    child
                }
                ForkResult::Child => {
                    child_main(slave_raw, control_write_raw, &rcfile_path_clone, cwd);
                }
            };

        debug!(pid = %child_pid, "persistent bash started");

        // Convert to raw fds.
        let master_raw = master_fd.into_raw_fd();
        let control_raw = control_read.into_raw_fd();

        // NOTE: Don't delete rcfile here -- there's a race condition where bash
        // may not have opened it yet. Delete after session_ready is received.

        let mut pty = Self {
            master_fd: master_raw,
            control_fd: control_raw,
            child_pid,
            command_state: CommandState::new(),
            control_buffer: String::with_capacity(1024),
            output_callback: None,
            rows,
            cols,
            running: AtomicBool::new(true),
            next_backend_seq: -1,
            exec_buffer: Arc::new(Mutex::new(Vec::new())),
            exec_mode: Arc::new(AtomicBool::new(false)),
            next_completion_request_id: AtomicU64::new(0),
            pending_pager_restore: None,
            pending_backend_command_files: None,
            follow_resize: true,
        };

        // Wait for session_ready event.  Also returns whether the
        // initial PromptReady was seen in the same control-pipe read
        // (common case: both arrive together).
        //
        // This is a startup budget, not a command timeout: interactive bash
        // sources the user's rc files before emitting session_ready, and a
        // loaded CI runner (or a slow $HOME) can easily take more than a few
        // seconds.  Keep a generous bound so a slow host does not look like a
        // broken shell.
        let saw_prompt = pty.wait_for_session_ready(Duration::from_secs(30))?;

        // Consume the initial PromptReady if it wasn't already seen
        // during session_ready.  Use a short timeout — bash emits it
        // very quickly after SessionReady.
        if !saw_prompt {
            pty.wait_for_initial_prompt_ready(Duration::from_millis(500));
        }
        pty.drain_master_to_stdout();

        // Now safe to clean up rcfile -- bash has loaded it.
        let _ = std::fs::remove_file(&rcfile_path);

        Ok(pty)
    }

    /// Send a command to bash (no waiting for completion).
    pub fn send_command(&mut self, command: &str, seq: Option<i32>) -> aish_core::Result<()> {
        self.send_command_with_options(command, seq, true, true)
    }

    /// Send a backend command, optionally tracing nested functions and enabling
    /// PTY echo. Small internal completion queries do not need either behavior.
    pub(crate) fn send_command_with_options(
        &mut self,
        command: &str,
        seq: Option<i32>,
        trace_nested_functions: bool,
        enable_echo: bool,
    ) -> aish_core::Result<()> {
        let source = if seq.is_some() {
            CommandSource::Backend
        } else {
            CommandSource::User
        };
        let backend_command_files = seq
            .map(|_| BackendCommandFiles::create(command))
            .transpose()?;
        self.command_state.register_command(command, source, seq);

        // Prepend Ctrl-U (NAK) to clear stale input in the PTY line
        // discipline canonical buffer.  Keystrokes forwarded from the
        // interactive forwarding loop may linger there and corrupt the
        // next command.
        let mut payload = b"\x15".to_vec();
        let is_backend = seq.is_some();
        if is_backend {
            // Backend commands capture output programmatically, so never let
            // them block on an interactive pager (e.g. `systemctl status` or
            // `git log` invoking `less`). Temporarily force the pager env to
            // `cat` while the command runs, restoring the originals
            // afterward.
            //
            // Keep setup and source invocation on one interactive line so a
            // user's PROMPT_COMMAND runs once for this backend command. The
            // source file executes at the persistent shell's top level, which
            // preserves Bash state such as declarations and positional params.
            let (pg_prefix, pg_suffix) = backend_pager_override();
            if let Some(s) = seq {
                let files = backend_command_files
                    .expect("backend command files created for a sequenced command");
                let script_path = shell_quote_escape(&files.script.display().to_string());
                let cancel_path = shell_quote_escape(&files.cancel_marker.display().to_string());
                let mut prefix = pg_prefix;
                if !prefix.is_empty() && !prefix.ends_with(';') {
                    prefix.push(';');
                }
                let trace_nested_functions = usize::from(trace_nested_functions);
                let enable_echo = usize::from(enable_echo);
                payload.extend_from_slice(
                    format!(
                        " __AISH_ACTIVE_COMMAND_SEQ={s}; __AISH_ACTIVE_COMMAND_TEXT=$(< {script_path}); __AISH_CANCEL_MARKER={cancel_path}; __AISH_BACKEND_SETUP=1; __AISH_BACKEND_TRACE_FUNCTIONS={trace_nested_functions}; __AISH_BACKEND_ENABLE_ECHO={enable_echo}; {prefix} __AISH_BACKEND_SETUP=0; __aish_begin_backend_command; builtin source {script_path}; __aish_finish_backend_command $?\n"
                    )
                    .as_bytes(),
                );
                self.pending_backend_command_files = Some(files);
            } else {
                payload.extend_from_slice(pg_prefix.as_bytes());
                payload.extend_from_slice(command.as_bytes());
                payload.push(b'\n');
            }
            // Hold the restore for execute_command to write after the
            // command's terminal state.
            self.pending_pager_restore = Some(pg_suffix);
        } else {
            payload.extend_from_slice(command.as_bytes());
            payload.push(b'\n');
            return self.write_master(&payload);
        }

        let result = self.write_master(&payload);
        if result.is_err() {
            self.pending_backend_command_files.take();
            self.pending_pager_restore = None;
        }
        result
    }

    /// Write the deferred pager-restore line (queued by [`Self::send_command`])
    /// and wait briefly for its null-seq prompt_ready so neither the restore
    /// echo nor its control event leaks into the next command.
    pub(crate) fn flush_pending_pager_restore(&mut self) {
        let command_files = self.pending_backend_command_files.take();
        let Some(suffix) = self.pending_pager_restore.take() else {
            drop(command_files);
            return;
        };
        // Mark the internal restore line as backend setup so the DEBUG trap
        // neither re-enables tty echo nor emits a command_started event for
        // it. Keep a leading space so HISTCONTROL=ignorespace skips it.
        let mut line = b"\x15 __AISH_BACKEND_SETUP=1; ".to_vec();
        line.extend_from_slice(suffix.as_bytes());
        line.extend_from_slice(b" __AISH_BACKEND_SETUP=0;\n");
        if self.write_master(&line).is_err() {
            return;
        }
        // The restore line triggers one prompt_ready with command_seq null.
        // Drain it so the next execute_command does not see a stale event.
        let _ = self.wait_for_null_seq_prompt(Duration::from_millis(500));
        drop(command_files);
    }

    /// Run one line with no backend pager wrapper and return its exit code.
    ///
    /// `execute_command` writes a pager prefix before the caller's script, so
    /// it cannot observe the previous `$?`. This path is the one that can.
    pub fn run_unwrapped_line(&mut self, line: &str) -> aish_core::Result<i32> {
        let mut payload = b"\x15".to_vec();
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
        self.write_master(&payload)?;
        self.wait_for_null_seq_prompt(Duration::from_secs(8))
            .ok_or(aish_core::AishError::Timeout)
    }

    /// Wait until a prompt event with no command seq arrives.
    ///
    /// A seq-marked prompt is not this line's result, so the wait continues.
    fn wait_for_null_seq_prompt(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let mut tmp = [0u8; 4096];
            let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
            unsafe {
                libc::FD_ZERO(&mut fds);
                libc::FD_SET(self.control_fd, &mut fds);
                libc::FD_SET(self.master_fd, &mut fds);
            }
            let max_fd = self.control_fd.max(self.master_fd) + 1;
            let mut tv = libc::timeval {
                tv_sec: 0,
                tv_usec: 50_000,
            };
            let sel = unsafe {
                libc::select(
                    max_fd,
                    &mut fds,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if sel <= 0 {
                continue;
            }
            if unsafe { libc::FD_ISSET(self.master_fd, &fds) } {
                let _ = unsafe {
                    libc::read(
                        self.master_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                };
            }
            if unsafe { libc::FD_ISSET(self.control_fd, &fds) } {
                let n = unsafe {
                    libc::read(
                        self.control_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                };
                if n > 0 {
                    let events = decode_control_chunk(&mut self.control_buffer, &tmp[..n as usize]);
                    for event in &events {
                        if let BackendControlEvent::PromptReady {
                            command_seq,
                            exit_code,
                            ..
                        } = event
                        {
                            if command_seq.is_none() {
                                return Some(*exit_code);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Consume control events already queued when cancellation is requested.
    /// If the backend command's completion is waiting in the pipe, prefer that
    /// result to sending an interrupt that could land on the next prompt.
    fn drain_ready_command_completion(
        &mut self,
        seq: i32,
        result_exit_code: &mut i32,
        result_cwd: &mut String,
    ) -> bool {
        if self.control_fd < 0 || self.control_fd as usize >= libc::FD_SETSIZE {
            return false;
        }
        loop {
            let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
            unsafe {
                libc::FD_ZERO(&mut fds);
                libc::FD_SET(self.control_fd, &mut fds);
            }
            let mut tv = libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            };
            let ready = unsafe {
                libc::select(
                    self.control_fd + 1,
                    &mut fds,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if ready <= 0 || !unsafe { libc::FD_ISSET(self.control_fd, &fds) } {
                return false;
            }

            let mut tmp = [0u8; 4096];
            let read = unsafe {
                libc::read(
                    self.control_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            };
            if read <= 0 {
                return false;
            }
            let events = decode_control_chunk(&mut self.control_buffer, &tmp[..read as usize]);
            for event in &events {
                if let BackendControlEvent::ShellExiting { .. } = event {
                    self.running.store(false, Ordering::SeqCst);
                }
                if let BackendControlEvent::PromptReady { cwd, .. } = event {
                    *result_cwd = cwd.clone();
                }
                if let Some(result) = self.command_state.handle_event(event) {
                    if result.command_seq == Some(seq) {
                        *result_exit_code = result.exit_code;
                        return true;
                    }
                }
            }
        }
    }

    /// Wait for the cancelled command's own seq-marked prompt_ready while
    /// continuing to drain PTY output and control events.
    ///
    /// Cancellation used to return as soon as the interrupt was sent and the
    /// foreground group was killed. If bash had not finished unwinding the
    /// aborted source (or running its PROMPT_COMMAND), the next command was
    /// injected while tty echo was still enabled, leaking the internal
    /// backend wrapper into the next tool result and shifting prompt events.
    fn wait_for_cancelled_prompt(
        &mut self,
        seq: i32,
        timeout: Duration,
        result_cwd: &mut String,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let wait = remaining.min(Duration::from_millis(100));
            let mut fds: libc::fd_set = unsafe { std::mem::zeroed() };
            unsafe {
                libc::FD_ZERO(&mut fds);
                libc::FD_SET(self.master_fd, &mut fds);
                libc::FD_SET(self.control_fd, &mut fds);
            }
            let max_fd = self.master_fd.max(self.control_fd) + 1;
            let mut tv = libc::timeval {
                tv_sec: wait.as_secs() as libc::c_long,
                tv_usec: wait.subsec_micros() as libc::c_long,
            };
            let select_result = unsafe {
                libc::select(
                    max_fd,
                    &mut fds,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };
            if select_result < 0 {
                let errno = unsafe { *libc::__errno_location() };
                if errno == libc::EINTR {
                    continue;
                }
                return false;
            }
            if select_result == 0 {
                continue;
            }

            if unsafe { libc::FD_ISSET(self.master_fd, &fds) } {
                let mut tmp = [0u8; 8192];
                let n = unsafe {
                    libc::read(
                        self.master_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                };
                match n {
                    n if n > 0 && self.exec_mode.load(Ordering::SeqCst) => {
                        self.exec_buffer
                            .lock()
                            .unwrap()
                            .extend_from_slice(&tmp[..n as usize]);
                    }
                    0 => {
                        self.running.store(false, Ordering::SeqCst);
                        return false;
                    }
                    _ => {}
                }
            }

            if unsafe { libc::FD_ISSET(self.control_fd, &fds) } {
                let mut tmp = [0u8; 4096];
                let n = unsafe {
                    libc::read(
                        self.control_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                };
                match n {
                    n if n > 0 => {
                        let events =
                            decode_control_chunk(&mut self.control_buffer, &tmp[..n as usize]);
                        for event in &events {
                            if let BackendControlEvent::ShellExiting { .. } = event {
                                self.running.store(false, Ordering::SeqCst);
                            }
                            if let BackendControlEvent::PromptReady { cwd, .. } = event {
                                *result_cwd = cwd.clone();
                            }
                            if let Some(result) = self.command_state.handle_event(event) {
                                if result.command_seq == Some(seq) {
                                    return true;
                                }
                            }
                        }
                    }
                    0 => {
                        self.running.store(false, Ordering::SeqCst);
                        return false;
                    }
                    _ => {}
                }
            }
        }
        false
    }

    /// Interrupt the foreground job and make Bash unwind the active sourced
    /// command. The private marker lets the INT handler distinguish this signal
    /// from an ordinary SIGINT and preserve the user's handler for normal use.
    fn interrupt_current_command(&mut self) {
        if let Some(files) = &self.pending_backend_command_files {
            if let Err(err) = files.request_cancel() {
                debug!(%err, "failed to write backend cancellation marker");
            }
        }

        match pty_foreground_pgrp(self.master_fd) {
            Some(fg) if fg == self.child_pid => {
                // Bash and the foreground job share a group (job control is
                // disabled, or a shell builtin is running). ETX delivers one
                // SIGINT to that group; the marker-aware handler keeps Bash
                // alive and returns from the source file.
                let _ = self.write_master(b"\x03");
            }
            Some(fg) => {
                // Keep the shell's SIGINT separate from a foreground child so
                // each receives exactly one interrupt.
                let _ = kill(self.child_pid, Signal::SIGINT);
                let _ = self.write_master(b"\x03");
                debug!(foreground_pgrp = fg.as_raw(), "interrupted backend command");
            }
            None => {
                let _ = kill(self.child_pid, Signal::SIGINT);
                let _ = self.write_master(b"\x03");
            }
        }
    }

    /// Execute a command and wait for completion with timeout.
    /// Returns cleaned output and exit code.
    /// When `cancel_token` is provided, the caller can request
    /// cancellation; on cancel the method sends SIGINT and returns
    /// exit code -1.
    pub fn execute_command(
        &mut self,
        command: &str,
        timeout: Duration,
        cancel_token: Option<&CancelToken>,
        display_output: bool,
    ) -> aish_core::Result<(String, i32, String)> {
        let incomplete_heredoc = command_has_unclosed_heredoc(command);
        let seq = self.allocate_backend_seq();

        // Claim stdin for the duration of the exec loop so the shell's
        // ESC watcher stops polling it (see PTY_EXEC_ACTIVE).
        PTY_EXEC_ACTIVE.store(true, Ordering::Release);

        // Enter exec mode: buffer output.
        self.exec_buffer.lock().unwrap().clear();
        self.exec_mode.store(true, Ordering::SeqCst);

        if let Err(err) = self.send_command(command, Some(seq)) {
            // Release exec state before propagating (issue #541 review):
            // PTY_EXEC_ACTIVE gates the ESC watcher's stdin polling; a leak
            // here would leave stdin dead until another execution path
            // clears it.
            self.exec_mode.store(false, Ordering::SeqCst);
            PTY_EXEC_ACTIVE.store(false, Ordering::Release);
            return Err(err);
        }

        // Save and set terminal to non-canonical mode so we can read
        // individual bytes (Ctrl+Z = 0x1a, Ctrl+C = 0x03) without the
        // terminal driver intercepting them.
        let stdin_fd = libc::STDIN_FILENO;
        let stdin_borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(stdin_fd) };
        let saved_termios = tcgetattr(stdin_borrowed).ok();
        let pty_raw_termios = saved_termios.as_ref().map(|saved| {
            let mut raw = saved.clone();
            use nix::sys::termios::{ControlFlags, InputFlags, LocalFlags};
            raw.local_flags &= !(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG);
            raw.input_flags &= !InputFlags::ISTRIP;
            raw.control_flags &= !ControlFlags::CSIZE;
            raw.control_flags |= ControlFlags::CS8;
            raw.control_chars[libc::VMIN] = 1;
            raw.control_chars[libc::VTIME] = 0;
            // Keep LF→CRLF translation on the real terminal: write_stdout_all
            // writes child output as bare `\n` (normalize_crlf) and relies on
            // that single translation, exactly like a directly attached child.
            if display_output {
                raw.output_flags |=
                    nix::sys::termios::OutputFlags::OPOST | nix::sys::termios::OutputFlags::ONLCR;
            }
            let _ = tcsetattr(stdin_borrowed, SetArg::TCSANOW, &raw);
            raw
        });

        let deadline = std::time::Instant::now() + timeout;
        let mut result_exit_code: i32 = -1;
        let mut result_cwd = String::new();
        let mut cancelled = false;
        // True only when the loop exited via our seq-marked terminal event.
        // Distinguishes "command finished right at the deadline" from
        // "deadline expired with the command still running" below.
        let mut command_finished = false;
        // Forward terminal resizes to the PTY while the command runs (same
        // reason as in send_command_interactive: TUIs must not draw for a stale
        // geometry). Only meaningful when the output reaches a real terminal.
        // Seeded empty so the first poll pushes the terminal's current size to
        // the PTY unconditionally: the pre-command sync in the shell races with a
        // resize, and callers that never pre-sync (the bash tool's
        // execute_command) would otherwise start with a stale geometry.
        let mut last_terminal_size: Option<(u16, u16)> = None;
        let mut next_resize_check = Instant::now();
        // Drops terminal reports that leak into stdin while the command is not a
        // full-screen program (see term_stream).
        let mut stream_filter = crate::term_stream::TerminalStreamFilter::new();
        // Select-based I/O loop.
        'select_loop: while std::time::Instant::now() < deadline {
            // Check external cancellation.
            if let Some(ref ct) = cancel_token {
                if ct.is_cancelled() {
                    if self.drain_ready_command_completion(
                        seq,
                        &mut result_exit_code,
                        &mut result_cwd,
                    ) {
                        command_finished = true;
                        break;
                    }
                    self.interrupt_current_command();
                    cancelled = true;
                    break;
                }
            }

            if display_output && self.follow_resize && Instant::now() >= next_resize_check {
                next_resize_check = Instant::now() + Duration::from_millis(100);
                follow_terminal_resize(self.master_fd, &mut last_terminal_size);
            }

            // A prefix held for a possible terminal report must not withhold
            // genuine input from the child for longer than the hold bound.
            let released = stream_filter.release_expired(crate::term_stream::HELD_PREFIX_MAX_HOLD);
            if !released.is_empty() {
                let _ = self.write_master(&released);
            }

            let mut read_fds: libc::fd_set = unsafe { std::mem::zeroed() };
            unsafe {
                libc::FD_ZERO(&mut read_fds);
                libc::FD_SET(stdin_fd, &mut read_fds);
                libc::FD_SET(self.master_fd, &mut read_fds);
                libc::FD_SET(self.control_fd, &mut read_fds);
            }
            let max_fd = self.master_fd.max(self.control_fd).max(stdin_fd) + 1;

            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let mut tv = libc::timeval {
                tv_sec: remaining.as_secs().min(1) as libc::c_long,
                tv_usec: (remaining.subsec_micros() % 1_000_000) as libc::c_long,
            };

            let sel = unsafe {
                libc::select(
                    max_fd,
                    &mut read_fds,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut tv,
                )
            };

            if sel < 0 {
                let errno = unsafe { *libc::__errno_location() };
                if errno == libc::EINTR {
                    continue;
                }
                break;
            }

            if sel == 0 {
                continue;
            }

            // Read stdin -> forward to master.
            if unsafe { libc::FD_ISSET(stdin_fd, &read_fds) } {
                let mut tmp = [0u8; 64];
                match unsafe {
                    libc::read(stdin_fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                } {
                    n if n > 0 => {
                        let data = &tmp[..n as usize];
                        if data.contains(&0x03) {
                            // Ctrl+C: forward the byte to the PTY so the
                            // terminal driver delivers SIGINT to the
                            // *foreground* process group (the pager's group).
                            // Also interrupt bash's group: after a child in a
                            // compound command receives SIGINT, bash can
                            // otherwise continue with later `;`-separated
                            // commands before the cancellation cleanup runs.
                            self.interrupt_current_command();
                            if let Some(ref ct) = cancel_token {
                                // Mark as user interrupt so bash can abort the
                                // LLM session — raw-mode Ctrl+C is 0x03, not SIGINT.
                                ct.cancel_as_user_interrupt();
                            }
                            cancelled = true;
                            break 'select_loop;
                        } else if data.contains(&0x0f) {
                            // Ctrl+O: invoke the live output viewer (blocks until closed).
                            // Restore terminal from PTY raw mode so the panel can use it.
                            // TCSANOW: must switch immediately so invoke() gets a usable terminal.
                            if let Some(ref saved) = saved_termios {
                                let _ = tcsetattr(stdin_borrowed, SetArg::TCSANOW, saved);
                            }
                            let buf = self.exec_buffer.lock().unwrap().clone();
                            crate::ctrl_o::invoke(&buf);
                            if let Some(ref raw) = pty_raw_termios {
                                let _ = tcsetattr(stdin_borrowed, SetArg::TCSADRAIN, raw);
                            }
                        } else {
                            // Forward everything else (including Ctrl+Z = 0x1a)
                            // to the PTY so bash handles it natively, minus
                            // terminal reports that leaked back from the real
                            // terminal (see term_stream).
                            let forward = stream_filter.filter(data);
                            if !forward.is_empty() {
                                let _ = self.write_master(&forward);
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Read master -> exec buffer.
            if unsafe { libc::FD_ISSET(self.master_fd, &read_fds) } {
                let mut tmp = [0u8; 8192];
                match unsafe {
                    libc::read(
                        self.master_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                } {
                    n if n > 0 && self.exec_mode.load(Ordering::SeqCst) => {
                        stream_filter.observe_child_output(&tmp[..n as usize]);
                        if display_output {
                            write_stdout_all(&tmp[..n as usize]);
                        }
                        self.exec_buffer
                            .lock()
                            .unwrap()
                            .extend_from_slice(&tmp[..n as usize]);
                    }
                    n if n > 0 => {}
                    0 => {
                        self.running.store(false, Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }

            // Read control pipe for events.
            if unsafe { libc::FD_ISSET(self.control_fd, &read_fds) } {
                let mut tmp = [0u8; 4096];
                match unsafe {
                    libc::read(
                        self.control_fd,
                        tmp.as_mut_ptr() as *mut libc::c_void,
                        tmp.len(),
                    )
                } {
                    n if n > 0 => {
                        let events =
                            decode_control_chunk(&mut self.control_buffer, &tmp[..n as usize]);
                        for event in &events {
                            if let BackendControlEvent::ShellExiting { .. } = event {
                                self.running.store(false, Ordering::SeqCst);
                            }
                            if let BackendControlEvent::PromptReady { cwd, .. } = event {
                                result_cwd = cwd.clone();
                            }
                            if let Some(r) = self.command_state.handle_event(event) {
                                // Only an event carrying our seq terminates
                                // wait. The setup and sourced command share
                                // one interactive line; the deferred pager
                                // restore completes separately with a null
                                // sequence and must not replace this result.
                                if r.command_seq == Some(seq) {
                                    result_exit_code = r.exit_code;
                                    command_finished = true;
                                    break 'select_loop;
                                }
                            }
                        }
                    }
                    0 => {
                        self.running.store(false, Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }
        }

        // A held-back report prefix never completed; drop it rather than feeding
        // it to bash as if the user had typed it.
        if !stream_filter.flush().is_empty() {
            debug!("execute_command: discarded incomplete terminal report from stdin");
        }

        // Deadline expiry with the command still running (issue #541 review):
        // the loop exits without setting `cancelled`, so without this the
        // foreground process keeps owning the PTY and later flushes or
        // payloads would reach its stdin. Treat it like a user cancel:
        // interrupt the foreground process, then run the same cleanup path.
        if !cancelled && !command_finished && std::time::Instant::now() >= deadline {
            self.interrupt_current_command();
            // Cancel the caller's token too (issue #541: "超时或取消后应
            // 说明命令未完成"): the Bash tool races its own timer against
            // this deadline, so a non-cancelled token here would report the
            // timeout as an ordinary failure instead of a timeout.
            if let Some(ref ct) = cancel_token {
                ct.cancel();
            }
            cancelled = true;
        }

        // Recover the shell from a stuck PS2 continuation prompt (unclosed
        // heredoc or quote). Timeout or cancel can otherwise leave bash
        // reading continuation lines, swallowing every subsequent command
        // (issue #541). Detect the `> ` tail in freshly captured output and
        // send Ctrl+C until the continuation prompt disappears; bounded
        // attempts.
        let stuck_ps2 = {
            let buf = self.exec_buffer.lock().unwrap();
            looks_like_continuation_prompt(&buf)
        };
        if stuck_ps2 {
            debug!("execute_command: PS2 continuation detected, sending Ctrl+C");
            for _ in 0..3 {
                unsafe {
                    libc::write(self.master_fd, b"\x03".as_ptr() as *const libc::c_void, 1);
                }
                std::thread::sleep(Duration::from_millis(80));
                self.drain_master_to_exec_buffer();
                let still_stuck = {
                    let buf = self.exec_buffer.lock().unwrap();
                    looks_like_continuation_prompt(&buf)
                };
                if !still_stuck {
                    break;
                }
            }
            self.drain_master_to_exec_buffer();
        }

        // If cancelled, forcefully terminate any foreground job that survived
        // the Ctrl+C byte. Interactive pagers (e.g. `less` invoked by
        // `nmcli -p`) swallow SIGINT and keep owning the PTY foreground,
        // which would leave bash stuck and pollute subsequent commands. We
        // escalate to SIGTERM/SIGKILL against the *foreground* process group
        // (the pager's group), never against bash's own group, so the
        // long-lived session survives for the next command.
        if cancelled {
            force_cancel_pty_foreground(self.master_fd, self.child_pid);
            // Wait (bounded) for bash to reclaim the PTY foreground before
            // anything writes to it again (issue #541 review): a fixed delay
            // did not establish that the killed pager exited, so the restore
            // line could still reach a dying stdin reader. Recovery is
            // confirmed when the foreground group is bash's own or the
            // ioctl reports none.
            let recover_deadline = std::time::Instant::now() + Duration::from_millis(1000);
            loop {
                let fg = pty_foreground_pgrp(self.master_fd);
                if fg.is_none() || fg == Some(self.child_pid) {
                    break;
                }
                if std::time::Instant::now() >= recover_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Do not return until the cancelled command's own prompt_ready
            // has been observed (bounded). The wait loop also drains PTY
            // output while bash unwinds; otherwise the next command can be
            // injected while bash is still unwinding and its echoed wrapper
            // leaks into the next tool result (issue #741).
            let _ = self.wait_for_cancelled_prompt(seq, CANCEL_PROMPT_TIMEOUT, &mut result_cwd);
            // Capture any output that arrived after the prompt event.
            self.drain_master_to_exec_buffer();
        }

        // Write the deferred pager-restore line now: the command's terminal
        // state has settled (or cancel/PS2 recovery completed), so the
        // restore can no longer be consumed as a stdin-reading command's
        // input or dropped by a Ctrl+C line-discipline flush (issue #541
        // review). Its null-seq prompt_ready is consumed here and never
        // reaches the next command.
        self.flush_pending_pager_restore();

        self.exec_mode.store(false, Ordering::SeqCst);
        PTY_EXEC_ACTIVE.store(false, Ordering::Release);

        // Flush stale input so escape sequences don't confuse the next prompt.
        unsafe {
            libc::tcflush(stdin_fd, libc::TCIFLUSH);
        }

        // Restore terminal settings.
        if let Some(ref saved) = saved_termios {
            let _ = tcsetattr(stdin_borrowed, SetArg::TCSADRAIN, saved);
        }

        let raw_output = self
            .exec_buffer
            .lock()
            .unwrap()
            .drain(..)
            .collect::<Vec<u8>>();
        let raw_str = String::from_utf8_lossy(&raw_output).to_string();

        // The source file closes an unterminated here-document at EOF and
        // Bash reports a warning. Determine incompleteness from the submitted
        // shell text; command output can quote the same warning literally.
        if !cancelled && incomplete_heredoc {
            result_exit_code = -1;
        }

        if cancelled {
            let cleaned = clean_pty_output(&raw_str, command);
            Ok((cleaned, -1, result_cwd))
        } else {
            let cleaned = clean_pty_output(&raw_str, command);
            Ok((cleaned, result_exit_code, result_cwd))
        }
    }
}

impl PersistentPty {
    /// Resize the PTY.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.rows = rows;
        self.cols = cols;
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        ws.ws_row = rows;
        ws.ws_col = cols;
        unsafe {
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws);
        }
    }

    /// Enable or disable following window-size changes while a command runs
    /// (wired to `terminal_resize_mode`; `off` disables it).
    pub fn set_follow_resize(&mut self, follow: bool) {
        self.follow_resize = follow;
    }

    /// Whether window-size changes are followed for this PTY.
    pub fn follows_resize(&self) -> bool {
        self.follow_resize
    }

    /// Stop the bash session.
    pub fn stop(&mut self) {
        let was_running = self.running.swap(false, Ordering::SeqCst);

        if was_running || !wait_for_child_exit(self.child_pid, Duration::from_millis(200)) {
            let _ = kill_pg(self.child_pid, Signal::SIGTERM);
            if !wait_for_child_exit(self.child_pid, Duration::from_millis(200)) {
                let _ = kill_pg(self.child_pid, Signal::SIGKILL);
            }
        }

        reap_child(self.child_pid);

        // Close fds (use raw close to avoid IO Safety issues with from_raw_fd).
        if self.master_fd >= 0 {
            let _ = unsafe { libc::close(self.master_fd) };
            self.master_fd = -1;
        }
        if self.control_fd >= 0 {
            let _ = unsafe { libc::close(self.control_fd) };
            self.control_fd = -1;
        }
        self.command_state.reset();
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// PTY master file descriptor (for use in external select loops, e.g. daemon).
    pub fn master_fd(&self) -> RawFd {
        self.master_fd
    }

    /// Control pipe read file descriptor (for use in external select loops).
    pub fn control_fd(&self) -> RawFd {
        self.control_fd
    }

    /// Bash child process PID.
    pub fn child_pid(&self) -> Pid {
        self.child_pid
    }

    /// Write raw bytes directly to the PTY master fd.
    pub fn write_master_pub(&self, data: &[u8]) -> aish_core::Result<()> {
        self.write_master(data)
    }

    /// Current terminal rows.
    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Current terminal columns.
    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn last_exit_code(&self) -> i32 {
        self.command_state.last_exit_code()
    }

    pub fn last_command(&self) -> &str {
        self.command_state.last_command()
    }

    pub fn can_correct_error(&self) -> bool {
        self.command_state.can_correct_error()
    }

    pub fn consume_error(&mut self) -> Option<(String, i32)> {
        self.command_state.consume_error()
    }

    pub fn clear_error_correction(&mut self) {
        self.command_state.clear_error_correction();
    }

    // ---- Internal helpers ----

    fn allocate_backend_seq(&mut self) -> i32 {
        let seq = self.next_backend_seq;
        self.next_backend_seq -= 1;
        seq
    }

    /// Drain any remaining data from master_fd and discard it.
    /// Used to clear stale prompt rendering output before sending a
    /// new command, so it does not leak into the forwarding loop.
    fn drain_master_silent(&self) {
        let mut tmp = [0u8; 8192];
        loop {
            match unsafe {
                libc::read(
                    self.master_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => { /* discard */ }
                _ => break,
            }
        }
    }

    /// Drain stale data from the control pipe and discard it without
    /// processing events through the command state machine.  Called
    /// before registering a new command to prevent a stale PromptReady
    /// (e.g. from bash's initial prompt or a late-arriving event) from
    /// being matched with the wrong command submission.
    fn drain_control_pipe_raw(&mut self) {
        self.control_buffer.clear();
        let mut tmp = [0u8; 4096];
        loop {
            match unsafe {
                libc::read(
                    self.control_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => { /* discard */ }
                _ => break,
            }
        }
    }

    /// Drain any remaining data from master_fd to stdout.
    /// Called after the forwarding loop exits to prevent stale output
    /// from appearing at the start of the next command.
    fn drain_master_to_stdout(&self) {
        let mut tmp = [0u8; 8192];
        loop {
            match unsafe {
                libc::read(
                    self.master_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => {
                    let _ = unsafe {
                        libc::write(
                            libc::STDOUT_FILENO,
                            tmp[..n as usize].as_ptr() as *const libc::c_void,
                            n as usize,
                        )
                    };
                }
                _ => break, // EAGAIN / EWOULDBLOCK / error -- nothing more to read
            }
        }
    }

    /// Drain remaining master_fd output into the exec buffer.
    /// Used by execute_command() to capture all output before returning.
    /// Retries with a small sleep to catch data still in flight from
    /// pipeline commands (e.g. `cat | sort | grep`).
    fn drain_master_to_exec_buffer(&self) {
        let mut tmp = [0u8; 8192];
        let mut retries = 0;
        loop {
            match unsafe {
                libc::read(
                    self.master_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => {
                    retries = 0;
                    if self.exec_mode.load(Ordering::SeqCst) {
                        self.exec_buffer
                            .lock()
                            .unwrap()
                            .extend_from_slice(&tmp[..n as usize]);
                    }
                }
                _ => {
                    // No data available right now — retry a few times
                    // to catch output still in flight from pipeline
                    // commands.  The control event (prompt_ready) can
                    // arrive before the last chunk of master_fd output.
                    retries += 1;
                    if retries >= 5 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    /// Wait for the first PromptReady event from bash (the initial prompt
    /// displayed after startup).  Best-effort — a timeout is not fatal
    /// because `send_command_interactive` also drains stale events.
    fn wait_for_initial_prompt_ready(&mut self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let mut tmp = [0u8; 4096];
            match unsafe {
                libc::read(
                    self.control_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => {
                    let events = decode_control_chunk(&mut self.control_buffer, &tmp[..n as usize]);
                    for event in &events {
                        if matches!(event, BackendControlEvent::PromptReady { .. }) {
                            debug!("consumed initial prompt_ready from bash");
                            return;
                        }
                    }
                }
                0 => {
                    // Control pipe closed.
                    return;
                }
                _ => {}
            }
            // Drain master_fd to the output callback so initial bash output
            // (MOTD, etc.) is not lost.
            let mut mtmp = [0u8; 8192];
            match unsafe {
                libc::read(
                    self.master_fd,
                    mtmp.as_mut_ptr() as *mut libc::c_void,
                    mtmp.len(),
                )
            } {
                n if n > 0 => {
                    if let Some(ref cb) = self.output_callback {
                        cb(&mtmp[..n as usize]);
                    }
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        debug!("timed out waiting for initial prompt_ready (non-fatal)");
    }

    fn write_master(&self, data: &[u8]) -> aish_core::Result<()> {
        let fd = self.master_fd;
        let result = write_all_waiting(
            data,
            |remaining| {
                let rc = unsafe {
                    libc::write(
                        fd,
                        remaining.as_ptr() as *const libc::c_void,
                        remaining.len(),
                    )
                };
                if rc >= 0 {
                    Ok(rc as usize)
                } else {
                    Err(std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO))
                }
            },
            || wait_fd_writable(fd, Duration::from_secs(5)),
        );
        result.map_err(|errno| {
            AishError::Pty(format!("failed to write to master fd (errno {errno})"))
        })
    }
}

impl PersistentPty {
    /// Returns Ok(true) if PromptReady was also seen in the same batch.
    fn wait_for_session_ready(&mut self, timeout: Duration) -> aish_core::Result<bool> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            // Drain any initial bash output from master_fd.
            let mut tmp = [0u8; 4096];
            match unsafe {
                libc::read(
                    self.master_fd,
                    tmp.as_mut_ptr() as *mut libc::c_void,
                    tmp.len(),
                )
            } {
                n if n > 0 => {
                    if let Some(ref cb) = self.output_callback {
                        cb(&tmp[..n as usize]);
                    }
                }
                0 => {
                    // EOF on master_fd -- bash exited during init.
                    self.running.store(false, Ordering::SeqCst);
                    return Err(AishError::Pty("bash exited before session_ready".into()));
                }
                _ => {}
            }

            // Read control pipe for session_ready.
            let mut ctrl_tmp = [0u8; 4096];
            match unsafe {
                libc::read(
                    self.control_fd,
                    ctrl_tmp.as_mut_ptr() as *mut libc::c_void,
                    ctrl_tmp.len(),
                )
            } {
                n if n > 0 => {
                    let events =
                        decode_control_chunk(&mut self.control_buffer, &ctrl_tmp[..n as usize]);
                    let mut found_session = false;
                    let mut found_prompt = false;
                    for event in &events {
                        match event {
                            BackendControlEvent::SessionReady { .. } => found_session = true,
                            BackendControlEvent::PromptReady { .. } => found_prompt = true,
                            _ => {}
                        }
                    }
                    if found_session {
                        debug!("received session_ready from bash");
                        return Ok(found_prompt);
                    }
                }
                0 => {
                    // Control pipe closed -- bash exited during init.
                    self.running.store(false, Ordering::SeqCst);
                    return Err(AishError::Pty(
                        "control pipe closed before session_ready".into(),
                    ));
                }
                _ => {}
            }

            std::thread::sleep(Duration::from_millis(10));
        }
        Err(AishError::Pty(
            "timeout waiting for session_ready event".into(),
        ))
    }
}

impl Drop for PersistentPty {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests;
