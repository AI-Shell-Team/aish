use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::RawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::sandbox::error::{SandboxError, SandboxReason};
use crate::sandbox::ipc::protocol::{
    decode_request_line_with_claims, encode_failure_response_line, encode_success_response_line,
    ClientIdentityClaims, DecodedSandboxIpcRequest,
};
use crate::sandbox::runtime::worker::spawn_worker_process;
use crate::sandbox::types::{
    PayloadIdentity, RequestIdentity, SandboxLimits, SandboxResult, SandboxRunContext,
    SandboxRunRequest,
};
use crate::sudo::{command_contains_sudo, strip_sudo_prefix, SudoPayloadKind};

pub(crate) const DEFAULT_SANDBOX_SOCKET_PATH: &str = "/run/aish/sandbox.sock";
const DEFAULT_READ_BUFFER_BYTES: usize = 64 * 1024;
const SYSTEMD_SOCKET_ACTIVATION_FD: RawFd = 3;
const DEFAULT_SOCKET_MODE: u32 = 0o666;
const ACCEPT_TO_REQUEST_TIMEOUT_SECS: u64 = 5;
/// Linux `SO_PEERGROUPS`; the libc crate does not expose this constant.
const SO_PEERGROUPS: libc::c_int = 59;
const INITIAL_PEER_GROUP_CAPACITY: usize = 64;
const MAX_PEER_GROUPS: usize = 65_536;

#[derive(Debug, Clone)]
pub(crate) struct SandboxDaemonOptions {
    pub(crate) socket_path: PathBuf,
    pub(crate) limits: SandboxLimits,
    pub(crate) worker_program: Option<PathBuf>,
}

impl Default for SandboxDaemonOptions {
    fn default() -> Self {
        Self {
            socket_path: PathBuf::from(DEFAULT_SANDBOX_SOCKET_PATH),
            limits: SandboxLimits::default(),
            worker_program: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SandboxDaemonRequest {
    pub(crate) request: SandboxRunRequest,
    pub(crate) identity: RequestIdentity,
    pub(crate) peer_groups: Vec<u32>,
}

pub(crate) fn bind_listener(socket_path: &Path) -> Result<UnixListener, SandboxError> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
        })?;
    }

    if socket_path.exists() {
        fs::remove_file(socket_path).map_err(|error| {
            SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
        })?;
    }

    let listener = UnixListener::bind(socket_path).map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
    })?;
    set_close_on_exec(listener.as_raw_fd())?;

    let permissions = fs::Permissions::from_mode(DEFAULT_SOCKET_MODE);
    fs::set_permissions(socket_path, permissions).map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
    })?;

    Ok(listener)
}

pub(crate) fn serve_once(
    listener: &UnixListener,
    options: &SandboxDaemonOptions,
) -> Result<SandboxDaemonRequest, SandboxError> {
    let (stream, _addr) = listener.accept().map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
    })?;
    handle_stream(stream, options)
}

pub(crate) fn run_forever(options: &SandboxDaemonOptions) -> Result<(), SandboxError> {
    let (listener, socket_activated) = match activated_listener_from_env()? {
        Some(listener) => (listener, true),
        None => (bind_listener(&options.socket_path)?, false),
    };
    log_daemon_started(options, socket_activated);

    loop {
        let (stream, _addr) = listener.accept().map_err(|error| {
            SandboxError::with_details(SandboxReason::SandboxUnavailable, error.to_string())
        })?;

        let options = options.clone();
        thread::spawn(move || {
            let _ = serve_connection(stream, &options);
        });
    }
}

fn activated_listener_from_env() -> Result<Option<UnixListener>, SandboxError> {
    let use_activation = should_use_systemd_socket(
        std::env::var("LISTEN_PID").ok().as_deref(),
        std::env::var("LISTEN_FDS").ok().as_deref(),
        std::process::id(),
    )?;
    if !use_activation {
        return Ok(None);
    }

    set_close_on_exec(SYSTEMD_SOCKET_ACTIVATION_FD)?;
    let listener = unsafe { UnixListener::from_raw_fd(SYSTEMD_SOCKET_ACTIVATION_FD) };
    Ok(Some(listener))
}

/// systemd passes socket activation fds without `FD_CLOEXEC`. Mark every
/// listener close-on-exec so daemon/worker/bwrap children never inherit the
/// privileged listening socket.
fn set_close_on_exec(fd: RawFd) -> Result<(), SandboxError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(SandboxError::with_details(
            SandboxReason::SandboxUnavailable,
            format!(
                "fcntl(F_GETFD, fd={fd}) failed: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(SandboxError::with_details(
            SandboxReason::SandboxUnavailable,
            format!(
                "fcntl(F_SETFD, fd={fd}) failed: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    Ok(())
}

fn should_use_systemd_socket(
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    current_pid: u32,
) -> Result<bool, SandboxError> {
    let Some(listen_fds) = listen_fds else {
        return Ok(false);
    };
    let Some(listen_pid) = listen_pid else {
        return Ok(false);
    };

    if listen_pid.parse::<u32>().ok() != Some(current_pid) {
        return Ok(false);
    }

    let listen_fds = listen_fds.parse::<u32>().map_err(|error| {
        SandboxError::with_details(
            SandboxReason::SandboxUnavailable,
            format!("invalid LISTEN_FDS: {error}"),
        )
    })?;

    match listen_fds {
        0 => Ok(false),
        1 => Ok(true),
        value => Err(SandboxError::with_details(
            SandboxReason::SandboxUnavailable,
            format!("unsupported LISTEN_FDS={value}"),
        )),
    }
}

pub(crate) fn serve_connection(
    stream: UnixStream,
    options: &SandboxDaemonOptions,
) -> Result<SandboxDaemonRequest, SandboxError> {
    handle_stream(stream, options)
}

fn handle_stream(
    mut stream: UnixStream,
    options: &SandboxDaemonOptions,
) -> Result<SandboxDaemonRequest, SandboxError> {
    set_stream_timeouts(&stream, accept_to_request_timeout())?;

    let identity = match peer_credentials(&stream) {
        Ok(identity) => identity,
        Err(error) => {
            log_peer_credentials_failed(&error);
            if let Ok(decoded) = read_request(&mut stream, options.limits) {
                let _ = write_failure_response(
                    &mut stream,
                    &decoded.request.id,
                    &error,
                    options.limits,
                );
            }
            return Err(error);
        }
    };

    // Non-root previews must use the connecting process's actual supplementary
    // groups. Root callers choose a target identity separately, so a missing
    // SO_PEERGROUPS on an older kernel does not block their existing semantics.
    let peer_groups = match peer_groups(&stream) {
        Ok(groups) => groups,
        Err(error) if identity.uid != 0 => {
            log_peer_groups_failed(&error);
            if let Ok(decoded) = read_request(&mut stream, options.limits) {
                let _ = write_failure_response(
                    &mut stream,
                    &decoded.request.id,
                    &error,
                    options.limits,
                );
            }
            return Err(error);
        }
        Err(_) => Vec::new(),
    };

    let decoded = match read_request(&mut stream, options.limits) {
        Ok(decoded) => decoded,
        Err(error) => {
            log_bad_request(&identity, &error);
            write_failure_response(&mut stream, "", &error, options.limits)?;
            return Err(error);
        }
    };
    set_stream_timeouts(
        &stream,
        request_timeout(options.limits, decoded.request.timeout_s),
    )?;

    let raw = match execute_request_with_groups(&decoded, identity, peer_groups.clone(), options) {
        Ok(response) => {
            log_request_succeeded(&decoded.request, &identity, &response);
            encode_success_response_line(&decoded.request.id, &response, options.limits)?
        }
        Err(error) => {
            log_request_failed(&decoded.request, &identity, error.reason(), error.details());
            encode_failure_response_line(
                &decoded.request.id,
                error.reason(),
                error.details(),
                options.limits,
            )?
        }
    };
    stream.write_all(&raw).map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxIpcFailed, error.to_string())
    })?;

    Ok(SandboxDaemonRequest {
        request: decoded.request,
        identity,
        peer_groups,
    })
}

