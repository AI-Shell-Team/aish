use std::ffi::CStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::sandbox::error::{SandboxError, SandboxReason};
use crate::sandbox::runtime::collect::collect_changes;
use crate::sandbox::runtime::executor::SandboxRunGuard;
use crate::sandbox::runtime::mount::MountExecutor;
use crate::sandbox::runtime::overlay::{
    read_host_mount_points_under, setup_overlay_plan, OverlayPlan, OverlayPlanBuilder,
    OverlayStrategy,
};
use crate::sandbox::types::{PayloadIdentity, SandboxDeadline, SandboxResult, SandboxRunContext};
use crate::sudo::command_contains_sudo;

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const BASH_PATH: &str = "/usr/bin/bash";
const SETPRIV_PATH: &str = "/usr/bin/setpriv";
const SINGLE_REPO_RUNTIME_BIND_ROOTS: [&str; 5] = ["/usr", "/bin", "/lib", "/lib64", "/etc"];

pub(crate) const PRIVDROP_GUARD_START_MARKER: &str = "AISH_SANDBOX_GUARD_START";
pub(crate) const PRIVDROP_GUARD_FAIL_PREFIX: &str = "AISH_SANDBOX_GUARD_FAIL:";
pub(crate) const PRIVDROP_WRAPPER_DONE_PREFIX: &str = "AISH_SANDBOX_WRAPPER_DONE:";

const PRIVDROP_GUARD_SCRIPT: &str = r#"fail() { printf 'AISH_SANDBOX_GUARD_FAIL:%s\n' "$1" >&2; exit 125; }
want_uid=$1
want_gid=$2
want_groups=$3
cmd=$4
printf 'AISH_SANDBOX_GUARD_START\n' >&2
declare -A st=()
while IFS=: read -r key value; do
  value="${value#"${value%%[![:space:]]*}"}"
  value="${value%"${value##*[![:space:]]}"}"
  value="${value//$'\t'/ }"
  st[$key]=$value
done < /proc/self/status
check_four() {
  local name=$1 expected=$2
  local -a parts=()
  read -r -a parts <<< "${st[$name]:-}"
  [ "${#parts[@]}" -eq 4 ] || fail "${name,,}_missing"
  local part
  for part in "${parts[@]}"; do
    [ "$part" = "$expected" ] || fail "${name,,}_mismatch"
  done
}
check_four Uid "$want_uid"
check_four Gid "$want_gid"
[[ "${st[NoNewPrivs]:-}" = "1" ]] || fail "no_new_privs"
for name in CapInh CapPrm CapEff CapAmb CapBnd; do
  [[ "${st[$name]:-}" =~ ^0+$ ]] || fail "${name,,}"
done
if [ "$want_groups" = "-" ]; then
  [ -z "${st[Groups]:-}" ] || fail "groups_mismatch"
else
  want_groups="${want_groups//,/ }"
  [ "${st[Groups]:-}" = "$want_groups" ] || fail "groups_mismatch"
fi
for fd in /proc/self/fd/*; do
  case "${fd##*/}" in
    0|1|2) ;;
    *) [ -e "$fd" ] && fail "unexpected_fd_${fd##*/}" ;;
  esac
done
exec /usr/bin/bash -lc "$cmd"
"#;

const PRIVDROP_WRAPPER_SCRIPT: &str = r#"uid=$1
gid=$2
groups=$3
guard=$4
cmd=$5
if [ "$groups" = "-" ]; then
  group_args=(--clear-groups)
else
  group_args=(--groups "$groups")
fi
/usr/bin/setpriv --reuid "$uid" --regid "$gid" "${group_args[@]}" --inh-caps=-all --ambient-caps=-all --bounding-set=-all --nnp /usr/bin/bash --noprofile --norc -c "$guard" aish-sandbox-guard "$uid" "$gid" "$groups" "$cmd"
status=$?
printf 'AISH_SANDBOX_WRAPPER_DONE:%s\n' "$status" >&2
exit "$status"
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PayloadCommand {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SandboxWorkerSuccessResponse {
    ok: bool,
    result: SandboxResult,
}

#[derive(Debug, Serialize)]
struct SandboxWorkerFailureResponse {
    ok: bool,
    reason: SandboxReason,
    error: String,
}

#[derive(Debug, Deserialize)]
struct RawSandboxWorkerResponse {
    ok: Option<bool>,
    result: Option<SandboxResult>,
    reason: Option<String>,
    error: Option<String>,
}

#[derive(Debug)]
struct TruncatedOutput {
    text: String,
    truncated: bool,
}

#[derive(Debug)]
struct ProcessOutput {
    exit_status: ExitStatus,
    stdout: TruncatedOutput,
    stderr: TruncatedOutput,
}

#[derive(Debug)]
struct ResolvedPayloadExecution {
    command: String,
    payload_identity: PayloadIdentity,
    /// Supplementary groups for a non-root payload; empty for root callers,
    /// whose target-user semantics stay separate.
    payload_groups: Vec<u32>,
}

pub(crate) trait WorkerRuntime {
    fn prepare_mount_namespace(&self) -> Result<(), SandboxError>;

    fn host_submounts(&self, repo_root: &Path) -> Vec<PathBuf>;

    fn mount_executor(&self) -> MountExecutor;

    fn spawn_payload(&self, command: &PayloadCommand) -> Result<Child, SandboxError>;
}

#[derive(Default, Clone)]
pub(crate) struct SystemWorkerRuntime;

impl WorkerRuntime for SystemWorkerRuntime {
    fn prepare_mount_namespace(&self) -> Result<(), SandboxError> {
        let unshare_rc = unsafe { libc::unshare(libc::CLONE_NEWNS) };
        if unshare_rc != 0 {
            return Err(SandboxError::with_details(
                SandboxReason::SandboxUnavailable,
                std::io::Error::last_os_error().to_string(),
            ));
        }

        let root = std::ffi::CString::new("/").expect("static path");
        let remount_rc = unsafe {
            libc::mount(
                std::ptr::null(),
                root.as_ptr(),
                std::ptr::null(),
                (libc::MS_REC | libc::MS_PRIVATE) as libc::c_ulong,
                std::ptr::null(),
            )
        };
        if remount_rc != 0 {
            return Err(SandboxError::with_details(
                SandboxReason::SandboxUnavailable,
                std::io::Error::last_os_error().to_string(),
            ));
        }

        Ok(())
    }

    fn host_submounts(&self, repo_root: &Path) -> Vec<PathBuf> {
        read_host_mount_points_under(repo_root)
    }

    fn mount_executor(&self) -> MountExecutor {
        MountExecutor::system()
    }

    fn spawn_payload(&self, command: &PayloadCommand) -> Result<Child, SandboxError> {
        let mut child = std::process::Command::new(&command.program);
        child
            .args(&command.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        child.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SandboxError::with_details(SandboxReason::CommandNotFound, command.program.clone())
            } else {
                SandboxError::with_details(SandboxReason::SandboxExecuteFailed, error.to_string())
            }
        })
    }
}

