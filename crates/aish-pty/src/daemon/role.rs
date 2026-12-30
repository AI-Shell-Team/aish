//! Client connection state and input role arbitration (#586 session takeover).

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::daemon_protocol as proto;
use crate::daemon_protocol::{
    AttachAck, AttachRequest, ClientRole, Frame, FrameReader, RoleNotify, ScrollbackEnd,
    TakeoverRequest, PROTOCOL_VERSION, TYPE_SCROLLBACK,
};
use crate::scrollback::ScrollbackBuffer;
use aish_core::{AishError, Result};

use super::registry::{audit_role_event, update_controller_state};

// ---------------------------------------------------------------------------
// Input arbitration (#586 session takeover)
// ---------------------------------------------------------------------------

/// Pure role-arbitration state machine. Maps client fds (stable per
/// connection, unlike Vec indices) to roles and drives takeover handshakes.
/// Kept free of I/O so the state transitions are unit-testable.
pub(super) struct RoleArbiter {
    roles: std::collections::HashMap<RawFd, ClientRoleState>,
    /// True after the controller disconnected until a live client claims input.
    /// Kept independent of the fd map because file descriptors are reused by
    /// new connections and must not clear the stale marker by accident.
    stale_controller: bool,
    /// (request_id, requester fd) of an in-flight takeover request.
    pending: Option<(String, RawFd)>,
    pending_deadline: Option<std::time::Instant>,
    next_request_id: u64,
}

/// Result of a CLAIM_INPUT handled by the arbiter.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClaimDecision {
    /// Requester is already controller (or invalid): nothing to do.
    Ignore,
    /// Granted immediately (no live controller).
    Granted,
    /// Forwarded to the current controller; awaiting TAKEOVER_CONFIRM.
    Forwarded { request_id: String },
}

/// Result of a TAKEOVER_CONFIRM handled by the arbiter.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfirmDecision {
    /// No matching pending request or non-controller sender: ignore.
    Ignore,
    /// Approved: requester becomes controller, old controller demoted.
    Approved { requester: RawFd },
    /// Denied: pending request dropped, roles unchanged.
    Denied { requester: RawFd },
}

/// Result of a client disconnect handled by the arbiter.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DisconnectDecision {
    /// No role impact.
    None,
    /// The controller disconnected: role marked stale, transferred on next claim.
    ControllerStale,
    /// A pending takeover requester disconnected: drop the pending request.
    DropPending,
}

impl RoleArbiter {
    pub(super) fn new() -> Self {
        Self {
            roles: std::collections::HashMap::new(),
            stale_controller: false,
            pending: None,
            pending_deadline: None,
            next_request_id: 0,
        }
    }

    pub(super) fn role_of(&self, fd: RawFd) -> ClientRoleState {
        self.roles
            .get(&fd)
            .copied()
            .unwrap_or(ClientRoleState::Observer)
    }

    /// Whether a stale (disconnected) controller slot exists.
    pub(super) fn has_stale(&self) -> bool {
        self.stale_controller
    }

    /// fd of the current live controller, if any.
    pub(super) fn controller_fd(&self) -> Option<RawFd> {
        self.roles
            .iter()
            .find(|(_, r)| **r == ClientRoleState::Controller)
            .map(|(fd, _)| *fd)
    }

    /// A client reached Live state. The first live client without an active
    /// controller becomes controller (preserves today's single-client
    /// behaviour); everyone else starts as observer. A stale controller slot
    /// (disconnected controller) blocks auto-promotion: the role transfers
    /// only on an explicit CLAIM_INPUT.
    pub(super) fn on_client_live(&mut self, fd: RawFd) -> bool {
        let has_controller = self.controller_fd().is_some() || self.stale_controller;
        let role = if has_controller {
            ClientRoleState::Observer
        } else {
            ClientRoleState::Controller
        };
        self.roles.insert(fd, role);
        role == ClientRoleState::Controller
    }

    pub(super) fn new_request_id(&mut self) -> String {
        self.next_request_id += 1;
        format!("takeover-{}", self.next_request_id)
    }

    /// Register an fd as observer without auto-promotion. Used for
    /// newly-live clients that arrive after the controller was promoted in
    /// the same batch.
    pub(super) fn register_observer(&mut self, fd: RawFd) {
        self.roles.entry(fd).or_insert(ClientRoleState::Observer);
    }