fn write_failure_response(
    stream: &mut UnixStream,
    request_id: &str,
    error: &SandboxError,
    limits: SandboxLimits,
) -> Result<(), SandboxError> {
    let raw = encode_failure_response_line(request_id, error.reason(), error.details(), limits)?;
    stream.write_all(&raw).map_err(|write_error| {
        SandboxError::with_details(SandboxReason::SandboxIpcFailed, write_error.to_string())
    })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn make_run_context(
    request: SandboxRunRequest,
    identity: RequestIdentity,
    options: &SandboxDaemonOptions,
) -> Result<SandboxRunContext, SandboxError> {
    make_run_context_with_claims(
        request,
        identity,
        Vec::new(),
        options,
        &ClientIdentityClaims::default(),
    )
}

/// Build the internal execution context and validate client identity claims
/// before command classification can downgrade a conflicting request into a
/// confirmable failure.
fn make_run_context_with_claims(
    request: SandboxRunRequest,
    identity: RequestIdentity,
    peer_groups: Vec<u32>,
    options: &SandboxDaemonOptions,
    claims: &ClientIdentityClaims,
) -> Result<SandboxRunContext, SandboxError> {
    validate_request_identity(identity)?;
    validate_client_identity_claims_independent(claims, identity)?;

    // A non-root caller's execution identity is fixed before command text is
    // inspected, so a conflicting payload claim must not turn a sudo request
    // into a confirmable "privileged preview unavailable" result.
    if identity.uid != 0 {
        validate_client_payload_claim(
            claims,
            PayloadIdentity::User {
                uid: identity.uid,
                gid: identity.gid,
            },
        )?;
    }

    let (payload_identity, resolved_command) = determine_payload_execution(&request, identity)?;
    if identity.uid == 0 {
        validate_client_payload_claim(claims, payload_identity)?;
    }

    Ok(SandboxRunContext {
        request,
        limits: options.limits,
        socket_path: Some(options.socket_path.clone()),
        request_identity: identity,
        request_groups: peer_groups,
        payload_identity,
        resolved_command,
    })
}

fn validate_request_identity(identity: RequestIdentity) -> Result<(), SandboxError> {
    if identity.pid == 0 || identity.uid == u32::MAX || identity.gid == u32::MAX {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "invalid_request_identity",
        ));
    }
    Ok(())
}

/// Decide the execution identity from the trusted peer credentials.
///
/// Command text only decides whether a request is rejected: a non-root peer
/// may never enter the privileged branch, regardless of how the sudo command
/// was written or whether its target user/group resolves. Root callers keep
/// the previous semantics.
fn determine_payload_execution(
    request: &SandboxRunRequest,
    identity: RequestIdentity,
) -> Result<(PayloadIdentity, String), SandboxError> {
    if identity.uid != 0 {
        if command_contains_sudo(&request.command) {
            return Err(SandboxError::from_reason(
                SandboxReason::PrivilegedPreviewUnavailable,
            ));
        }
        return Ok((
            PayloadIdentity::User {
                uid: identity.uid,
                gid: identity.gid,
            },
            request.command.clone(),
        ));
    }

    let stripped = strip_sudo_prefix(&request.command);
    if stripped.sudo_detected && !stripped.ok {
        return Err(SandboxError::with_details(
            SandboxReason::SandboxExecuteFailed,
            "sudo_without_command",
        ));
    }
    let payload_identity = match stripped
        .payload_kind()
        .map_err(|detail| SandboxError::with_details(SandboxReason::SandboxExecuteFailed, detail))?
    {
        SudoPayloadKind::NotSudo => PayloadIdentity::User {
            uid: identity.uid,
            gid: identity.gid,
        },
        SudoPayloadKind::Root => PayloadIdentity::Root,
        SudoPayloadKind::User { uid, gid } => PayloadIdentity::User { uid, gid },
    };
    let resolved_command = if stripped.sudo_detected {
        stripped.command
    } else {
        request.command.clone()
    };
    Ok((payload_identity, resolved_command))
}

fn validate_client_identity_claims_independent(
    claims: &ClientIdentityClaims,
    peer: RequestIdentity,
) -> Result<(), SandboxError> {
    if let Some(detail) = claims.malformed {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            detail,
        ));
    }
    if claims.request_groups_claimed {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "client_groups_not_allowed",
        ));
    }
    if let Some(uid) = claims.uid {
        if uid != peer.uid {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "client_uid_mismatch",
            ));
        }
    }
    if let Some(gid) = claims.gid {
        if gid != peer.gid {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "client_gid_mismatch",
            ));
        }
    }
    if let Some(request_identity) = claims.request_identity {
        if request_identity.pid != peer.pid
            || request_identity.uid != peer.uid
            || request_identity.gid != peer.gid
        {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "client_request_identity_mismatch",
            ));
        }
    }
    Ok(())
}

