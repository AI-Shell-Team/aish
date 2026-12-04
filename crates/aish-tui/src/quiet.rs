//! Keeping stray output off the fullscreen screen.
//!
//! While the panel owns the terminal, other code still writes: a worker's
//! tracing line, a spinner tick, a security notice, a `println!` deep inside a
//! tool. All of it goes to fd 1, which is the same terminal the panel paints.
//! Written as-is it lands on top of the frame — sometimes scrolling it, which
//! shifts every row and leaves the header half way up the screen.
//!
//! Redrawing the frame hides the corruption but cannot undo a scroll: once the
//! terminal has scrolled, the frame is simply in the wrong place. So the fix is
//! to stop the writes reaching the terminal at all. [`Quiet`] moves a descriptor
//! onto a pipe for as long as the panel is up; the panel keeps its own duplicate
//! of the real terminal and paints through that. Anything written to the
//! original descriptor meanwhile goes into the pipe, where a reader thread
//! drains it — a pipe nobody reads would fill up and block the writer forever.
//!
//! Dropping [`Quiet`] restores the descriptor, so the shell's own output
//! resumes exactly where it left off.
//!
//! The descriptor is a parameter rather than a hard-coded `1` so that a test can
//! exercise the same code on a scratch descriptor: `dup2`-ing fd 1 from several
//! unit tests at once would have them trample each other.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// The descriptor a fullscreen panel normally diverts.
pub const STDOUT: RawFd = 1;

/// A pipe whose read end is drained on a thread and whose write end replaced a
/// descriptor.
pub struct Quiet {
    /// Where the diverted descriptor now points.
    write_end: RawFd,
    /// The descriptor this was installed over, so it can be put back.
    target: RawFd,
    /// A private copy of the original destination, restored on drop.
    saved: RawFd,
    /// Set to stop the reader thread.
    stop: Arc<AtomicBool>,
    /// The reader, joined on drop so no thread outlives the panel.
    reader: Option<std::thread::JoinHandle<()>>,
    /// Bytes kept off the screen.
    diverted: Arc<AtomicU64>,
}

impl Quiet {
    /// Divert fd 1 and return a handle that paints the real terminal.
    ///
    /// The [`File`] returned is a duplicate of the original fd 1: the panel
    /// writes its frames there. Everything else in the process now writes into
    /// the pipe.
    pub fn enter() -> std::io::Result<(Self, File)> {
        Self::enter_fd(STDOUT)
    }