    /// Handle a CLAIM_INPUT from `fd`.
    pub(super) fn handle_claim(&mut self, fd: RawFd) -> ClaimDecision {
        if self.role_of(fd) == ClientRoleState::Controller {
            return ClaimDecision::Ignore;
        }
        // A live controller exists: park the request and forward it. A stale
        // slot (disconnected controller) does not count as live, so the claim
        // transfers immediately without blocking on a confirm.
        if self.controller_fd().is_some() {
            if self.pending.is_some() {
                // A takeover is already pending; ignore until it resolves.
                return ClaimDecision::Ignore;
            }
            let request_id = self.new_request_id();
            self.pending = Some((request_id.clone(), fd));
            self.pending_deadline = Some(std::time::Instant::now() + Duration::from_secs(10));
            return ClaimDecision::Forwarded { request_id };
        }
        self.roles.insert(fd, ClientRoleState::Controller);
        // Claiming consumes the stale controller marker.
        self.stale_controller = false;
        ClaimDecision::Granted
    }

    /// Handle a TAKEOVER_CONFIRM from `fd` (must be the current controller).
    pub(super) fn handle_confirm(
        &mut self,
        fd: RawFd,
        request_id: &str,
        approved: bool,
    ) -> ConfirmDecision {
        let Some((pending_id, requester)) = self.pending.clone() else {
            return ConfirmDecision::Ignore;
        };
        if pending_id != request_id || self.role_of(fd) != ClientRoleState::Controller {
            return ConfirmDecision::Ignore;
        }
        self.pending = None;
        self.pending_deadline = None;
        if approved {
            self.roles.insert(fd, ClientRoleState::Observer);
            self.roles.insert(requester, ClientRoleState::Controller);
            self.stale_controller = false;
            ConfirmDecision::Approved { requester }
        } else {
            ConfirmDecision::Denied { requester }
        }
    }

    /// Handle a RELEASE_INPUT from `fd`.
    pub(super) fn handle_release(&mut self, fd: RawFd) -> bool {
        if self.role_of(fd) == ClientRoleState::Controller {
            self.roles.insert(fd, ClientRoleState::Observer);
            true
        } else {
            false
        }
    }

    /// Handle a client disconnect (EOF or error).
    pub(super) fn on_disconnect(&mut self, fd: RawFd) -> DisconnectDecision {
        let was_controller = self.role_of(fd) == ClientRoleState::Controller;
        if let Some((_, requester)) = &self.pending {
            if *requester == fd {
                self.pending = None;
                self.pending_deadline = None;
                self.roles.remove(&fd);
                if was_controller {
                    self.stale_controller = true;
                }
                return DisconnectDecision::DropPending;
            }
        }
        if was_controller {
            // Keep a stale marker so new clients do not auto-promote; the role
            // transfers on the next CLAIM_INPUT. Do not key this state on the
            // fd: a new connection can reuse it before claiming.
            self.roles.remove(&fd);
            self.stale_controller = true;
            DisconnectDecision::ControllerStale
        } else {
            self.roles.remove(&fd);
            DisconnectDecision::None
        }
    }

    /// Check the pending-request timeout. Returns the requester fd if the
    /// request expired and should be denied.
    pub(super) fn pending_expired(&mut self, now: std::time::Instant) -> Option<RawFd> {
        let deadline = self.pending_deadline?;
        if now <= deadline {
            return None;
        }
        let (_, requester) = self.pending.take()?;
        self.pending_deadline = None;
        Some(requester)
    }
}

/// Lifecycle states for a connected client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientState {
    /// Just accepted, waiting for Attach frame from client.
    Handshaking,
    /// Attach received, scrollback replay in progress.
    Replaying,
    /// Fully live — receiving real-time broadcast.
    Live,
}

/// Role of a client in input arbitration. The controller is the only client
/// whose INPUT/RESIZE frames reach the PTY; observers only receive output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientRoleState {
    Observer,
    Controller,
}

/// State of a connected client.
pub(super) struct ClientConnection {
    pub(super) stream: UnixStream,
    /// Lifecycle state
    pub(super) state: ClientState,
    /// Accumulated partial reads for frame decoding
    pub(super) reader: FrameReader,
    /// Pending data to write (when client is slow to consume)
    pub(super) write_buf: VecDeque<u8>,
    /// Remaining scrollback chunks to send (empty = replay done)
    pub(super) scrollback_queue: VecDeque<Vec<u8>>,
    /// Session ID (filled during handshake)
    pub(super) session_id: Option<String>,
    /// Terminal size reported by client
    pub(super) rows: u16,
    pub(super) cols: u16,
    /// Deadline for handshake completion
    pub(super) handshake_deadline: Option<std::time::Instant>,
}