pub(crate) fn execute_worker_context(
    context: &SandboxRunContext,
) -> Result<SandboxResult, SandboxError> {
    execute_worker_context_with_runtime(context, &SystemWorkerRuntime)
}

pub(crate) fn execute_worker_context_with_runtime(
    context: &SandboxRunContext,
    runtime: &impl WorkerRuntime,
) -> Result<SandboxResult, SandboxError> {
    let resolved = resolve_payload_execution(context)?;
    let temp_root = create_temp_root()?;
    let mut run_guard = SandboxRunGuard::new();
    run_guard.push_temp_dir(temp_root.clone());
    let deadline = SandboxDeadline::from_timeout_s(context.request.timeout_s, context.limits);
    let host_submounts = runtime.host_submounts(&context.request.repo_root);
    let plan =
        OverlayPlanBuilder::new(&context.request.repo_root, &context.request.cwd, &temp_root)
            .with_host_submounts(host_submounts)
            .build()?;
    let payload = build_payload_command(
        &plan,
        &resolved.command,
        resolved.payload_identity,
        &resolved.payload_groups,
    );

    runtime.prepare_mount_namespace()?;
    setup_overlay_plan(&plan, &runtime.mount_executor(), &mut run_guard)?;

    let child = runtime.spawn_payload(&payload)?;
    let output = wait_for_child_output(
        child,
        deadline,
        context.limits.stdout_bytes,
        context.limits.stderr_bytes,
    )
    .inspect_err(|_error| {
        let _ = run_guard.close();
    })?;

    if let Some(error) = privilege_drop_failure_from_output(&output) {
        let _ = run_guard.close();
        return Err(error);
    }

    let collected = collect_changes(&plan, context.limits).inspect_err(|_error| {
        let _ = run_guard.close();
    })?;

    run_guard.finish()?;

    Ok(SandboxResult {
        exit_code: output.exit_status.code().unwrap_or(-1),
        changes: collected.changes,
        changes_truncated: collected.truncated,
    })
}

pub(crate) fn spawn_worker_process(
    worker_program: &Path,
    context: &SandboxRunContext,
) -> Result<SandboxResult, SandboxError> {
    let mut child = std::process::Command::new(worker_program)
        .arg("--sandbox-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SandboxError::with_details(
                    SandboxReason::CommandNotFound,
                    worker_program.display().to_string(),
                )
            } else {
                SandboxError::with_details(SandboxReason::SandboxExecuteFailed, error.to_string())
            }
        })?;

    let write_result: Result<(), SandboxError> = (|| {
        let mut stdin = child.stdin.take().ok_or_else(|| {
            SandboxError::with_details(SandboxReason::SandboxExecuteFailed, "missing_worker_stdin")
        })?;
        serde_json::to_writer(&mut stdin, context).map_err(|error| {
            SandboxError::with_details(SandboxReason::SandboxExecuteFailed, error.to_string())
        })?;
        stdin.write_all(b"\n").map_err(|error| {
            SandboxError::with_details(SandboxReason::SandboxExecuteFailed, error.to_string())
        })?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let mut handle = WorkerHandle::new(child);
        let _ = handle.close();
        return Err(error);
    }

    let deadline = SandboxDeadline::from_timeout_s(context.request.timeout_s, context.limits);
    let output = wait_for_child_output(
        child,
        deadline,
        context.limits.response_bytes,
        context.limits.stderr_bytes,
    )?;

    decode_worker_response(&output.stdout.text)
}

