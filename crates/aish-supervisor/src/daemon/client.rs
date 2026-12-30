use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use super::wire::{
    decode_response, encode_request, Request, ResponseBody, ViewWire, PROTOCOL_VERSION,
    REQUEST_TIMEOUT,
};
use crate::domain::Trigger;
use crate::{DelegateHandoff, TimerSpec};

/// Where the socket lives. Same rules as the PTY daemon's socket dir:
/// `$XDG_RUNTIME_DIR/aish`, falling back to `/tmp/aish-<uid>/aish` with an
/// ownership check so a hostile /tmp entry cannot be ridden.
pub fn supervisor_socket_dir() -> Result<PathBuf, String> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        // SAFETY: `getuid()` never fails and has no UB surface.
        .unwrap_or_else(|_| PathBuf::from(format!("/tmp/aish-{}", unsafe { libc::getuid() })));
    let socket_dir = dir.join("aish");
    if !dir.starts_with("/run/user") {
        if let Ok(meta) = std::fs::metadata(&dir) {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: see above.
            let uid = unsafe { libc::getuid() };
            if meta.uid() != uid {
                return Err(format!(
                    "socket dir {:?} not owned by uid {} (owned by {})",
                    dir,
                    uid,
                    meta.uid()
                ));
            }
            if meta.mode() & 0o077 != 0 {
                return Err(format!(
                    "socket dir {:?} is group/world accessible (mode {:o})",
                    dir,
                    meta.mode()
                ));
            }
        }
    }
    Ok(socket_dir)
}

/// The default socket path.
pub fn default_socket_path() -> Result<PathBuf, String> {
    Ok(supervisor_socket_dir()?.join("supervisor.sock"))
}

/// Where the discovery sidecar lives (`~/.local/share/aish/`).
fn data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("aish")
}

pub fn sidecar_path() -> PathBuf {
    data_dir().join("supervisor-daemon.json")
}

/// The discovery record a daemon writes and clients read.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonInfo {
    pub socket_path: String,
    pub pid: u32,
    pub started_at: u64,
    pub owner_uid: u32,
    pub version: u32,
}

/// Write the sidecar (best effort: discovery is a convenience, not authority).
pub fn write_sidecar(info: &DaemonInfo) {
    let path = sidecar_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(info) {
        let _ = std::fs::write(&path, json);
    }
}

/// Read the sidecar and verify the daemon is still alive.
pub fn discover_daemon() -> Option<DaemonInfo> {
    let json = std::fs::read_to_string(sidecar_path()).ok()?;
    let info: DaemonInfo = serde_json::from_str(&json).ok()?;
    if info.version != PROTOCOL_VERSION {
        return None;
    }
    // SAFETY: `kill(pid, 0)` is the standard non-disruptive liveness probe.
    let alive = unsafe { libc::kill(info.pid as i32, 0) } == 0;
    if !alive {
        let _ = std::fs::remove_file(sidecar_path());
        return None;
    }
    Some(info)
}

// --- client ------------------------------------------------------------------

/// Errors a client can hit; `Disconnected` is the one that means "fall back
/// to the in-process supervisor".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The socket is gone or refused; the daemon is not running.
    Disconnected(String),
    /// The daemon answered with a failure.
    Daemon(String),
    /// The exchange could not be encoded/decoded.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Disconnected(e) => write!(f, "daemon disconnected: {e}"),
            ClientError::Daemon(e) => write!(f, "daemon refused: {e}"),
            ClientError::Protocol(e) => write!(f, "protocol error: {e}"),
        }
    }
}