    /// Divert `target` instead of fd 1.
    ///
    /// The caller must own `target` for the duration.
    pub fn enter_fd(target: RawFd) -> std::io::Result<(Self, File)> {
        // Keep the real destination alive under a new descriptor.
        let kept = duplicate(target)?;
        let (read_end, write_end) = pipe()?;
        // A private copy that outlives the caller's handle, so `Drop` can
        // restore the descriptor even if the caller's file was dropped first.
        let saved = duplicate(target)?.into_raw_fd();
        if unsafe { dup2(write_end, target) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                close(saved);
                close(write_end);
            }
            return Err(err);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let diverted = Arc::new(AtomicU64::new(0));
        let reader = {
            let stop = Arc::clone(&stop);
            let diverted = Arc::clone(&diverted);
            std::thread::spawn(move || {
                let mut file = read_end;
                let mut buf = [0u8; 8192];
                while !stop.load(Ordering::Relaxed) {
                    // Blocking `read` would make `Drop` hang whenever another
                    // process still holds a copy of the write end: a child
                    // started while the panel was up inherits the diverted
                    // descriptor and may outlive the panel, so EOF never
                    // arrives. Polling bounds the wait for a stopped reader to
                    // one interval, and the join in `Drop` returns.
                    let mut polled = PollFd {
                        fd: file.as_raw_fd(),
                        events: POLLIN,
                        revents: 0,
                    };
                    // SAFETY: one valid `pollfd` for the lifetime of the call.
                    let ready = unsafe { c_poll(&mut polled, 1, POLL_INTERVAL_MS) };
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if ready == 0 {
                        continue;
                    }
                    match file.read(&mut buf) {
                        // 0 is EOF: every write end is closed, so stop rather
                        // than spin on a closed pipe for the whole session.
                        Ok(0) => break,
                        Ok(n) => {
                            diverted.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
        };

        Ok((
            Self {
                write_end,
                target,
                saved,
                stop,
                reader: Some(reader),
                diverted,
            },
            kept,
        ))
    }

    /// How many bytes were kept off the screen.
    ///
    /// Exposed so the caller can report that output was suppressed rather than
    /// lost, and so a test can prove the diversion really happened.
    pub fn diverted_bytes(&self) -> u64 {
        self.diverted.load(Ordering::Relaxed)
    }

    /// The descriptor this handle diverts.
    pub fn target(&self) -> RawFd {
        self.target
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        // Restore before stopping the reader: once the descriptor is back,
        // nothing new enters the pipe and the reader reaches EOF.
        unsafe {
            dup2(self.saved, self.target);
            close(self.saved);
            close(self.write_end);
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Duplicate a descriptor, returning a [`File`] that closes it.
fn duplicate(fd: RawFd) -> std::io::Result<File> {
    let copy = unsafe { dup(fd) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the descriptor is fresh and owned by this process.
    Ok(unsafe { File::from_raw_fd(copy) })
}

fn pipe() -> std::io::Result<(File, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { mkpipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors are fresh and transferred to their owners.
    let read_end = unsafe { File::from_raw_fd(fds[0]) };
    Ok((read_end, fds[1]))
}

/// How long the drain thread waits for output before re-checking `stop`.
const POLL_INTERVAL_MS: i32 = 250;

/// `poll(2)` readiness flag: data (or EOF) available.
const POLLIN: i16 = 0x001;

/// `struct pollfd`, layout-compatible with glibc on Linux.
#[repr(C)]
struct PollFd {
    fd: RawFd,
    events: i16,
    revents: i16,
}

// The crate has no `libc` dependency; these calls are all it needs, and
// declaring them directly keeps the dependency graph unchanged.
extern "C" {
    #[link_name = "poll"]
    fn c_poll(fds: *mut PollFd, nfds: std::os::raw::c_ulong, timeout: i32) -> i32;
    #[link_name = "dup"]
    fn dup(fd: RawFd) -> RawFd;
    #[link_name = "dup2"]
    fn dup2(old: RawFd, new: RawFd) -> RawFd;
    #[link_name = "close"]
    fn close(fd: RawFd) -> i32;
    #[link_name = "pipe"]
    fn mkpipe(fds: *mut RawFd) -> i32;
}

/// A descriptor the caller writes to with `write(2)` directly.
///
/// Used by the panel: it cannot go through `std::io::stdout`, which is the
/// diverted descriptor.
pub struct RawWriter {
    file: File,
}

impl RawWriter {
    /// Wrap a duplicate of the terminal.
    pub fn new(file: File) -> Self {
        Self { file }
    }

    /// The descriptor, for `write(2)`-only callers.
    pub fn raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl Write for RawWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch descriptor the test owns, standing in for fd 1.
    ///
    /// Returns the descriptor and the file it points at, so the test can read
    /// back what arrived.
    fn scratch(dir: &std::path::Path, name: &str) -> (RawFd, std::path::PathBuf) {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        // Own a fresh descriptor pointing at the file; the test writes to it
        // with `write(2)` so it behaves like fd 1 does for `println!`.
        let fd = unsafe { dup(file.as_raw_fd()) };
        assert!(fd >= 0);
        (fd, path)
    }

    fn write_fd(fd: RawFd, text: &str) {
        let bytes = text.as_bytes();
        let written = unsafe { write_raw(fd, bytes.as_ptr() as *const _, bytes.len()) };
        assert_eq!(written, bytes.len() as isize);
    }

    extern "C" {
        #[link_name = "write"]
        fn write_raw(fd: RawFd, buf: *const u8, count: usize) -> isize;
    }

    #[test]
    fn a_stray_write_is_kept_off_the_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let (fd, path) = scratch(tmp.path(), "terminal.txt");

        let (quiet, mut terminal) = Quiet::enter_fd(fd).unwrap();
        // This is what a worker's tracing line does to fd 1.
        write_fd(quiet.target(), "STRAY_OUTPUT_SHOULD_NOT_SHOW");
        let mut waited = 0;
        while quiet.diverted_bytes() == 0 && waited < 400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            waited += 1;
        }
        let diverted = quiet.diverted_bytes();
        // The panel's own handle is the real terminal and still paints.
        terminal.write_all(b"FRAME").unwrap();
        terminal.flush().unwrap();
        drop(quiet);

        let shown = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            !shown.contains("STRAY_OUTPUT_SHOULD_NOT_SHOW"),
            "the terminal must not receive it: {shown:?}"
        );
        assert!(diverted > 0, "suppression must be observed, not assumed");
        assert!(shown.contains("FRAME"), "the panel still paints: {shown:?}");
        unsafe { close(fd) };
    }

    #[test]
    fn the_descriptor_is_restored_after_the_panel_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let (fd, path) = scratch(tmp.path(), "resumed.txt");

        {
            let _quiet = Quiet::enter_fd(fd).unwrap();
            write_fd(fd, "swallowed");
        }
        // The shell writes again after the panel closes; that must arrive.
        write_fd(fd, "AFTER_PANEL");

        let shown = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(shown.contains("AFTER_PANEL"), "{shown:?}");
        assert!(!shown.contains("swallowed"), "{shown:?}");
        unsafe { close(fd) };
    }

    #[test]
    fn the_panel_handle_is_a_distinct_live_descriptor() {
        let tmp = tempfile::tempdir().unwrap();
        let (fd, _path) = scratch(tmp.path(), "distinct.txt");
        let (quiet, terminal) = Quiet::enter_fd(fd).unwrap();
        assert_eq!(quiet.target(), fd);
        let kept = terminal.as_raw_fd();
        assert_ne!(kept, fd, "the panel must not paint the diverted descriptor");
        assert!(kept > 0);
        drop(quiet);
        unsafe { close(fd) };
    }

    #[test]
    fn the_reader_thread_stops_instead_of_spinning() {
        let tmp = tempfile::tempdir().unwrap();
        let (fd, _path) = scratch(tmp.path(), "stops.txt");
        let (quiet, _terminal) = Quiet::enter_fd(fd).unwrap();
        // Dropping joins the reader; if it spun on a closed pipe this would
        // hang and the test would time out instead of failing.
        drop(quiet);
        unsafe { close(fd) };
    }
}
