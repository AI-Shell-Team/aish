//! Session file registry and discovery helpers for PTY daemons.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use aish_core::{AishError, Result};

use crate::daemon_protocol as proto;
use crate::daemon_protocol::Frame;

/// Session metadata persisted alongside the PTY.
#[derive(Debug, Clone)]
pub struct DaemonSessionInfo {
    pub session_id: String,
    pub socket_path: PathBuf,
    pub daemon_pid: u32,
    pub child_pid: u32,
    pub started_at: u64,
    pub cwd: String,
    pub model: Option<String>,
    pub api_base: Option<String>,
    /// Optional user-defined name for the session.
    pub name: Option<String>,
    /// Description of the current input controller, if any (set by the
    /// daemon on role changes; absent in session files predating this).
    pub controller: Option<String>,
    /// True when the previous controller disconnected (role transfer is
    /// pending until a new client claims).
    pub controller_stale: bool,
}

/// Get the directory for PTY session files.
pub fn pty_session_dir() -> Result<PathBuf> {
    let base = dirs::data_local_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
        .ok_or_else(|| AishError::Pty("cannot determine data directory".into()))?;
    let dir = base.join("aish").join("pty-sessions");
    Ok(dir)
}

/// Get the socket directory (prefers XDG_RUNTIME_DIR).
/// Validates ownership on /tmp fallback to prevent symlink attacks.
pub fn pty_socket_dir() -> Result<PathBuf> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        // SAFETY: [Category 8 — FFI] `getuid()` never fails (always returns
        // the real UID of the calling process) and has no UB surface.
        .unwrap_or_else(|_| PathBuf::from(format!("/tmp/aish-{}", unsafe { libc::getuid() })));
    let socket_dir = dir.join("aish");

    // For /tmp fallback, verify directory ownership and permissions
    if !std::path::Path::new(&dir).starts_with("/run/user") {
        if let Ok(meta) = std::fs::metadata(&dir) {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: [Category 8 — FFI] `getuid()` — see above, never fails.
            let uid = unsafe { libc::getuid() };
            if meta.uid() != uid {
                return Err(AishError::Pty(format!(
                    "socket dir {:?} not owned by uid {} (owned by {})",
                    dir,
                    uid,
                    meta.uid()
                )));
            }
            if meta.mode() & 0o077 != 0 {
                return Err(AishError::Pty(format!(
                    "socket dir {:?} is group/world accessible (mode {:o})",
                    dir,
                    meta.mode()
                )));
            }
        }
    }

    Ok(socket_dir)
}

/// Write a session metadata file for client discovery.
pub(super) fn write_session_file(info: &DaemonSessionInfo) {
    let dir = match pty_session_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{}.json", info.session_id));
    // SAFETY: [Category 8 — FFI] `getuid()` — see `pty_socket_dir` above.
    let uid = unsafe { libc::getuid() };
    let mut json = serde_json::json!({
        "session_uuid": info.session_id,
        "socket_path": info.socket_path.to_string_lossy(),
        "daemon_pid": info.daemon_pid,
        "child_pid": info.child_pid,
        "started_at": info.started_at,
        "owner_uid": uid,
        "cwd": info.cwd,
        "model": info.model,
        "api_base": info.api_base,
        "name": info.name,
    });
    // Controller fields; updated in place by update_controller_state.
    if let Some(obj) = json.as_object_mut() {
        obj.insert("controller".to_string(), serde_json::Value::Null);
        obj.insert(
            "controller_stale".to_string(),
            serde_json::Value::Bool(false),
        );
    }
    if std::fs::write(
        &path,
        serde_json::to_string_pretty(&json).unwrap_or_default(),
    )
    .is_ok()
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Remove session file on exit.
/// Best-effort audit trail for role changes. Appends to a per-session
/// log file in the sessions dir; failures never affect the session.
pub(super) fn audit_role_event(session_id: &str, event: &str, detail: &str) {
    let dir = match pty_session_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let path = dir.join(format!("{session_id}.role-audit.log"));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write as _;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{now}\t{event}\t{detail}");
    }
}