/// The shell-side handle to the resident daemon.
///
/// One connection per call keeps the client stateless: a daemon restart
/// between calls is just a reconnect, never a poisoned session.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    /// Discover a running daemon, or `None` when there is none.
    pub fn discover() -> Option<Self> {
        let info = discover_daemon()?;
        Some(Self::new(PathBuf::from(info.socket_path)))
    }

    fn exchange(&self, request: &Request) -> Result<serde_json::Value, ClientError> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let id = format!(
            "c-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let line = encode_request(&id, request).map_err(ClientError::Protocol)?;
        stream
            .write_all(line.as_bytes())
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        stream.flush().ok();
        let mut reader = BufReader::new(stream);
        let mut back = String::new();
        reader
            .read_line(&mut back)
            .map_err(|e| ClientError::Disconnected(e.to_string()))?;
        let response = decode_response(back.trim_end()).map_err(ClientError::Protocol)?;
        if response.id != id {
            return Err(ClientError::Protocol("response id mismatch".into()));
        }
        match response.body {
            ResponseBody::Yes { payload } => Ok(payload),
            ResponseBody::No { error } => Err(ClientError::Daemon(error)),
        }
    }

    /// Handshake; returns the daemon's protocol version.
    pub fn ping(&self) -> Result<u32, ClientError> {
        let payload = self.exchange(&Request::Ping)?;
        Ok(payload.get("version").and_then(|v| v.as_u64()).unwrap_or(0) as u32)
    }

    /// Hand a task trigger to the daemon.
    ///
    /// The daemon always answers, and its answer is what the person has to be
    /// told: a request it already carries comes back `created: false`,
    /// `effect: "duplicate"` with the ticket that holds it, instead of a bare
    /// `No` the caller could only print as a failure. A daemon older than this
    /// payload answers `{"decision": "…"}`, which decodes with `created:
    /// false` and an empty ticket list — read as "no new ticket", the
    /// conservative meaning, never as a phantom success.
    pub fn delegate(&self, trigger: &Trigger) -> Result<DelegateHandoff, ClientError> {
        let payload = self.exchange(&Request::Delegate {
            trigger: trigger.clone(),
        })?;
        Ok(serde_json::from_value(payload).unwrap_or_default())
    }

    pub fn accept_plan(
        &self,
        thread: &crate::domain::ThreadKey,
        goal: &str,
        steps: &[crate::PlanStep],
    ) -> Result<Vec<String>, ClientError> {
        let payload = self.exchange(&Request::AcceptPlan {
            thread: thread.clone(),
            goal: goal.into(),
            steps: steps.into(),
        })?;
        serde_json::from_value(payload["created"].clone())
            .map_err(|err| ClientError::Daemon(err.to_string()))
    }

    pub fn schedule(&self, timer: &TimerSpec) -> Result<(), ClientError> {
        self.exchange(&Request::Schedule {
            timer: timer.clone(),
        })?;
        Ok(())
    }

    pub fn unschedule(&self, timer_id: &str) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Unschedule {
            timer_id: timer_id.into(),
        })?;
        // A daemon older than the field answers `{}`; read that as "removed"
        // so the shell keeps its previous wording instead of claiming failure
        // for a request that succeeded.
        Ok(payload
            .get("removed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true))
    }

    pub fn answer(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Answer {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(())
    }

    pub fn say(&self, ticket: &str, text: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Say {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(())
    }

    /// Send a listening worker another message; `false` when none took it.
    pub fn converse(&self, ticket: &str, text: &str) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Converse {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        Ok(payload
            .get("delivered")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }

    /// Post a line in the supervisor's voice; returns the notice id.
    pub fn note(&self, ticket: &str, text: &str) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::Note {
            ticket: ticket.into(),
            text: text.into(),
        })?;
        payload
            .get("notice")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("note returned no notice".into()))
    }

    pub fn retry(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Retry {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    pub fn accept(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Accept {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    pub fn stop(&self, ticket: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Stop {
            ticket: ticket.into(),
        })?;
        Ok(())
    }

    /// Start an independent session; returns its stable id.
    pub fn create_session(
        &self,
        thread: &crate::domain::ThreadKey,
        goal: &str,
        priority: u8,
    ) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::CreateSession {
            thread: thread.clone(),
            goal: goal.into(),
            priority,
        })?;
        payload
            .get("session")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("create_session returned no session".into()))
    }

    /// Resume a session; returns the id it resumed.
    pub fn resume_session(&self, session: &str) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::ResumeSession {
            session: session.into(),
        })?;
        payload
            .get("session")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("resume_session returned no session".into()))
    }

    /// Stop a session's worker and leave the session resumable.
    pub fn stop_session(&self, session: &str) -> Result<(), ClientError> {
        self.exchange(&Request::StopSession {
            session: session.into(),
        })?;
        Ok(())
    }

    /// Remove a session for good; there is no undo and no tombstone.
    pub fn delete_session(&self, session: &str) -> Result<(), ClientError> {
        self.exchange(&Request::DeleteSession {
            session: session.into(),
        })?;
        Ok(())
    }

    /// Every session.
    pub fn sessions(&self) -> Result<Vec<crate::hub::HubSession>, ClientError> {
        let payload = self.exchange(&Request::Sessions)?;
        serde_json::from_value(payload["sessions"].clone())
            .map_err(|err| ClientError::Protocol(err.to_string()))
    }

    /// Answer an approval question for this call only.
    pub fn decide(&self, decision: &str, approve: bool) -> Result<(), ClientError> {
        self.decide_scoped(decision, approve, crate::decision::ApprovalScope::Once)
    }

    /// Answer an approval question, saying how long the answer stands.
    pub fn decide_scoped(
        &self,
        decision: &str,
        approve: bool,
        scope: crate::decision::ApprovalScope,
    ) -> Result<(), ClientError> {
        self.exchange(&Request::Decide {
            decision: decision.into(),
            approve,
            scope,
        })?;
        Ok(())
    }

    /// Undo an automatic decision within its window.
    pub fn undo(&self, auto: &str) -> Result<(), ClientError> {
        self.exchange(&Request::Undo { auto: auto.into() })?;
        Ok(())
    }

    /// Propose a monitor and get the id of the card that asks about it.
    ///
    /// Nothing is installed by this call: the daemon raises a `ProposedWatch`
    /// decision and a person approves it through [`Self::decide`]. A spec that
    /// cannot be sampled comes back as a `Daemon` error.
    pub fn propose_watch(
        &self,
        spec: &crate::watch::WatchSpec,
        why: &str,
    ) -> Result<String, ClientError> {
        let payload = self.exchange(&Request::ProposeWatch {
            spec: spec.clone(),
            why: why.to_string(),
        })?;
        payload
            .get("decision")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| ClientError::Protocol("propose_watch returned no decision".into()))
    }

    /// Switch the exploration plugin for this daemon's lifetime; returns
    /// whether it is on afterwards.
    pub fn set_explore(&self, enabled: bool) -> Result<bool, ClientError> {
        let payload = self.exchange(&Request::Explore { enabled })?;
        Ok(payload
            .get("enabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(false))
    }

    /// Record one shell command outcome for the `cmdfail` watch.
    pub fn record_command(&self, ok: bool) -> Result<(), ClientError> {
        self.exchange(&Request::RecordCommand { ok })?;
        Ok(())
    }

    /// Record the person's reaction to one proactive signal.
    pub fn proactive_feedback(&self, signal: &str, kind: &str) -> Result<(), ClientError> {
        self.exchange(&Request::ProactiveFeedback {
            signal: signal.into(),
            kind: kind.into(),
        })?;
        Ok(())
    }

    /// Remove a monitor; an unknown id is a refusal, so a typo is visible.
    pub fn remove_watch(&self, watch: &str) -> Result<(), ClientError> {
        self.exchange(&Request::RemoveWatch {
            watch: watch.into(),
        })?;
        Ok(())
    }

    pub fn view(&self) -> Result<ViewWire, ClientError> {
        let payload = self.exchange(&Request::View)?;
        serde_json::from_value(payload).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Ask the daemon to drain and exit; consumes the sidecar.
    pub fn shutdown(&self) -> Result<(), ClientError> {
        self.exchange(&Request::Shutdown)?;
        let _ = std::fs::remove_file(sidecar_path());
        Ok(())
    }
}

/// A request counter shared by a process, so ids are unique without a clock.
#[derive(Default)]
pub struct IdSeq(Mutex<u64>);

impl IdSeq {
    pub fn next(&self) -> String {
        let mut guard = self.0.lock();
        *guard += 1;
        format!("c-{}", *guard)
    }
}