impl ClientConnection {
    pub(super) fn new(stream: UnixStream) -> Self {
        let _ = stream.set_nonblocking(true);
        Self {
            stream,
            state: ClientState::Handshaking,
            reader: FrameReader::new(),
            write_buf: VecDeque::new(),
            scrollback_queue: VecDeque::new(),
            session_id: None,
            rows: 24,
            cols: 80,
            handshake_deadline: Some(std::time::Instant::now() + Duration::from_secs(5)),
        }
    }

    pub(super) fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Read available data from socket into frame reader. Returns false on EOF.
    pub(super) fn do_read(&mut self) -> Result<bool> {
        let mut buf = [0u8; 8192];
        match self.stream.read(&mut buf) {
            Ok(0) => Ok(false), // EOF
            Ok(n) => {
                self.reader.push(&buf[..n]);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(e) => Err(AishError::Pty(format!("client socket read: {e}"))),
        }
    }

    /// Decode all complete frames currently buffered.
    pub(super) fn drain_frames(&mut self) -> Result<Vec<Frame>> {
        self.reader.drain_frames().map_err(AishError::from)
    }

    /// Queue raw bytes for writing to the client.
    pub(super) fn queue_write(&mut self, data: &[u8]) {
        self.write_buf.extend(data.iter().copied());
    }

    /// Queue a frame for writing.
    pub(super) fn queue_frame(&mut self, frame: &Frame) {
        let encoded = proto::encode_frame(frame);
        self.queue_write(&encoded);
    }

    /// Attempt to flush pending writes. Returns true if all data was written.
    pub(super) fn do_write(&mut self) -> Result<bool> {
        if self.write_buf.is_empty() {
            return Ok(true);
        }

        let (first, second) = self.write_buf.as_slices();
        let mut written = 0;

        // Write first contiguous slice
        if !first.is_empty() {
            match self.stream.write(first) {
                Ok(0) => return Ok(false),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(false),
                Err(e) => return Err(AishError::Pty(format!("client socket write: {e}"))),
            }
        }

        // If first slice fully written, try second slice
        if written == first.len() && !second.is_empty() {
            match self.stream.write(second) {
                Ok(0) => {}
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(AishError::Pty(format!("client socket write: {e}"))),
            }
        }

        // Remove written bytes from the front
        for _ in 0..written {
            self.write_buf.pop_front();
        }

        Ok(self.write_buf.is_empty())
    }

    pub(super) fn has_pending_writes(&self) -> bool {
        !self.write_buf.is_empty()
    }

    /// Start scrollback replay: queue all chunks for incremental sending.
    pub(super) fn start_scrollback_replay(&mut self, chunks: Vec<Vec<u8>>) {
        self.scrollback_queue = chunks.into_iter().collect();
        self.flush_scrollback_to_write_buf();
    }

    /// Move scrollback chunks from queue into write_buf (up to a limit).
    /// Called repeatedly from the main loop as write_buf drains.
    pub(super) fn flush_scrollback_to_write_buf(&mut self) {
        const MAX_WRITE_BUF_BYTES: usize = 64 * 1024;
        while !self.scrollback_queue.is_empty() && self.write_buf.len() < MAX_WRITE_BUF_BYTES {
            if let Some(chunk) = self.scrollback_queue.pop_front() {
                let frame = Frame {
                    frame_type: TYPE_SCROLLBACK,
                    payload: chunk,
                };
                self.queue_frame(&frame);
            }
        }
    }
}

/// Helper: handle a CLAIM_INPUT frame from client `i`.
///
/// - Controller claiming again: ignore.
/// - No live controller (stale slot): immediate transfer.
/// - Live controller: forward a TAKEOVER_REQUEST and park the request.
pub(super) fn handle_claim_input(
    arbiter: &mut RoleArbiter,
    clients: &mut [ClientConnection],
    i: usize,
    session_id: &str,
) {
    let fd = clients[i].fd();
    match arbiter.handle_claim(fd) {
        ClaimDecision::Ignore => {}
        ClaimDecision::Granted => {
            broadcast_role_notify(clients, arbiter, session_id);
        }
        ClaimDecision::Forwarded { request_id } => {
            let req = TakeoverRequest {
                request_id,
                client_description: "new client".to_string(),
            };
            if let Some(controller_fd) = arbiter.controller_fd() {
                if let Some(c) = clients.iter_mut().find(|c| c.fd() == controller_fd) {
                    c.queue_frame(&Frame::takeover_request(&req));
                }
            }
        }
    }
}

/// Helper: send each live client a ROLE_NOTIFY with its current role.
pub(super) fn broadcast_role_notify(
    clients: &mut [ClientConnection],
    arbiter: &RoleArbiter,
    session_id: &str,
) {
    // Keep the session's controller-state sidecar and audit trail in sync.
    let controller_desc = arbiter
        .controller_fd()
        .map(|_| format!("uid={}", unsafe { libc::getuid() }));
    audit_role_event(
        session_id,
        "role_change",
        &match controller_desc.as_deref() {
            Some(c) => format!("controller={c}"),
            None => "controller=none".to_string(),
        },
    );
    update_controller_state(session_id, controller_desc.as_deref(), arbiter.has_stale());
    for client in clients.iter_mut() {
        if client.state != ClientState::Live {
            continue;
        }
        let role = match arbiter.role_of(client.fd()) {
            ClientRoleState::Controller => ClientRole::Controller,
            ClientRoleState::Observer => ClientRole::Observer,
        };
        let notify = RoleNotify {
            role,
            message: String::new(),
        };
        client.queue_frame(&Frame::role_notify(&notify));
    }
}

/// Helper: parse AttachRequest from a frame.
pub(super) fn req_from_frame(frame: &Frame) -> AttachRequest {
    frame.as_attach_request().unwrap_or(AttachRequest {
        protocol_version: PROTOCOL_VERSION,
        session_id: String::new(),
        rows: 24,
        cols: 80,
        term: "xterm-256color".to_string(),
    })
}

/// Helper: complete handshake for shell daemon clients.
///
/// Resize guard (review fix): the role is only assigned after the
/// scrollback replay finishes, so at handshake time the client is not yet
/// the controller. Resizing the shared PTY here would let a small-window
/// observer shrink the current controller's terminal. The PTY is resized
/// later by the controller's own control events (TYPE_RESIZE is
/// controller-gated); for the very first attach (no controller yet) the
/// PTY keeps its spawn size until the first controller resizes.
pub(super) fn shell_daemon_handshake(
    client: &mut ClientConnection,
    scrollback: &ScrollbackBuffer,
    req: &AttachRequest,
    master_pty: RawFd,
    child_pid: u32,
    session_id: &str,
    cwd: &str,
    running: bool,
    arbiter: &RoleArbiter,
) {
    client.rows = req.rows;
    client.cols = req.cols;
    client.session_id = Some(req.session_id.clone());
    // No controller yet: this attach will become the controller once the
    // scrollback replay finishes, so its dimensions define the PTY size.
    if arbiter.controller_fd().is_none() {
        do_resize(master_pty, req.rows, req.cols);
    }

    let ack = AttachAck {
        protocol_version: PROTOCOL_VERSION,
        session_id: session_id.to_string(),
        scrollback_size: scrollback.len(),
    };
    client.queue_frame(&Frame::attach_ack(&ack));

    let chunks = scrollback.replay_chunks(crate::scrollback::SCROLLBACK_CHUNK_SIZE);
    client.start_scrollback_replay(chunks);

    let end_info = ScrollbackEnd {
        child_pid,
        cwd: cwd.to_string(),
        running: !running,
        model: None,
        api_base: None,
    };
    client.queue_frame(&Frame::scrollback_end(&end_info));
    client.state = ClientState::Replaying;
}

/// Helper: resize PTY via ioctl.
pub(super) fn do_resize(master_fd: RawFd, rows: u16, cols: u16) {
    // SAFETY: [Category 4 — Uninitialized memory] `winsize` is a POD C struct;
    // `zeroed()` produces a valid instance. We set ws_row/ws_col before use.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    ws.ws_row = rows;
    ws.ws_col = cols;
    // SAFETY: [Category 8 — FFI] `ioctl(TIOCSWINSZ)` sets the PTY window size.
    // `master_fd` is a valid open fd (the PTY master). `&mut ws` points to the
    // initialised struct. A failure is non-fatal (the PTY keeps its old size).
    unsafe {
        libc::ioctl(master_fd, libc::TIOCSWINSZ, &mut ws);
    }
}