fn validate_client_payload_claim(
    claims: &ClientIdentityClaims,
    payload: PayloadIdentity,
) -> Result<(), SandboxError> {
    if let Some(claimed_payload) = claims.payload_identity {
        if !claimed_payload.matches(payload) {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "client_payload_identity_mismatch",
            ));
        }
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn validate_client_identity_claims(
    claims: &ClientIdentityClaims,
    peer: RequestIdentity,
    payload: PayloadIdentity,
) -> Result<(), SandboxError> {
    validate_client_identity_claims_independent(claims, peer)?;
    validate_client_payload_claim(claims, payload)
}

#[cfg_attr(not(test), allow(dead_code))]
fn execute_request(
    decoded: &DecodedSandboxIpcRequest,
    identity: RequestIdentity,
    options: &SandboxDaemonOptions,
) -> Result<SandboxResult, SandboxError> {
    execute_request_with_groups(decoded, identity, Vec::new(), options)
}

fn execute_request_with_groups(
    decoded: &DecodedSandboxIpcRequest,
    identity: RequestIdentity,
    peer_groups: Vec<u32>,
    options: &SandboxDaemonOptions,
) -> Result<SandboxResult, SandboxError> {
    let context = make_run_context_with_claims(
        decoded.request.clone(),
        identity,
        peer_groups,
        options,
        &decoded.identity_claims,
    )?;

    match &options.worker_program {
        Some(worker_program) => spawn_worker_process(worker_program, &context),
        None => Ok(fake_result_for(&decoded.request)),
    }
}

fn read_request(
    stream: &mut UnixStream,
    limits: SandboxLimits,
) -> Result<DecodedSandboxIpcRequest, SandboxError> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; DEFAULT_READ_BUFFER_BYTES];

    loop {
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Err(SandboxError::with_details(
                    SandboxReason::SandboxIpcTimeout,
                    error.to_string(),
                ));
            }
            Err(error) => {
                return Err(SandboxError::with_details(
                    SandboxReason::SandboxIpcFailed,
                    error.to_string(),
                ));
            }
        };
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > limits.request_bytes {
            return Err(SandboxError::from_reason(SandboxReason::RequestTooLarge));
        }
        if buf.contains(&b'\n') {
            break;
        }
    }

    decode_request_line_with_claims(&buf, limits)
}

fn accept_to_request_timeout() -> Duration {
    Duration::from_secs(ACCEPT_TO_REQUEST_TIMEOUT_SECS)
}

fn request_timeout(limits: SandboxLimits, timeout_s: f64) -> Duration {
    Duration::from_secs_f64(limits.clamp_timeout_s(timeout_s).max(0.001))
}

fn set_stream_timeouts(stream: &UnixStream, timeout: Duration) -> Result<(), SandboxError> {
    stream.set_read_timeout(Some(timeout)).map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxIpcFailed, error.to_string())
    })?;
    stream.set_write_timeout(Some(timeout)).map_err(|error| {
        SandboxError::with_details(SandboxReason::SandboxIpcFailed, error.to_string())
    })?;
    Ok(())
}

fn fake_result_for(_request: &SandboxRunRequest) -> SandboxResult {
    SandboxResult {
        exit_code: 0,
        changes: Vec::new(),
        changes_truncated: false,
    }
}

fn peer_credentials(stream: &UnixStream) -> Result<RequestIdentity, SandboxError> {
    let fd = stream.as_raw_fd();
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;

    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };

    let error = (rc != 0).then(|| std::io::Error::last_os_error().to_string());
    peer_credentials_from_result(rc, cred, len as usize, error)
}

fn peer_credentials_from_result(
    rc: libc::c_int,
    cred: libc::ucred,
    len: usize,
    last_error: Option<String>,
) -> Result<RequestIdentity, SandboxError> {
    if rc != 0 {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            format!(
                "peer_credentials_unavailable: {}",
                last_error.unwrap_or_else(|| "unknown error".to_string())
            ),
        ));
    }
    if len != std::mem::size_of::<libc::ucred>() {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "invalid_peer_credentials_length",
        ));
    }

    validate_peer_credentials(cred)
}

fn validate_peer_credentials(cred: libc::ucred) -> Result<RequestIdentity, SandboxError> {
    if cred.pid <= 0 || cred.uid == u32::MAX || cred.gid == u32::MAX {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "invalid_peer_credentials",
        ));
    }
    Ok(RequestIdentity::from_peer_credentials(
        cred.pid as u32,
        cred.uid,
        cred.gid,
    ))
}