pub(crate) fn run_worker_from_reader_writer(
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> std::io::Result<()> {
    let response = match decode_worker_request(reader) {
        Ok(context) => match execute_worker_context(&context) {
            Ok(result) => serde_json::to_vec(&SandboxWorkerSuccessResponse { ok: true, result }),
            Err(error) => serde_json::to_vec(&SandboxWorkerFailureResponse {
                ok: false,
                reason: error.reason(),
                error: error
                    .details()
                    .unwrap_or_else(|| error.reason().as_str())
                    .to_string(),
            }),
        },
        Err(error) => serde_json::to_vec(&SandboxWorkerFailureResponse {
            ok: false,
            reason: error.reason(),
            error: error
                .details()
                .unwrap_or_else(|| error.reason().as_str())
                .to_string(),
        }),
    }
    .map_err(std::io::Error::other)?;

    writer.write_all(&response)?;
    writer.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn run_sandbox_worker_stdio() -> std::io::Result<()> {
    // The worker is an internal component started only by the root
    // aish-sandbox daemon over its private stdin pipe. Reject direct
    // invocation by a non-root user before touching any mount namespaces.
    if unsafe { libc::geteuid() } != 0 {
        let response = serde_json::to_vec(&SandboxWorkerFailureResponse {
            ok: false,
            reason: SandboxReason::IdentityValidationFailed,
            error: "sandbox_worker_requires_root_daemon".to_string(),
        })
        .map_err(std::io::Error::other)?;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&response)?;
        stdout.write_all(b"\n")?;
        return Ok(());
    }

    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    run_worker_from_reader_writer(&mut stdin, &mut stdout)
}

pub(crate) struct WorkerHandle {
    child: Option<Child>,
}

impl WorkerHandle {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub(crate) fn poll_status(&mut self) -> Result<Option<ExitStatus>, SandboxError> {
        let Some(child) = &mut self.child else {
            return Ok(None);
        };

        let status = child.try_wait().map_err(worker_error)?;
        if status.is_some() {
            self.child = None;
        }
        Ok(status)
    }

    pub(crate) fn wait(&mut self) -> Result<Option<ExitStatus>, SandboxError> {
        let Some(child) = &mut self.child else {
            return Ok(None);
        };

        let status = child.wait().map_err(worker_error)?;
        self.child = None;
        Ok(Some(status))
    }

    pub(crate) fn kill_and_wait(&mut self) -> Result<Option<ExitStatus>, SandboxError> {
        let Some(child) = &mut self.child else {
            return Ok(None);
        };

        if let Some(status) = child.try_wait().map_err(worker_error)? {
            self.child = None;
            return Ok(Some(status));
        }

        child.kill().map_err(worker_error)?;
        let status = child.wait().map_err(worker_error)?;
        self.child = None;
        Ok(Some(status))
    }

    pub(crate) fn close(&mut self) -> Result<Option<ExitStatus>, SandboxError> {
        self.kill_and_wait()
    }

    pub(crate) fn is_active(&self) -> bool {
        self.child.is_some()
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn decode_worker_request(reader: &mut impl Read) -> Result<SandboxRunContext, SandboxError> {
    let mut raw = String::new();
    reader.read_to_string(&mut raw).map_err(|error| {
        SandboxError::with_details(SandboxReason::BadRequest, error.to_string())
    })?;

    if raw.trim().is_empty() {
        return Err(SandboxError::with_details(
            SandboxReason::BadRequest,
            "empty_stdin",
        ));
    }

    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| SandboxError::with_details(SandboxReason::BadRequest, "invalid_json"))?;
    let Some(object) = value.as_object() else {
        return Err(SandboxError::with_details(
            SandboxReason::BadRequest,
            "invalid_json",
        ));
    };
    for field in [
        "request_identity",
        "request_groups",
        "payload_identity",
        "resolved_command",
    ] {
        if object.get(field).is_none_or(serde_json::Value::is_null) {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                format!("missing_identity_context: {field}"),
            ));
        }
    }
    serde_json::from_value::<SandboxRunContext>(value).map_err(|_| {
        SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "invalid_worker_context",
        )
    })
}

fn decode_worker_response(raw: &str) -> Result<SandboxResult, SandboxError> {
    let response: RawSandboxWorkerResponse = serde_json::from_str(raw).map_err(|_| {
        SandboxError::with_details(SandboxReason::SandboxFailed, "invalid_worker_json")
    })?;

    match response.ok {
        Some(true) => response.result.ok_or_else(|| {
            SandboxError::with_details(SandboxReason::SandboxFailed, "missing_worker_result")
        }),
        Some(false) => {
            let raw_reason = response
                .reason
                .unwrap_or_else(|| "sandbox_failed".to_string());
            let reason =
                SandboxReason::from_wire(&raw_reason).unwrap_or(SandboxReason::SandboxFailed);
            Err(SandboxError::with_details(
                reason,
                response.error.unwrap_or(raw_reason),
            ))
        }
        None => Err(SandboxError::with_details(
            SandboxReason::SandboxFailed,
            "missing_worker_ok",
        )),
    }
}

fn resolve_payload_execution(
    context: &SandboxRunContext,
) -> Result<ResolvedPayloadExecution, SandboxError> {
    validate_payload_identity(context)?;
    let request_groups = normalized_request_groups(&context.request_groups)?;
    // Non-root previews must match the connecting process's actual groups.
    // Root callers keep their previous target-user semantics (clear groups).
    let payload_groups = if context.request_identity.uid != 0 {
        request_groups
    } else {
        Vec::new()
    };
    Ok(ResolvedPayloadExecution {
        command: context.resolved_command.clone(),
        payload_identity: context.payload_identity,
        payload_groups,
    })
}

fn normalized_request_groups(groups: &[u32]) -> Result<Vec<u32>, SandboxError> {
    let mut out = Vec::with_capacity(groups.len());
    for gid in groups {
        if *gid == u32::MAX {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "invalid_request_groups",
            ));
        }
        out.push(*gid);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn validate_payload_identity(context: &SandboxRunContext) -> Result<(), SandboxError> {
    let peer = context.request_identity;
    if peer.pid == 0 || peer.uid == u32::MAX || peer.gid == u32::MAX {
        return Err(SandboxError::with_details(
            SandboxReason::IdentityValidationFailed,
            "invalid_request_identity",
        ));
    }
    if let PayloadIdentity::User { uid, gid } = context.payload_identity {
        if uid == u32::MAX || gid == u32::MAX {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "invalid_payload_identity",
            ));
        }
    }

    if peer.uid != 0 {
        match context.payload_identity {
            PayloadIdentity::User { uid, gid } if uid == peer.uid && gid == peer.gid => {}
            _ => {
                return Err(SandboxError::with_details(
                    SandboxReason::IdentityValidationFailed,
                    "payload_identity_mismatch",
                ));
            }
        }
        if context.resolved_command != context.request.command {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "resolved_command_mismatch",
            ));
        }
        if command_contains_sudo(&context.request.command) {
            return Err(SandboxError::with_details(
                SandboxReason::IdentityValidationFailed,
                "sudo_in_non_root_context",
            ));
        }
    }

    Ok(())
}

