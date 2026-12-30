use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::state::DaemonState;
use super::wire::{decode_request, encode_response, Request, ResponseBody, REQUEST_TIMEOUT};
use crate::{Delivery, Executor};

/// An executor that never runs: the daemon mode panel needs the type to
/// satisfy `Hooks`, but every pass is the daemon's job, so `run_pass` skips it
/// entirely. A defensive `run` that errors beats a panic if some path ever
/// reaches it.
pub struct NoopExecutor;

impl Executor for NoopExecutor {
    fn run(
        &self,
        ticket_id: &str,
        _prompt: &str,
        _cancel: &crate::runtime::CancelToken,
    ) -> Result<Delivery, String> {
        Err(format!(
            "no local worker in daemon mode; ticket {ticket_id} belongs to the resident daemon"
        ))
    }
}

/// Serve one connection: read request lines, answer them, until EOF or
/// Shutdown. One thread per connection (few clients: the shell and a panel).
pub fn serve_connection(stream: UnixStream, state: &DaemonState) -> bool {
    let peer = match stream.try_clone() {
        Ok(peer) => peer,
        Err(err) => {
            tracing::warn!(%err, "supervisor daemon: could not clone stream");
            return false;
        }
    };
    let mut peer = peer;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return true, // client went away
            Ok(_) => {}
        }
        let (id, request) = match decode_request(line.trim_end()) {
            Ok(pair) => pair,
            Err(err) => {
                if let Ok(line) = encode_response("unknown", ResponseBody::no(err)) {
                    let _ = write_line(&mut peer, &line);
                }
                continue;
            }
        };
        let body = state.handle(&request);
        let sent = encode_response(&id, body)
            .and_then(|line| write_line(&mut peer, &line).map_err(|e| e.to_string()));
        if sent.is_err() {
            return true;
        }
        if matches!(request, Request::Shutdown) {
            return false; // tell the accept loop to stop
        }
    }
}

fn write_line(stream: &mut UnixStream, line: &str) -> std::io::Result<()> {
    stream.write_all(line.as_bytes())?;
    stream.flush()
}

/// Run the accept loop until a Shutdown request arrives.
/// Accept connections until a client sends Shutdown.
///
/// `serve_connection` reports the shutdown on its own thread; the loop checks
/// a flag between accepts, so the socket file is removed by the caller right
/// after this returns instead of lingering until the process dies.
pub fn serve_forever(listener: UnixListener, state: Arc<DaemonState>) {
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Non-blocking accept: the shutdown flag is set on a worker thread, and a
    // blocking accept would sit there until the *next* connection arrived.
    // Polling at 100 ms costs nothing and answers Shutdown promptly.
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                let shutdown = Arc::clone(&shutdown);
                std::thread::spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
                    if !serve_connection(stream, &state) {
                        shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => tracing::warn!(%err, "supervisor daemon: accept failed"),
        }
    }
}

/// Bind the socket at `path`, replacing a stale one left by a dead daemon.
///
/// The 0600 mode is part of the contract (F2.3): a socket the daemon could
/// not restrict must not start serving, so a failed `set_permissions` is an
/// error, not a silent downgrade.
pub fn bind_socket(path: &PathBuf) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("socket {}: {e}", path.display()))?;
    }
    Ok(listener)
}