/// Read the connecting process's supplementary groups from the same Unix
/// socket used for `SO_PEERCRED`. The kernel returns the groups captured when
/// the peer connected, so a restricted process cannot be widened to the
/// account database's full group list.
fn peer_groups(stream: &UnixStream) -> Result<Vec<u32>, SandboxError> {
    let fd = stream.as_raw_fd();
    read_peer_groups_with(|groups, len| {
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_PEERGROUPS,
                groups.as_mut_ptr() as *mut libc::c_void,
                len,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
}

fn read_peer_groups_with<F>(mut fetch: F) -> Result<Vec<u32>, SandboxError>
where
    F: FnMut(&mut [libc::gid_t], &mut libc::socklen_t) -> std::io::Result<()>,
{
    const GID_BYTES: usize = std::mem::size_of::<libc::gid_t>();
    let mut capacity = INITIAL_PEER_GROUP_CAPACITY;
    loop {
        let mut groups = vec![0 as libc::gid_t; capacity];
        let mut len = (capacity * GID_BYTES) as libc::socklen_t;
        match fetch(&mut groups, &mut len) {
            Ok(()) => {
                let bytes = len as usize;
                if bytes % GID_BYTES != 0 || bytes / GID_BYTES > groups.len() {
                    return Err(SandboxError::with_details(
                        SandboxReason::IdentityValidationFailed,
                        "invalid_peer_groups_length",
                    ));
                }
                groups.truncate(bytes / GID_BYTES);
                return normalize_peer_groups(groups);
            }
            Err(error) if error.raw_os_error() == Some(libc::ERANGE) => {
                let required = (len as usize) / GID_BYTES;
                if required > capacity && required <= MAX_PEER_GROUPS {
                    capacity = required;
                    continue;
                }
                return Err(peer_groups_error(error));
            }
            Err(error) => return Err(peer_groups_error(error)),
        }
    }
}

fn normalize_peer_groups(groups: Vec<libc::gid_t>) -> Result<Vec<u32>, SandboxError> {
    let mut out = Vec::with_capacity(groups.len());
    for gid in groups {
        let gid = u32::try_from(gid).map_err(|_| {
            SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "invalid_peer_groups",
            )
        })?;
        if gid == u32::MAX {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "invalid_peer_groups",
            ));
        }
        out.push(gid);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn peer_groups_error(error: std::io::Error) -> SandboxError {
    SandboxError::with_details(
        SandboxReason::IdentityValidationFailed,
        format!("peer_groups_unavailable: {error}"),
    )
}

fn log_peer_groups_failed(error: &SandboxError) {
    eprintln!(
        "sandboxd(pid={}) peer_groups_failed: {}",
        std::process::id(),
        error
    );
}

fn log_daemon_started(options: &SandboxDaemonOptions, socket_activated: bool) {
    eprintln!("{}", format_daemon_started_log(options, socket_activated));
}

fn log_request_succeeded(
    request: &SandboxRunRequest,
    identity: &RequestIdentity,
    result: &SandboxResult,
) {
    eprintln!(
        "{}",
        format_request_succeeded_log(request, identity, result)
    );
}

fn log_request_failed(
    request: &SandboxRunRequest,
    identity: &RequestIdentity,
    reason: SandboxReason,
    details: Option<&str>,
) {
    eprintln!(
        "{}",
        format_request_failed_log(request, identity, reason, details)
    );
}

fn log_bad_request(identity: &RequestIdentity, error: &SandboxError) {
    eprintln!("{}", format_bad_request_log(identity, error));
}

fn log_peer_credentials_failed(error: &SandboxError) {
    eprintln!(
        "sandboxd(pid={}) peer_credentials_failed: {}",
        std::process::id(),
        error
    );
}

fn format_daemon_started_log(options: &SandboxDaemonOptions, socket_activated: bool) -> String {
    format_daemon_log_message(
        format_daemon_log_header(None, None, None, None),
        DaemonLogMessage {
            state: "listen_success",
            command: None,
            cwd: None,
            repo_root: None,
            status_bits: Vec::new(),
            reason: None,
            detail: None,
            extra_lines: vec![format!(
                "  Socket: {} | activation={} | worker={}",
                options.socket_path.display(),
                socket_activated,
                options
                    .worker_program
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "fake".to_string())
            )],
        },
    )
}

fn format_request_succeeded_log(
    request: &SandboxRunRequest,
    identity: &RequestIdentity,
    result: &SandboxResult,
) -> String {
    let mut status_bits = vec![
        format!("exit_code={}", result.exit_code),
        format!("file_changes={}", result.changes.len()),
    ];
    if result.changes_truncated {
        status_bits.push("changes_truncated=true".to_string());
    }

    let extra_lines = Vec::new();

    format_daemon_log_message(
        format_daemon_log_header(
            Some(identity),
            Some(request.client_pid),
            Some(&request.id),
            None,
        ),
        DaemonLogMessage {
            state: "request_success",
            command: Some(&request.command),
            cwd: Some(request.cwd.as_path()),
            repo_root: Some(request.repo_root.as_path()),
            status_bits,
            reason: None,
            detail: None,
            extra_lines,
        },
    )
}

fn format_request_failed_log(
    request: &SandboxRunRequest,
    identity: &RequestIdentity,
    reason: SandboxReason,
    details: Option<&str>,
) -> String {
    format_daemon_log_message(
        format_daemon_log_header(
            Some(identity),
            Some(request.client_pid),
            Some(&request.id),
            None,
        ),
        DaemonLogMessage {
            state: "request_failure",
            command: Some(&request.command),
            cwd: Some(request.cwd.as_path()),
            repo_root: Some(request.repo_root.as_path()),
            status_bits: Vec::new(),
            reason: Some(reason.as_str()),
            detail: details,
            extra_lines: Vec::new(),
        },
    )
}

fn format_bad_request_log(identity: &RequestIdentity, error: &SandboxError) -> String {
    format_daemon_log_message(
        format_daemon_log_header(Some(identity), None, None, None),
        DaemonLogMessage {
            state: "request_bad_request",
            command: None,
            cwd: None,
            repo_root: None,
            status_bits: Vec::new(),
            reason: Some(error.reason().as_str()),
            detail: error.details(),
            extra_lines: Vec::new(),
        },
    )
}

fn format_daemon_log_header(
    identity: Option<&RequestIdentity>,
    client_pid: Option<u32>,
    request_id: Option<&str>,
    session: Option<&str>,
) -> String {
    let mut header = format!("sandboxd(pid={})", std::process::id());
    let mut meta = Vec::new();

    if let Some(identity) = identity {
        meta.push(format!("uid={}", identity.uid));
        meta.push(format!("gid={}", identity.gid));
        meta.push(format!("peer_pid={}", identity.pid));
    }
    if let Some(client_pid) = client_pid {
        meta.push(format!("client_pid={client_pid}"));
    }
    if let Some(request_id) = request_id {
        meta.push(format!("request_id={}", log_field(request_id)));
    }
    if let Some(session) = session {
        meta.push(format!("session={}", log_field(session)));
    }

    if !meta.is_empty() {
        header.push(' ');
        header.push_str(&meta.join(", "));
    }

    header
}

struct DaemonLogMessage<'a> {
    state: &'a str,
    command: Option<&'a str>,
    cwd: Option<&'a Path>,
    repo_root: Option<&'a Path>,
    status_bits: Vec<String>,
    reason: Option<&'a str>,
    detail: Option<&'a str>,
    extra_lines: Vec<String>,
}

fn format_daemon_log_message(header: String, message: DaemonLogMessage<'_>) -> String {
    let mut lines = vec![header];

    if let Some(command) = message.command {
        lines.push(format!("  Command: {}", log_field(command)));
    }
    if let Some(cwd) = message.cwd {
        lines.push(format!("  CWD: {}", cwd.display()));
    }
    if let Some(repo_root) = message.repo_root {
        lines.push(format!("  RepoRoot: {}", repo_root.display()));
    }

    let mut bits = vec![format!("Status: {}", message.state)];
    bits.extend(message.status_bits);
    lines.push(format!("  {}", bits.join(" | ")));

    if let Some(reason) = message.reason {
        lines.push(format!("  Reason: {}", log_field(reason)));
    }

    if let Some(detail) = message.detail {
        lines.extend(format_multiline_block("Error", detail));
    }

    lines.extend(message.extra_lines);
    lines.join("\n")
}