fn build_payload_command(
    plan: &OverlayPlan,
    command: &str,
    payload_identity: PayloadIdentity,
    payload_groups: &[u32],
) -> PayloadCommand {
    let mut args = vec![
        "--bind".to_string(),
        plan.merged_root.display().to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--chdir".to_string(),
        plan.sandbox_cwd.display().to_string(),
    ];

    append_runtime_bind_mounts(plan, &mut args);
    append_payload_home(&mut args, payload_identity);

    match payload_identity {
        PayloadIdentity::Root => {
            // Root callers using sudo keep the previous capability-whitelisted
            // root semantics.
            args.push("--cap-drop".to_string());
            args.push("ALL".to_string());
            for cap in ["CAP_DAC_OVERRIDE", "CAP_FOWNER", "CAP_CHOWN", "CAP_FSETID"] {
                args.push("--cap-add".to_string());
                args.push(cap.to_string());
            }
            args.extend([
                BASH_PATH.to_string(),
                "-lc".to_string(),
                command.to_string(),
            ]);
        }
        PayloadIdentity::User { uid: 0, gid } => {
            // A root peer's plain command keeps the previous root behavior.
            args.extend([
                SETPRIV_PATH.to_string(),
                "--reuid".to_string(),
                "0".to_string(),
                "--regid".to_string(),
                gid.to_string(),
                "--clear-groups".to_string(),
                "--inh-caps=-all".to_string(),
                BASH_PATH.to_string(),
                "-lc".to_string(),
                command.to_string(),
            ]);
        }
        PayloadIdentity::User { uid, gid } => {
            let mut groups = payload_groups.to_vec();
            groups.sort_unstable();
            groups.dedup();
            let groups_arg = if groups.is_empty() {
                "-".to_string()
            } else {
                groups
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            };

            // Unset shell startup hooks before running the trusted root wrapper so
            // no shell startup file can run before the privilege drop.
            args.extend([
                "--unsetenv".to_string(),
                "BASH_ENV".to_string(),
                "--unsetenv".to_string(),
                "ENV".to_string(),
                BASH_PATH.to_string(),
                "--noprofile".to_string(),
                "--norc".to_string(),
                "-c".to_string(),
                PRIVDROP_WRAPPER_SCRIPT.to_string(),
                "aish-sandbox-drop".to_string(),
                uid.to_string(),
                gid.to_string(),
                groups_arg,
                PRIVDROP_GUARD_SCRIPT.to_string(),
                command.to_string(),
            ]);
        }
    }

    PayloadCommand {
        program: "bwrap".to_string(),
        args,
    }
}

fn privilege_drop_failure_from_output(output: &ProcessOutput) -> Option<SandboxError> {
    let stderr = &output.stderr.text;
    if let Some(index) = stderr.find(PRIVDROP_GUARD_FAIL_PREFIX) {
        let stage = stderr[index + PRIVDROP_GUARD_FAIL_PREFIX.len()..]
            .lines()
            .next()
            .unwrap_or_default()
            .trim();
        let stage = if stage.is_empty() {
            "unknown".to_string()
        } else {
            stage
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                .take(64)
                .collect::<String>()
        };
        return Some(SandboxError::with_details(
            SandboxReason::PrivilegeDropFailed,
            stage,
        ));
    }
    if stderr.contains(PRIVDROP_WRAPPER_DONE_PREFIX)
        && !stderr.contains(PRIVDROP_GUARD_START_MARKER)
    {
        return Some(SandboxError::with_details(
            SandboxReason::PrivilegeDropFailed,
            "setpriv_failed",
        ));
    }
    None
}

fn append_payload_home(args: &mut Vec<String>, payload_identity: PayloadIdentity) {
    args.extend([
        "--setenv".to_string(),
        "HOME".to_string(),
        payload_home(payload_identity),
    ]);
}

fn payload_home(payload_identity: PayloadIdentity) -> String {
    match payload_identity {
        PayloadIdentity::Root => "/root".to_string(),
        PayloadIdentity::User { uid, .. } => {
            resolve_user_home(uid).unwrap_or_else(|| "/tmp".to_string())
        }
    }
}

fn resolve_user_home(uid: u32) -> Option<String> {
    let mut pwd = libc::passwd {
        pw_name: std::ptr::null_mut(),
        pw_passwd: std::ptr::null_mut(),
        pw_uid: 0,
        pw_gid: 0,
        pw_gecos: std::ptr::null_mut(),
        pw_dir: std::ptr::null_mut(),
        pw_shell: std::ptr::null_mut(),
    };
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 4096];

    let rc = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        return None;
    }

    Some(
        unsafe { CStr::from_ptr(pwd.pw_dir) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn append_runtime_bind_mounts(plan: &OverlayPlan, args: &mut Vec<String>) {
    if plan.strategy != OverlayStrategy::SingleRepo {
        return;
    }

    for root in SINGLE_REPO_RUNTIME_BIND_ROOTS {
        if !Path::new(root).exists() {
            continue;
        }

        args.extend(["--ro-bind".to_string(), root.to_string(), root.to_string()]);
    }
}

fn create_temp_root() -> Result<PathBuf, SandboxError> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for attempt in 0..32_u32 {
        let path = base.join(format!("aish-sandbox-{pid}-{timestamp}-{attempt}"));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o700)) {
                    let _ = fs::remove_dir(&path);
                    return Err(SandboxError::with_details(
                        SandboxReason::OverlayPermFailed,
                        error.to_string(),
                    ));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(SandboxError::with_details(
                    SandboxReason::OverlayPermFailed,
                    error.to_string(),
                ))
            }
        }
    }

    Err(SandboxError::with_details(
        SandboxReason::OverlayPermFailed,
        "failed_to_create_temp_root",
    ))
}