/// Update the controller fields in the session JSON in place, so remote
/// list commands can answer "who is in control". Best-effort.
pub(super) fn update_controller_state(session_id: &str, controller: Option<&str>, stale: bool) {
    let dir = match pty_session_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let path = dir.join(format!("{session_id}.json"));
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return;
    };
    if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "controller".to_string(),
            controller.map(String::from).into(),
        );
        obj.insert(
            "controller_stale".to_string(),
            serde_json::Value::Bool(stale),
        );
    }
    let _ = std::fs::write(
        &path,
        serde_json::to_string_pretty(&json).unwrap_or_default(),
    );
}

pub(super) fn remove_session_file(session_id: &str) {
    let dir = match pty_session_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let path = dir.join(format!("{session_id}.json"));
    let _ = std::fs::remove_file(&path);
}

/// Set or clear the user-defined name of a live session.
///
/// `name` is an empty string to clear the name, or a non-empty string to set
/// it. The name is persisted into the session JSON file so it survives
/// `aish` restarts and is shown by `live-sessions`, the attach picker, and
/// `kill`.
///
/// Returns `Err` if the session file cannot be found, read, or written.
pub fn rename_session(session_id: &str, name: &str) -> Result<()> {
    let dir = pty_session_dir()?;
    let path = dir.join(format!("{session_id}.json"));
    let content = std::fs::read_to_string(&path)
        .map_err(|e| AishError::Pty(format!("read session file: {e}")))?;
    let mut json: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| AishError::Pty(format!("parse session file: {e}")))?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        if let Some(obj) = json.as_object_mut() {
            obj.remove("name");
        }
    } else if let Some(obj) = json.as_object_mut() {
        obj.insert(
            "name".to_string(),
            serde_json::Value::String(trimmed.to_string()),
        );
    }
    let pretty = serde_json::to_string_pretty(&json).unwrap_or_default();
    std::fs::write(&path, pretty)
        .map_err(|e| AishError::Pty(format!("write session file: {e}")))?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Check if a daemon process is alive by PID (non-perturbing, does not
/// trigger the daemon's accept/handshake logic).
pub(super) fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // kill(pid, 0) returns 0 if the process exists, -1 otherwise.
    // SAFETY: [Category 8 — FFI] `kill(pid, 0)` sends no signal — it only
    // checks process existence. `pid` is non-zero (guarded above). ESRCH
    // (process gone) is reported via return value, not UB.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Check if a daemon is alive by testing its socket. Note: this connects
/// to the socket and triggers the daemon's accept logic. Prefer
/// `is_pid_alive` for discovery probes.
pub fn check_daemon_alive(socket_path: &Path) -> bool {
    UnixStream::connect(socket_path).is_ok()
}

/// Discover all active PTY sessions.
pub fn discover_sessions() -> Vec<DaemonSessionInfo> {
    let dir = match pty_session_dir() {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };

    let mut sessions = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                    let socket_path = json
                        .get("socket_path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let socket_path = PathBuf::from(socket_path);

                    let daemon_pid =
                        json.get("daemon_pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;

                    // Check if daemon is still alive via PID (non-perturbing)
                    if is_pid_alive(daemon_pid) {
                        sessions.push(DaemonSessionInfo {
                            session_id: json
                                .get("session_uuid")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            socket_path,
                            daemon_pid,
                            child_pid: json.get("child_pid").and_then(|v| v.as_u64()).unwrap_or(0)
                                as u32,
                            started_at: json
                                .get("started_at")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            cwd: json
                                .get("cwd")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            model: json.get("model").and_then(|v| v.as_str()).map(String::from),
                            api_base: json
                                .get("api_base")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            name: json.get("name").and_then(|v| v.as_str()).map(String::from),
                            controller: json
                                .get("controller")
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            controller_stale: json
                                .get("controller_stale")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false),
                        });
                    } else {
                        // Stale session file, clean up
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
    sessions
}

/// Kill a daemon session by sending KillSession to its socket.
pub fn kill_session(socket_path: &Path) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| AishError::Pty(format!("connect to daemon: {e}")))?;

    let frame = Frame::kill_session();
    let encoded = proto::encode_frame(&frame);
    stream
        .write_all(&encoded)
        .map_err(|e| AishError::Pty(format!("send kill: {e}")))?;

    Ok(())
}