fn format_multiline_block(title: &str, value: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let value = value.trim_end_matches('\n');
    if value.trim().is_empty() {
        return lines;
    }

    lines.push(format!("  {title}:"));
    for raw_line in value.lines() {
        if raw_line.trim().is_empty() {
            continue;
        }
        lines.push(format!("    > {}", raw_line));
    }
    lines
}

fn log_field(value: &str) -> String {
    value.replace('\n', "\\n")
}

fn log_optional_field(value: Option<&str>) -> String {
    value.map(log_field).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::{
        bind_listener, determine_payload_execution, execute_request, format_request_succeeded_log,
        make_run_context, make_run_context_with_claims, normalize_peer_groups,
        peer_credentials_from_result, peer_groups, read_peer_groups_with, read_request,
        serve_connection, serve_once, should_use_systemd_socket, validate_client_identity_claims,
        validate_peer_credentials, SandboxDaemonOptions, DEFAULT_SOCKET_MODE,
        INITIAL_PEER_GROUP_CAPACITY,
    };
    use crate::sandbox::error::SandboxReason;
    use crate::sandbox::ipc::protocol::{
        decode_request_line_with_claims, ClientIdentityClaims, DecodedSandboxIpcRequest,
        PayloadIdentityClaim,
    };
    use crate::sandbox::types::{
        PayloadIdentity, RequestIdentity, SandboxLimits, SandboxResult, SandboxRunRequest,
    };

    #[test]
    fn serve_connection_round_trips_request_and_fake_response() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions::default();

        let handle = thread::spawn(move || serve_connection(server, &options));

        client
			.write_all(
				b"{\"id\":\"req-1\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
			)
			.unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let served = handle.join().unwrap().unwrap();
        assert_eq!(served.request.id, "req-1");
        assert_eq!(served.request.command, "echo hi");
        assert!(served.identity.pid > 0);
        assert!(buf.contains("\"ok\":true"));
        assert!(!buf.contains("stdout"));
        assert!(!buf.contains("stderr"));
    }

    #[test]
    fn serve_connection_writes_failure_for_invalid_request() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions::default();

        let handle = thread::spawn(move || serve_connection(server, &options));

        client.write_all(b"{bad json}\n").unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.reason(), SandboxReason::BadRequest);
        assert!(buf.contains("\"ok\":false"));
        assert!(buf.contains("\"reason\":\"bad_request\""));
    }

    #[test]
    fn read_request_maps_stalled_peer_to_ipc_timeout() {
        let (_client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();

        let error = read_request(&mut server, SandboxLimits::default()).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::SandboxIpcTimeout);
    }

    #[test]
    fn bind_listener_and_serve_once_accept_unix_socket_request() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("sandbox.sock");
        let options = SandboxDaemonOptions {
            socket_path: socket_path.clone(),
            limits: SandboxLimits::default(),
            worker_program: None,
        };
        let listener = bind_listener(&socket_path).unwrap();

        let thread_options = options.clone();
        let handle = thread::spawn(move || serve_once(&listener, &thread_options));

        let mut client = UnixStream::connect(&socket_path).unwrap();
        client
			.write_all(
				b"{\"id\":\"req-2\",\"command\":\"pwd\",\"cwd\":\"/tmp/repo\",\"repo_root\":\"/\",\"client_pid\":456,\"timeout_s\":15}\n",
			)
			.unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let served = handle.join().unwrap().unwrap();
        assert_eq!(served.request.id, "req-2");
        assert!(buf.contains("\"ok\":true"));

        let expected_identity = served.identity;
        let context = make_run_context(served.request, expected_identity, &options).unwrap();
        assert_eq!(context.socket_path, Some(socket_path));
        assert_eq!(context.request_identity, expected_identity);
        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User {
                uid: expected_identity.uid,
                gid: expected_identity.gid,
            }
        );
    }

    #[test]
    fn bind_listener_sets_expected_socket_mode() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("sandbox.sock");

        let _listener = bind_listener(&socket_path).unwrap();

        let mode = std::fs::metadata(&socket_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, DEFAULT_SOCKET_MODE);
    }

    #[test]
    fn serve_connection_can_spawn_worker_program_when_configured() {
        let temp = tempdir().unwrap();
        let worker_path = temp.path().join("fake-worker.sh");
        std::fs::write(
            &worker_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":true,\"result\":{\"exit_code\":0,\"changes\":[]}}\n'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();

        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };

        let handle = thread::spawn(move || serve_connection(server, &options));

        client
            .write_all(
                b"{\"id\":\"req-3\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
            )
            .unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let served = handle.join().unwrap().unwrap();
        assert_eq!(served.request.id, "req-3");
        assert!(buf.contains("\"ok\":true"));
        assert!(!buf.contains("stdout"));
        assert!(!buf.contains("stderr"));
    }

    #[test]
    fn serve_connection_drops_worker_stdio_fields() {
        let temp = tempdir().unwrap();
        let worker_path = temp.path().join("leaky-worker.sh");
        std::fs::write(
            &worker_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"ok\":true,\"result\":{\"exit_code\":0,\"stdout\":\"root:!:secret\",\"stderr\":\"leak\",\"changes\":[{\"path\":\"/etc/aish-acceptance\",\"kind\":\"created\"}],\"stdout_truncated\":true,\"stderr_truncated\":true}}'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();

        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };

        let handle = thread::spawn(move || serve_connection(server, &options));

        client
            .write_all(
                b"{\"id\":\"req-stdio\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
            )
            .unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let served = handle.join().unwrap().unwrap();
        assert_eq!(served.request.id, "req-stdio");
        assert!(buf.contains("\"ok\":true"));
        assert!(buf.contains("\"exit_code\":0"));
        assert!(buf.contains("/etc/aish-acceptance"));
        assert!(!buf.contains("root:!:secret"));
        assert!(!buf.contains("leak"));
        assert!(!buf.contains("stdout"));
        assert!(!buf.contains("stderr"));
    }

    #[test]
    fn serve_connection_writes_failure_when_worker_execution_fails() {
        let temp = tempdir().unwrap();
        let worker_path = temp.path().join("failing-worker.sh");
        std::fs::write(
            &worker_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":false,\"reason\":\"sandbox_unavailable\",\"error\":\"missing caps\"}\n'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();

        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };

        let handle = thread::spawn(move || serve_connection(server, &options));

        client
            .write_all(
                b"{\"id\":\"req-4\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
            )
            .unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);

        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let served = handle.join().unwrap().unwrap();
        assert_eq!(served.request.id, "req-4");
        assert!(buf.contains("\"id\":\"req-4\""));
        assert!(buf.contains("\"ok\":false"));
        assert!(buf.contains("\"reason\":\"sandbox_unavailable\""));
        assert!(buf.contains("missing caps"));
    }

    #[test]
    fn listeners_are_marked_close_on_exec() {
        let temp = tempdir().unwrap();
        let socket_path = temp.path().join("sandbox.sock");
        let listener = bind_listener(&socket_path).unwrap();
        let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    #[test]
    fn systemd_socket_activation_env_is_strictly_scoped_to_current_process() {
        let pid = std::process::id();

        assert!(!should_use_systemd_socket(None, Some("1"), pid).unwrap());
        assert!(!should_use_systemd_socket(Some("999999"), Some("1"), pid).unwrap());
        assert!(!should_use_systemd_socket(Some(&pid.to_string()), Some("0"), pid).unwrap());
        assert!(should_use_systemd_socket(Some(&pid.to_string()), Some("1"), pid).unwrap());

        let error = should_use_systemd_socket(Some(&pid.to_string()), Some("2"), pid).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::SandboxUnavailable);
    }

    fn run_request(command: &str) -> SandboxRunRequest {
        SandboxRunRequest {
            id: "req-authz".to_string(),
            command: command.to_string(),
            cwd: PathBuf::from("/tmp"),
            repo_root: PathBuf::from("/"),
            client_pid: 123,
            timeout_s: 12.0,
        }
    }

    fn decoded_request_with_claims(
        command: &str,
        claims: ClientIdentityClaims,
    ) -> DecodedSandboxIpcRequest {
        DecodedSandboxIpcRequest {
            request: run_request(command),
            identity_claims: claims,
        }
    }

    #[test]
    fn non_root_plain_command_gets_peer_identity() {
        let identity = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        let context = make_run_context(
            run_request("echo hi"),
            identity,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();

        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001
            }
        );
        assert_eq!(context.resolved_command, "echo hi");
        assert_eq!(context.request_identity, identity);
    }

    #[test]
    fn non_root_sudo_forms_are_rejected_before_identity_lookup() {
        let identity = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        for command in [
            "sudo id",
            "sudo -u root id",
            "sudo -u 65534 id",
            "sudo -g root id",
            "sudo -u",
            "sudo -u aish-no-such-user-xyz id",
            "  sudo id",
            "/usr/bin/sudo id",
            "echo hi && sudo cat /etc/shadow",
            "bash -c 'sudo id'",
        ] {
            let error = determine_payload_execution(&run_request(command), identity).unwrap_err();
            assert_eq!(
                error.reason(),
                SandboxReason::PrivilegedPreviewUnavailable,
                "command={command}"
            );
        }
    }

    #[test]
    fn non_root_sudo_rejection_does_not_start_worker() {
        let temp = tempdir().unwrap();
        let marker = temp.path().join("worker-started");
        let worker_path = temp.path().join("marker-worker.sh");
        std::fs::write(
            &worker_path,
            format!(
                "#!/bin/sh\ntouch '{}'\ncat >/dev/null\nprintf '{{\"ok\":true,\"result\":{{\"exit_code\":0,\"changes\":[]}}}}'\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };

        let error = execute_request(
            &decoded_request_with_claims("sudo id", ClientIdentityClaims::default()),
            RequestIdentity::from_peer_credentials(123, 1000, 1001),
            &options,
        )
        .unwrap_err();

        assert_eq!(error.reason(), SandboxReason::PrivilegedPreviewUnavailable);
        assert!(!marker.exists(), "worker must not start for rejected sudo");
    }

    #[test]
    fn root_caller_preserves_existing_identity_semantics() {
        let root = RequestIdentity::from_peer_credentials(1, 0, 0);

        let context = make_run_context(
            run_request("echo hi"),
            root,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();
        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User { uid: 0, gid: 0 }
        );
        assert_eq!(context.resolved_command, "echo hi");

        let context = make_run_context(
            run_request("sudo echo hi"),
            root,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();
        assert_eq!(context.payload_identity, PayloadIdentity::Root);
        assert_eq!(context.resolved_command, "echo hi");

        let context = make_run_context(
            run_request("sudo -u 65534 echo hi"),
            root,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();
        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User {
                uid: 65534,
                gid: 65534
            }
        );
        assert_eq!(context.resolved_command, "echo hi");

        let unknown = make_run_context(
            run_request("sudo -u aish-no-such-user-xyz id"),
            root,
            &SandboxDaemonOptions::default(),
        )
        .unwrap_err();
        assert_eq!(unknown.reason(), SandboxReason::SandboxExecuteFailed);
        assert_eq!(unknown.details(), Some("sudo_unknown_user"));

        let incomplete = make_run_context(
            run_request("sudo -u root"),
            root,
            &SandboxDaemonOptions::default(),
        )
        .unwrap_err();
        assert_eq!(incomplete.reason(), SandboxReason::SandboxExecuteFailed);
        assert_eq!(incomplete.details(), Some("sudo_without_command"));
    }

    #[test]
    fn request_body_identity_fields_conflicting_with_peer_are_rejected() {
        let peer = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        let payload = PayloadIdentity::User {
            uid: 1000,
            gid: 1001,
        };
        let cases = [
            (
                ClientIdentityClaims {
                    uid: Some(0),
                    ..Default::default()
                },
                "client_uid_mismatch",
            ),
            (
                ClientIdentityClaims {
                    gid: Some(0),
                    ..Default::default()
                },
                "client_gid_mismatch",
            ),
            (
                ClientIdentityClaims {
                    payload_identity: Some(PayloadIdentityClaim::Root),
                    ..Default::default()
                },
                "client_payload_identity_mismatch",
            ),
            (
                ClientIdentityClaims {
                    request_identity: Some(RequestIdentity::from_peer_credentials(123, 0, 1001)),
                    ..Default::default()
                },
                "client_request_identity_mismatch",
            ),
            (
                ClientIdentityClaims {
                    malformed: Some("invalid_payload_identity_claim"),
                    ..Default::default()
                },
                "invalid_payload_identity_claim",
            ),
            (
                ClientIdentityClaims {
                    request_groups_claimed: true,
                    ..Default::default()
                },
                "client_groups_not_allowed",
            ),
        ];

        for (claims, expected) in cases {
            let error = validate_client_identity_claims(&claims, peer, payload).unwrap_err();
            assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
            assert_eq!(error.details(), Some(expected));
        }

        // Matching claims are accepted, but never used to select identity.
        let matching = ClientIdentityClaims {
            uid: Some(1000),
            gid: Some(1001),
            request_identity: Some(peer),
            payload_identity: Some(PayloadIdentityClaim::User {
                uid: 1000,
                gid: 1001,
            }),
            request_groups_claimed: false,
            malformed: None,
        };
        validate_client_identity_claims(&matching, peer, payload).unwrap();
    }

    #[test]
    fn request_body_identity_fields_cannot_override_peer_credentials() {
        let raw = b"{\"id\":\"req-1\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":1,\"timeout_s\":5,\"uid\":0,\"gid\":0,\"payload_identity\":\"root\",\"request_identity\":{\"pid\":1,\"uid\":0,\"gid\":0}}\n";
        let decoded = decode_request_line_with_claims(raw, SandboxLimits::default()).unwrap();
        let peer = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        let context = make_run_context(
            decoded.request.clone(),
            peer,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();
        let error = validate_client_identity_claims(
            &decoded.identity_claims,
            peer,
            context.payload_identity,
        )
        .unwrap_err();

        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001
            }
        );
    }

    #[test]
    fn invalid_peer_credentials_are_rejected() {
        let invalid = libc::ucred {
            pid: 0,
            uid: 1000,
            gid: 1000,
        };
        let error = validate_peer_credentials(invalid).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);

        let invalid_backend = libc::ucred {
            pid: 123,
            uid: u32::MAX,
            gid: 1000,
        };
        let error = validate_peer_credentials(invalid_backend).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
    }

    #[test]
    fn peer_credentials_read_failure_and_bad_length_are_identity_errors() {
        let valid_cred = libc::ucred {
            pid: 123,
            uid: 1000,
            gid: 1000,
        };
        let error = peer_credentials_from_result(
            -1,
            valid_cred,
            std::mem::size_of::<libc::ucred>(),
            Some("socket error".to_string()),
        )
        .unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert!(error
            .details()
            .is_some_and(|details| details.contains("peer_credentials_unavailable")));

        let error = peer_credentials_from_result(
            0,
            valid_cred,
            std::mem::size_of::<libc::ucred>() - 1,
            None,
        )
        .unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("invalid_peer_credentials_length"));
    }

    #[test]
    fn undetected_sudo_text_still_gets_peer_identity() {
        let identity = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        // Dynamic command substitution hides `sudo` from static text scanning;
        // authorization must still be bounded by the peer identity.
        let context = make_run_context(
            run_request("$(echo sudo) id"),
            identity,
            &SandboxDaemonOptions::default(),
        )
        .unwrap();

        assert_eq!(
            context.payload_identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001
            }
        );
        assert_eq!(context.resolved_command, "$(echo sudo) id");
    }

    #[test]
    fn make_run_context_rejects_invalid_peer_identity() {
        let invalid = RequestIdentity::from_peer_credentials(0, 1000, 1000);
        let error = make_run_context(
            run_request("echo hi"),
            invalid,
            &SandboxDaemonOptions::default(),
        )
        .unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
    }

    #[test]
    fn serve_connection_returns_privileged_preview_unavailable_on_wire() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions::default();
        let handle = thread::spawn(move || serve_connection(server, &options));

        client
            .write_all(
                b"{\"id\":\"req-sec\",\"command\":\"sudo id\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
            )
            .unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);
        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();
        let _ = handle.join().unwrap();

        if unsafe { libc::geteuid() } == 0 {
            // A root peer keeps the previous root-caller semantics.
            assert!(buf.contains("\"ok\":true"), "{buf}");
        } else {
            assert!(
                buf.contains("\"reason\":\"privileged_preview_unavailable\""),
                "{buf}"
            );
            assert!(!buf.contains("\"ok\":true"), "{buf}");
        }
    }

    #[test]
    fn serve_connection_rejects_conflicting_identity_claims_on_wire() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions::default();
        let handle = thread::spawn(move || serve_connection(server, &options));

        let actual_uid = unsafe { libc::geteuid() };
        let conflicting_uid = if actual_uid == 0 { 1000 } else { 0 };
        let body = format!(
            "{{\"id\":\"req-claim\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12,\"uid\":{conflicting_uid},\"payload_identity\":\"root\"}}\n"
        );
        client.write_all(body.as_bytes()).unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);
        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();
        let _ = handle.join().unwrap();

        assert!(
            buf.contains("\"reason\":\"identity_validation_failed\""),
            "{buf}"
        );
        assert!(buf.contains("client_uid_mismatch"), "{buf}");
    }

    #[test]
    fn serve_connection_writes_worker_security_reason_without_rewriting() {
        let temp = tempdir().unwrap();
        let worker_path = temp.path().join("failing-worker.sh");
        std::fs::write(
            &worker_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":false,\"reason\":\"privilege_drop_failed\",\"error\":\"groups_mismatch\"}\n'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();

        let (mut client, server) = UnixStream::pair().unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };
        let handle = thread::spawn(move || serve_connection(server, &options));

        client
            .write_all(
                b"{\"id\":\"req-drop\",\"command\":\"echo hi\",\"cwd\":\"/tmp\",\"repo_root\":\"/\",\"client_pid\":123,\"timeout_s\":12}\n",
            )
            .unwrap();
        let _ = client.shutdown(std::net::Shutdown::Write);
        let mut buf = String::new();
        client.read_to_string(&mut buf).unwrap();

        let _ = handle.join().unwrap().unwrap();
        assert!(buf.contains("\"reason\":\"privilege_drop_failed\""));
        assert!(buf.contains("groups_mismatch"));
        assert!(!buf.contains("sandbox_unavailable"));
    }

    #[test]
    fn concurrent_connections_keep_identity_isolated() {
        let root = RequestIdentity::from_peer_credentials(1, 0, 0);
        let user = RequestIdentity::from_peer_credentials(2, 1000, 1000);
        let temp = tempdir().unwrap();
        let worker_path = temp.path().join("sleepy-worker.sh");
        std::fs::write(
            &worker_path,
            "#!/bin/sh\ncat >/dev/null\nsleep 0.05\nprintf '{\"ok\":true,\"result\":{\"exit_code\":0,\"changes\":[]}}'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&worker_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&worker_path, perms).unwrap();
        let options = SandboxDaemonOptions {
            socket_path: temp.path().join("sandbox.sock"),
            limits: SandboxLimits::default(),
            worker_program: Some(worker_path),
        };

        let root_context = make_run_context(run_request("sudo id"), root, &options).unwrap();
        let user_context = make_run_context(run_request("echo hi"), user, &options).unwrap();
        assert_eq!(root_context.payload_identity, PayloadIdentity::Root);
        assert_eq!(
            user_context.payload_identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1000
            }
        );

        let root_handle = {
            let options = options.clone();
            thread::spawn(move || {
                execute_request(
                    &decoded_request_with_claims("sudo id", ClientIdentityClaims::default()),
                    root,
                    &options,
                )
            })
        };
        let user_handle = {
            let options = options.clone();
            thread::spawn(move || {
                execute_request(
                    &decoded_request_with_claims("echo hi", ClientIdentityClaims::default()),
                    user,
                    &options,
                )
            })
        };
        assert!(root_handle.join().unwrap().is_ok());
        assert!(user_handle.join().unwrap().is_ok());
    }

    #[test]
    fn peer_groups_reads_actual_process_groups() {
        let (_client, server) = UnixStream::pair().unwrap();
        let groups = peer_groups(&server).unwrap();

        let mut raw = vec![0 as libc::gid_t; 256];
        let count = unsafe { libc::getgroups(raw.len() as libc::c_int, raw.as_mut_ptr()) };
        assert!(count >= 0);
        let mut expected: Vec<u32> = raw[..count as usize]
            .iter()
            .map(|gid| *gid as u32)
            .collect();
        expected.sort_unstable();
        expected.dedup();

        assert_eq!(groups, expected);
    }

    #[test]
    fn read_peer_groups_handles_empty_long_and_failed_results() {
        // Empty group set.
        let empty = read_peer_groups_with(|_buf, len| {
            *len = 0;
            Ok(())
        })
        .unwrap();
        assert!(empty.is_empty());

        // Buffer too small: ERANGE reports the required length, then retry.
        let mut calls = 0;
        let long = read_peer_groups_with(|buf, len| {
            calls += 1;
            let wanted = 80usize;
            if buf.len() < wanted {
                *len = (wanted * std::mem::size_of::<libc::gid_t>()) as libc::socklen_t;
                return Err(std::io::Error::from_raw_os_error(libc::ERANGE));
            }
            for (index, slot) in buf.iter_mut().take(wanted).enumerate() {
                *slot = (100 + index) as libc::gid_t;
            }
            *len = (wanted * std::mem::size_of::<libc::gid_t>()) as libc::socklen_t;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(long.len(), 80);
        assert_eq!(long[0], 100);
        assert_eq!(long[79], 179);

        // Unsupported socket option: explicit identity failure.
        let error = read_peer_groups_with(|_buf, _len| {
            Err(std::io::Error::from_raw_os_error(libc::ENOPROTOOPT))
        })
        .unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert!(error
            .details()
            .is_some_and(|details| details.starts_with("peer_groups_unavailable")));

        // Malformed kernel length and invalid gid sentinel.
        let error = read_peer_groups_with(|_buf, len| {
            *len = (INITIAL_PEER_GROUP_CAPACITY as libc::socklen_t + 1)
                * std::mem::size_of::<libc::gid_t>() as libc::socklen_t;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.details(), Some("invalid_peer_groups_length"));

        let error = normalize_peer_groups(vec![u32::MAX]).unwrap_err();
        assert_eq!(error.details(), Some("invalid_peer_groups"));
    }

    #[test]
    fn run_context_carries_kernel_peer_groups() {
        let peer = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        let options = SandboxDaemonOptions::default();
        let context = make_run_context_with_claims(
            run_request("echo hi"),
            peer,
            vec![7, 27, 100],
            &options,
            &ClientIdentityClaims::default(),
        )
        .unwrap();

        assert_eq!(context.request_groups, vec![7, 27, 100]);
    }

    #[test]
    fn conflicting_claims_beat_privileged_preview_unavailability() {
        let peer = RequestIdentity::from_peer_credentials(123, 1000, 1001);
        let options = SandboxDaemonOptions::default();

        let plain_sudo = decoded_request_with_claims("sudo id", ClientIdentityClaims::default());
        let error = execute_request(&plain_sudo, peer, &options).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::PrivilegedPreviewUnavailable);

        let uid_conflict = decoded_request_with_claims(
            "sudo id",
            ClientIdentityClaims {
                uid: Some(0),
                ..Default::default()
            },
        );
        let error = execute_request(&uid_conflict, peer, &options).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("client_uid_mismatch"));

        let payload_conflict = decoded_request_with_claims(
            "sudo id",
            ClientIdentityClaims {
                payload_identity: Some(PayloadIdentityClaim::Root),
                ..Default::default()
            },
        );
        let error = execute_request(&payload_conflict, peer, &options).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("client_payload_identity_mismatch"));

        let groups_conflict = decoded_request_with_claims(
            "sudo id",
            ClientIdentityClaims {
                request_groups_claimed: true,
                ..Default::default()
            },
        );
        let error = execute_request(&groups_conflict, peer, &options).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("client_groups_not_allowed"));
    }

    #[test]
    fn request_success_log_uses_structured_multiline_format() {
        let request = SandboxRunRequest {
            id: "req-structured".to_string(),
            command: "echo hi".to_string(),
            cwd: PathBuf::from("/tmp/repo"),
            repo_root: PathBuf::from("/"),
            client_pid: 456,
            timeout_s: 12.0,
        };
        let identity = RequestIdentity::from_peer_credentials(123, 1000, 1000);
        let result = SandboxResult {
            exit_code: 0,
            changes: Vec::new(),
            changes_truncated: false,
        };

        let log = format_request_succeeded_log(&request, &identity, &result);

        assert!(log.contains("sandboxd(pid="));
        assert!(log.contains("uid=1000, gid=1000, peer_pid=123, client_pid=456"));
        assert!(log.contains("request_id=req-structured"));
        assert!(log.contains("  Command: echo hi"));
        assert!(log.contains("  CWD: /tmp/repo"));
        assert!(log.contains("  RepoRoot: /"));
        assert!(log.contains("  Status: request_success | exit_code=0 | file_changes=0"));
        assert!(!log.contains("STDERR"));
        assert!(!log.contains("warning: sample stderr"));
    }
}