fn wait_for_child_output(
    mut child: Child,
    deadline: SandboxDeadline,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<ProcessOutput, SandboxError> {
    let stdout_reader = spawn_output_reader(child.stdout.take(), stdout_limit);
    let stderr_reader = spawn_output_reader(child.stderr.take(), stderr_limit);
    let mut handle = WorkerHandle::new(child);

    let exit_status = loop {
        if let Some(status) = handle.poll_status()? {
            break status;
        }
        if deadline.is_expired() {
            let _ = handle.close();
            let _ = join_output_reader(stdout_reader);
            let _ = join_output_reader(stderr_reader);
            return Err(SandboxError::from_reason(SandboxReason::SandboxTimeout));
        }
        thread::sleep(PROCESS_POLL_INTERVAL);
    };

    let stdout = join_output_reader(stdout_reader)?;
    let stderr = join_output_reader(stderr_reader)?;

    Ok(ProcessOutput {
        exit_status,
        stdout,
        stderr,
    })
}

fn spawn_output_reader(
    reader: Option<impl Read + Send + 'static>,
    limit: usize,
) -> JoinHandle<Result<TruncatedOutput, SandboxError>> {
    thread::spawn(move || {
        let Some(mut reader) = reader else {
            return Ok(TruncatedOutput {
                text: String::new(),
                truncated: false,
            });
        };

        let mut collected = Vec::new();
        let mut truncated = false;
        let mut chunk = [0_u8; 8192];
        loop {
            let read = reader.read(&mut chunk).map_err(|error| {
                SandboxError::with_details(SandboxReason::SandboxExecuteFailed, error.to_string())
            })?;
            if read == 0 {
                break;
            }

            if collected.len() < limit {
                let remaining = limit - collected.len();
                let take = read.min(remaining);
                collected.extend_from_slice(&chunk[..take]);
                if take < read {
                    truncated = true;
                }
            } else {
                truncated = true;
            }
        }

        Ok(TruncatedOutput {
            text: String::from_utf8_lossy(&collected).into_owned(),
            truncated,
        })
    })
}

fn join_output_reader(
    handle: JoinHandle<Result<TruncatedOutput, SandboxError>>,
) -> Result<TruncatedOutput, SandboxError> {
    handle.join().map_err(|_| {
        SandboxError::with_details(
            SandboxReason::SandboxExecuteFailed,
            "reader_thread_panicked",
        )
    })?
}

fn worker_error(error: std::io::Error) -> SandboxError {
    SandboxError::with_details(SandboxReason::SandboxCleanupFailed, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tempfile::tempdir;

    use super::{
        build_payload_command, create_temp_root, execute_worker_context_with_runtime,
        privilege_drop_failure_from_output, run_worker_from_reader_writer, spawn_worker_process,
        PayloadCommand, ProcessOutput, TruncatedOutput, WorkerHandle, WorkerRuntime, BASH_PATH,
        PRIVDROP_GUARD_FAIL_PREFIX, PRIVDROP_GUARD_SCRIPT, PRIVDROP_GUARD_START_MARKER,
        PRIVDROP_WRAPPER_DONE_PREFIX, PRIVDROP_WRAPPER_SCRIPT, SETPRIV_PATH,
    };
    use crate::sandbox::error::SandboxReason;
    use crate::sandbox::runtime::mount::{MountCall, MountExecutor};
    use crate::sandbox::types::{
        PayloadIdentity, RequestIdentity, SandboxLimits, SandboxRunContext, SandboxRunRequest,
    };

    #[derive(Clone)]
    struct FakeRuntime {
        seen_commands: Arc<Mutex<Vec<PayloadCommand>>>,
        script: &'static str,
    }

    impl WorkerRuntime for FakeRuntime {
        fn prepare_mount_namespace(&self) -> Result<(), crate::sandbox::error::SandboxError> {
            Ok(())
        }

        fn host_submounts(&self, _repo_root: &Path) -> Vec<PathBuf> {
            Vec::new()
        }

        fn mount_executor(&self) -> MountExecutor {
            MountExecutor::with_hooks(|_call: &MountCall| Ok(()), |_target, _flags| Ok(()))
        }

        fn spawn_payload(
            &self,
            command: &PayloadCommand,
        ) -> Result<Child, crate::sandbox::error::SandboxError> {
            self.seen_commands.lock().unwrap().push(command.clone());
            Command::new("sh")
                .arg("-c")
                .arg(self.script)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| {
                    crate::sandbox::error::SandboxError::with_details(
                        SandboxReason::SandboxExecuteFailed,
                        error.to_string(),
                    )
                })
        }
    }

    fn context_with(
        command: &str,
        resolved_command: &str,
        request_identity: RequestIdentity,
        payload_identity: PayloadIdentity,
    ) -> SandboxRunContext {
        SandboxRunContext {
            request: SandboxRunRequest {
                id: "req-1".to_string(),
                command: command.to_string(),
                cwd: PathBuf::from("/repo"),
                repo_root: PathBuf::from("/repo"),
                client_pid: 42,
                timeout_s: 1.0,
            },
            limits: SandboxLimits::default(),
            socket_path: None,
            request_identity,
            request_groups: Vec::new(),
            payload_identity,
            resolved_command: resolved_command.to_string(),
        }
    }

    fn sample_context(command: &str) -> SandboxRunContext {
        context_with(
            command,
            command,
            RequestIdentity::from_peer_credentials(42, 1000, 1001),
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001,
            },
        )
    }

    #[test]
    fn worker_handle_wait_collects_exit_status_and_disarms_drop() {
        let child = Command::new("sh").arg("-c").arg("exit 7").spawn().unwrap();
        let mut handle = WorkerHandle::new(child);

        let status = handle.wait().unwrap().unwrap();

        assert_eq!(status.code(), Some(7));
        assert!(!handle.is_active());
        assert!(handle.close().unwrap().is_none());
    }

    #[test]
    fn worker_handle_close_kills_running_worker_and_is_idempotent() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let mut handle = WorkerHandle::new(child);
        let child_id = handle.id();

        let status = handle.close().unwrap().unwrap();

        assert!(child_id.is_some());
        assert!(!status.success());
        assert!(!handle.is_active());
        assert!(handle.close().unwrap().is_none());
    }

    #[test]
    fn create_temp_root_uses_owner_only_permissions() {
        let temp_root = create_temp_root().unwrap();

        let mode = fs::metadata(&temp_root).unwrap().permissions().mode() & 0o777;

        fs::remove_dir_all(&temp_root).unwrap();
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn build_payload_command_uses_full_drop_for_user_payload() {
        let temp = tempdir().unwrap();
        let plan = crate::sandbox::runtime::overlay::OverlayPlanBuilder::new(
            "/repo",
            "/repo",
            temp.path(),
        )
        .build()
        .unwrap();

        let command = build_payload_command(
            &plan,
            "echo hi",
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001,
            },
            &[7, 27],
        );

        assert_eq!(command.program, "bwrap");
        assert!(command
            .args
            .iter()
            .any(|arg| arg == PRIVDROP_WRAPPER_SCRIPT));
        assert!(command.args.iter().any(|arg| arg == PRIVDROP_GUARD_SCRIPT));
        assert!(PRIVDROP_WRAPPER_SCRIPT.contains(SETPRIV_PATH));
        for expected in [
            "--reuid",
            "--regid",
            "--groups",
            "--clear-groups",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
            "--nnp",
        ] {
            assert!(
                PRIVDROP_WRAPPER_SCRIPT.contains(expected),
                "missing setpriv option: {expected}"
            );
        }
        for expected in [
            "NoNewPrivs",
            "CapInh",
            "CapPrm",
            "CapEff",
            "CapAmb",
            "CapBnd",
            "Uid",
            "Gid",
            "Groups",
        ] {
            assert!(PRIVDROP_GUARD_SCRIPT.contains(expected));
        }
        assert!(payload_has_flag(&command.args, "--unsetenv", "BASH_ENV"));
        assert!(payload_has_flag(&command.args, "--unsetenv", "ENV"));
        let wrapper_index = command
            .args
            .iter()
            .position(|arg| arg == PRIVDROP_WRAPPER_SCRIPT)
            .expect("wrapper script");
        assert_eq!(
            command.args.get(wrapper_index + 4),
            Some(&"7,27".to_string())
        );
        // P0 intentionally preserves the existing network/PID behavior.
        assert!(!command.args.iter().any(|arg| arg == "--unshare-net"));
        assert!(!command.args.iter().any(|arg| arg == "--unshare-pid"));
        assert!(command.args.windows(3).any(|window| {
            window[0] == "--setenv" && window[1] == "HOME" && window[2] != "/root"
        }));
        assert!(command.args.windows(3).any(|window| {
            window[0] == "--ro-bind" && window[1] == "/usr" && window[2] == "/usr"
        }));
        assert_eq!(command.args.last().map(String::as_str), Some("echo hi"));
    }

    #[test]
    fn build_payload_command_omits_setpriv_for_root_payload() {
        let temp = tempdir().unwrap();
        let plan = crate::sandbox::runtime::overlay::OverlayPlanBuilder::new(
            "/repo",
            "/repo",
            temp.path(),
        )
        .build()
        .unwrap();

        let command = build_payload_command(&plan, "echo hi", PayloadIdentity::Root, &[]);

        assert_eq!(command.program, "bwrap");
        assert!(!command.args.iter().any(|arg| arg == SETPRIV_PATH));
        assert!(command.args.iter().any(|arg| arg == BASH_PATH));
        assert!(command.args.windows(3).any(|window| {
            window[0] == "--setenv" && window[1] == "HOME" && window[2] == "/root"
        }));
        assert_eq!(command.args.last().map(String::as_str), Some("echo hi"));
    }

    #[test]
    fn build_payload_command_preserves_root_behavior_for_uid_zero_user_identity() {
        let temp = tempdir().unwrap();
        let plan = crate::sandbox::runtime::overlay::OverlayPlanBuilder::new(
            "/repo",
            "/repo",
            temp.path(),
        )
        .build()
        .unwrap();

        let command = build_payload_command(
            &plan,
            "echo hi",
            PayloadIdentity::User { uid: 0, gid: 0 },
            &[],
        );

        assert!(!command
            .args
            .iter()
            .any(|arg| arg == PRIVDROP_WRAPPER_SCRIPT));
        assert!(!command.args.iter().any(|arg| arg == "--cap-drop"));
        assert!(command
            .args
            .windows(2)
            .any(|window| window[0] == SETPRIV_PATH && window[1] == "--reuid"));
        assert!(command
            .args
            .windows(2)
            .any(|window| window[0] == "--reuid" && window[1] == "0"));
        assert!(!command.args.iter().any(|arg| arg == "--unshare-net"));
        assert!(!command.args.iter().any(|arg| arg == "--unshare-pid"));
        assert_eq!(command.args.last().map(String::as_str), Some("echo hi"));
    }

    fn payload_has_flag(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2)
            .any(|window| window[0] == flag && window[1] == value)
    }

    fn assert_root_payload_capability_whitelist(args: &[String]) {
        let drop_all = args
            .windows(2)
            .position(|window| window[0] == "--cap-drop" && window[1] == "ALL");
        let first_add = args.windows(2).position(|window| window[0] == "--cap-add");
        assert!(
            matches!((drop_all, first_add), (Some(drop_idx), Some(add_idx)) if drop_idx < add_idx),
            "--cap-drop ALL must precede --cap-add"
        );
        for cap in ["CAP_DAC_OVERRIDE", "CAP_FOWNER", "CAP_CHOWN", "CAP_FSETID"] {
            assert!(
                payload_has_flag(args, "--cap-add", cap),
                "root payload must keep {cap}"
            );
        }
        assert!(!payload_has_flag(args, "--cap-add", "CAP_SYS_ADMIN"));
        assert!(!payload_has_flag(args, "--cap-add", "CAP_DAC_READ_SEARCH"));
        assert!(!args.iter().any(|arg| arg == "--inh-caps=-all"));
    }

    #[test]
    fn build_payload_command_whitelists_write_caps_for_root_payload() {
        let temp = tempdir().unwrap();
        let plan = crate::sandbox::runtime::overlay::OverlayPlanBuilder::new(
            "/repo",
            "/repo",
            temp.path(),
        )
        .build()
        .unwrap();

        let command = build_payload_command(&plan, "echo hi", PayloadIdentity::Root, &[]);

        assert_root_payload_capability_whitelist(&command.args);
    }

    #[test]
    fn run_worker_from_reader_writer_returns_bad_request_for_invalid_json() {
        let mut input = "{bad json".as_bytes();
        let mut output = Vec::new();

        run_worker_from_reader_writer(&mut input, &mut output).unwrap();

        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("\"ok\":false"));
        assert!(text.contains("\"reason\":\"bad_request\""));
        assert!(text.contains("invalid_json"));
    }

    #[test]
    fn worker_uses_peer_groups_from_context_not_account_database() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let identity = RequestIdentity::from_peer_credentials(42, 1000, 1001);
        for (request_groups, expected_arg) in [
            (vec![27, 7, 27], "7,27"),
            (vec![100], "100"),
            (Vec::new(), "-"),
        ] {
            let mut context = context_with(
                "echo hi",
                "echo hi",
                identity,
                PayloadIdentity::User {
                    uid: 1000,
                    gid: 1001,
                },
            );
            context.request_groups = request_groups;
            execute_worker_context_with_runtime(&context, &runtime).unwrap();
            let command = seen_commands.lock().unwrap().pop().unwrap();
            let wrapper_index = command
                .args
                .iter()
                .position(|arg| arg == PRIVDROP_WRAPPER_SCRIPT)
                .expect("wrapper script");
            assert_eq!(
                command.args.get(wrapper_index + 4).map(String::as_str),
                Some(expected_arg)
            );
        }
    }

    #[test]
    fn worker_rejects_invalid_request_groups() {
        let mut context = sample_context("echo hi");
        context.request_groups = vec![u32::MAX];
        let runtime = FakeRuntime {
            seen_commands: Arc::new(Mutex::new(Vec::new())),
            script: "printf ok",
        };

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("invalid_request_groups"));
    }

    #[test]
    fn worker_root_target_keeps_clear_groups_semantics() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let mut context = context_with(
            "sudo -u 65534 echo hi",
            "echo hi",
            RequestIdentity::from_peer_credentials(42, 0, 0),
            PayloadIdentity::User {
                uid: 65534,
                gid: 65534,
            },
        );
        // Root's own groups must never be applied to the target user.
        context.request_groups = vec![0, 27];

        execute_worker_context_with_runtime(&context, &runtime).unwrap();
        let command = seen_commands.lock().unwrap().pop().unwrap();
        let wrapper_index = command
            .args
            .iter()
            .position(|arg| arg == PRIVDROP_WRAPPER_SCRIPT)
            .expect("wrapper script");
        assert_eq!(
            command.args.get(wrapper_index + 4).map(String::as_str),
            Some("-")
        );
    }

    #[test]
    fn execute_worker_context_uses_root_branch_for_root_caller_sudo() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf 'abcdef'; printf 'xyz' >&2",
        };
        let context = context_with(
            "sudo echo hi",
            "echo hi",
            RequestIdentity::from_peer_credentials(42, 0, 0),
            PayloadIdentity::Root,
        );

        let result = execute_worker_context_with_runtime(&context, &runtime).unwrap();

        assert_eq!(result.exit_code, 0);
        let command = seen_commands.lock().unwrap().pop().unwrap();
        assert!(!command
            .args
            .iter()
            .any(|arg| arg == PRIVDROP_WRAPPER_SCRIPT));
        assert_root_payload_capability_whitelist(&command.args);
        assert_eq!(command.args.last().map(String::as_str), Some("echo hi"));
    }

    #[test]
    fn execute_worker_context_uses_full_drop_for_root_caller_sudo_user() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let context = context_with(
            "sudo -u 65534 echo hi",
            "echo hi",
            RequestIdentity::from_peer_credentials(42, 0, 0),
            PayloadIdentity::User {
                uid: 65534,
                gid: 65534,
            },
        );

        let result = execute_worker_context_with_runtime(&context, &runtime).unwrap();

        assert_eq!(result.exit_code, 0);
        let command = seen_commands.lock().unwrap().pop().unwrap();
        assert!(command
            .args
            .iter()
            .any(|arg| arg == PRIVDROP_WRAPPER_SCRIPT));
        assert_eq!(command.args.last().map(String::as_str), Some("echo hi"));
        assert!(!command.args.iter().any(|arg| arg == "--cap-drop"));
        // The uid/gid/groups are passed to the root wrapper, which invokes setpriv.
        let wrapper_index = command
            .args
            .iter()
            .position(|arg| arg == PRIVDROP_WRAPPER_SCRIPT)
            .expect("wrapper script");
        assert_eq!(
            command.args.get(wrapper_index + 2),
            Some(&"65534".to_string())
        );
        assert_eq!(
            command.args.get(wrapper_index + 3),
            Some(&"65534".to_string())
        );
    }

    #[test]
    fn execute_worker_context_rejects_non_root_sudo_context() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let context = sample_context("sudo echo hi");

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("sudo_in_non_root_context"));
        assert!(seen_commands.lock().unwrap().is_empty());
    }

    #[test]
    fn execute_worker_context_rejects_non_root_root_identity() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let context = context_with(
            "echo hi",
            "echo hi",
            RequestIdentity::from_peer_credentials(42, 1000, 1001),
            PayloadIdentity::Root,
        );

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("payload_identity_mismatch"));
        assert!(seen_commands.lock().unwrap().is_empty());
    }

    #[test]
    fn execute_worker_context_rejects_non_root_uid_or_gid_mismatch() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let identity = RequestIdentity::from_peer_credentials(42, 1000, 1001);
        for payload in [
            PayloadIdentity::User {
                uid: 1001,
                gid: 1001,
            },
            PayloadIdentity::User {
                uid: 1000,
                gid: 1002,
            },
        ] {
            let context = context_with("echo hi", "echo hi", identity, payload);
            let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();
            assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
            assert_eq!(error.details(), Some("payload_identity_mismatch"));
        }
        assert!(seen_commands.lock().unwrap().is_empty());
    }

    #[test]
    fn execute_worker_context_rejects_non_root_resolved_command_mismatch() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf ok",
        };
        let identity = RequestIdentity::from_peer_credentials(42, 1000, 1001);
        let context = context_with(
            "echo hi",
            "id",
            identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001,
            },
        );

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("resolved_command_mismatch"));
        assert!(seen_commands.lock().unwrap().is_empty());
    }

    #[test]
    fn worker_rejects_context_missing_identity_fields() {
        for field in [
            "request_identity",
            "request_groups",
            "payload_identity",
            "resolved_command",
        ] {
            let mut value = serde_json::to_value(sample_context("echo hi")).unwrap();
            value.as_object_mut().unwrap().remove(field);
            let raw = serde_json::to_vec(&value).unwrap();
            let mut input = raw.as_slice();
            let mut output = Vec::new();

            run_worker_from_reader_writer(&mut input, &mut output).unwrap();

            let text = String::from_utf8(output).unwrap();
            assert!(
                text.contains("\"reason\":\"identity_validation_failed\""),
                "field={field}, output={text}"
            );
            assert!(
                text.contains(&format!("missing_identity_context: {field}")),
                "field={field}, output={text}"
            );
        }
    }

    #[test]
    fn worker_rejects_invalid_request_identity() {
        let identity = RequestIdentity::from_peer_credentials(0, 1000, 1001);
        let context = context_with(
            "echo hi",
            "echo hi",
            identity,
            PayloadIdentity::User {
                uid: 1000,
                gid: 1001,
            },
        );
        let runtime = FakeRuntime {
            seen_commands: Arc::new(Mutex::new(Vec::new())),
            script: "printf ok",
        };

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();
        assert_eq!(error.reason(), SandboxReason::IdentityValidationFailed);
        assert_eq!(error.details(), Some("invalid_request_identity"));
    }

    #[test]
    fn execute_worker_context_times_out_running_payload() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands,
            script: "sleep 1",
        };
        let mut context = sample_context("echo hi");
        context.request.timeout_s = 0.05;
        context.limits.timeout_min_s = 0;
        context.limits.timeout_max_s = 1;

        let error = execute_worker_context_with_runtime(&context, &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::SandboxTimeout);
    }

    #[test]
    fn worker_guard_rejects_unsafe_state_before_user_command() {
        let temp = tempdir().unwrap();
        let marker = temp.path().join("user-command-ran");
        let expected_uid = unsafe { libc::getuid() }.wrapping_add(1);
        let expected_gid = unsafe { libc::getgid() };
        let output = Command::new(BASH_PATH)
            .args([
                "--noprofile",
                "--norc",
                "-c",
                PRIVDROP_GUARD_SCRIPT,
                "aish-sandbox-guard",
            ])
            .arg(expected_uid.to_string())
            .arg(expected_gid.to_string())
            .arg("-")
            .arg(format!("touch '{}'", marker.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(125));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(PRIVDROP_GUARD_START_MARKER), "{stderr}");
        assert!(stderr.contains(PRIVDROP_GUARD_FAIL_PREFIX), "{stderr}");
        assert!(stderr.contains("uid_mismatch"), "{stderr}");
        assert!(
            !marker.exists(),
            "user command must not start on guard failure"
        );
    }

    fn process_output_with_stderr(stderr: &str) -> ProcessOutput {
        ProcessOutput {
            exit_status: Command::new("true").status().unwrap(),
            stdout: TruncatedOutput {
                text: String::new(),
                truncated: false,
            },
            stderr: TruncatedOutput {
                text: stderr.to_string(),
                truncated: false,
            },
        }
    }

    #[test]
    fn privilege_drop_failure_mapping_distinguishes_guard_and_setpriv_failures() {
        let guard = process_output_with_stderr(&format!(
            "{PRIVDROP_GUARD_START_MARKER}\n{PRIVDROP_GUARD_FAIL_PREFIX}groups_mismatch\n{PRIVDROP_WRAPPER_DONE_PREFIX}125\n"
        ));
        let error = privilege_drop_failure_from_output(&guard).unwrap();
        assert_eq!(error.reason(), SandboxReason::PrivilegeDropFailed);
        assert_eq!(error.details(), Some("groups_mismatch"));

        let setpriv = process_output_with_stderr(&format!("{PRIVDROP_WRAPPER_DONE_PREFIX}1\n"));
        let error = privilege_drop_failure_from_output(&setpriv).unwrap();
        assert_eq!(error.reason(), SandboxReason::PrivilegeDropFailed);
        assert_eq!(error.details(), Some("setpriv_failed"));

        let normal = process_output_with_stderr(&format!(
            "{PRIVDROP_GUARD_START_MARKER}\n{PRIVDROP_WRAPPER_DONE_PREFIX}7\n"
        ));
        assert!(privilege_drop_failure_from_output(&normal).is_none());

        let bwrap_error =
            process_output_with_stderr("bwrap: setting up uid map: Permission denied\n");
        assert!(privilege_drop_failure_from_output(&bwrap_error).is_none());
    }

    #[test]
    fn execute_worker_context_maps_guard_failure_to_privilege_drop_failed() {
        let seen_commands = Arc::new(Mutex::new(Vec::new()));
        let runtime = FakeRuntime {
            seen_commands: seen_commands.clone(),
            script: "printf 'AISH_SANDBOX_GUARD_START\\nAISH_SANDBOX_GUARD_FAIL:cap_eff\\nAISH_SANDBOX_WRAPPER_DONE:125\\n' >&2; exit 125",
        };

        let error =
            execute_worker_context_with_runtime(&sample_context("echo hi"), &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::PrivilegeDropFailed);
        assert_eq!(error.details(), Some("cap_eff"));
        assert_eq!(seen_commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn execute_worker_context_maps_setpriv_failure_to_privilege_drop_failed() {
        let runtime = FakeRuntime {
            seen_commands: Arc::new(Mutex::new(Vec::new())),
            script: "printf 'setpriv: failed\\nAISH_SANDBOX_WRAPPER_DONE:1\\n' >&2; exit 1",
        };

        let error =
            execute_worker_context_with_runtime(&sample_context("echo hi"), &runtime).unwrap_err();

        assert_eq!(error.reason(), SandboxReason::PrivilegeDropFailed);
        assert_eq!(error.details(), Some("setpriv_failed"));
    }

    #[test]
    fn spawn_worker_process_round_trips_with_fake_program() {
        let temp = tempdir().unwrap();
        let script_path = temp.path().join("fake-worker.sh");
        fs::write(
            &script_path,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"ok\":true,\"result\":{\"exit_code\":0,\"changes\":[]}}\n'\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let mut result = None;
        for attempt in 0..3 {
            match spawn_worker_process(&script_path, &sample_context("echo hi")) {
                Ok(worker_result) => {
                    result = Some(worker_result);
                    break;
                }
                Err(error)
                    if error.reason() == SandboxReason::SandboxExecuteFailed
                        && error
                            .details()
                            .is_some_and(|details| details.contains("Text file busy"))
                        && attempt < 2 =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("unexpected worker spawn failure: {error:?}"),
            }
        }

        let result = result.expect("worker process should succeed");

        assert_eq!(result.exit_code, 0);
        assert!(result.changes.is_empty());
    }
}
