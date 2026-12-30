use tracing::debug;

/// Parsed SSH/session command. Structured form preserving the user and
/// ProxyJump chain needed for environment-aware PS1 injection.
#[derive(Debug)]
pub(crate) struct SshCommandInfo {
    pub user: Option<String>,
    pub host: String,
    pub jump_chain: Vec<String>,
    /// Original first non-option token verbatim (`user@host` or `host`).
    pub dest_raw: String,
}

impl SshCommandInfo {
    /// Render the jump chain as ` ⤴ j1,j2` or empty string.
    pub fn display_jumps(&self) -> String {
        if self.jump_chain.is_empty() {
            String::new()
        } else {
            format!(" ⤴ {}", self.jump_chain.join(","))
        }
    }

    /// Danger from static signals: `root` user or hostname matching one of
    /// the pre-compiled patterns.
    pub fn danger_static(&self, patterns: &[regex::Regex]) -> DangerLevel {
        if self.user.as_deref() == Some("root") {
            return DangerLevel::Danger;
        }
        for re in patterns {
            if re.is_match(&self.host) {
                return DangerLevel::Danger;
            }
        }
        DangerLevel::None
    }
}

/// Remote shell family inferred from prompt shape.
#[derive(Clone, Debug)]
pub(crate) enum ShellKind {
    Bash,
    Zsh,
    Fish,
}

/// One-shot probe result collected at first prompt. Static segments in
/// the PS1 literal (container / kube context) come from here.
pub(crate) struct RemoteContextSnapshot {
    pub container: Option<String>,
    pub shell_type: ShellKind,
    /// True when `kube_context` matches the prod regex set. Set by the
    /// caller of `probe_remote_command`, not by the parser itself.
    pub is_kube_prod: bool,
    pub kube_context: Option<String>,
}

impl RemoteContextSnapshot {
    /// Fallback snapshot used when the probe fails or times out. All
    /// optional fields None; only `shell_type` is populated.
    pub fn minimal(shell: ShellKind) -> Self {
        Self {
            container: None,
            shell_type: shell,
            kube_context: None,
            is_kube_prod: false,
        }
    }

    pub fn kube_danger(&self) -> DangerLevel {
        if self.is_kube_prod {
            DangerLevel::Danger
        } else {
            DangerLevel::None
        }
    }
}

/// Default prod-context prefixes. Matched against the kube context name
/// via `starts_with` only (NOT regex, NOT `contains`). Prefix-match is
/// intentionally conservative: it catches `prod-cluster`, `prd-blue`,
/// `production-west` while excluding false positives like `preprod-green`,
/// `staging-prd-blue`, `eu-prod-mirror-west` (which often denote
/// non-prod environments despite containing a `prod`/`prd` token). This
/// mirrors the anchored `^prod-`/`^prd-` semantics used for hostname
/// danger patterns in `aish-config`.
//
// NOTE: not yet surfaced as a user-configurable knob (the parallel
// `remote_danger_patterns` config covers hostnames only). If callers need
// to override, they must edit this constant and rebuild.
const DEFAULT_KUBE_PROD_PATTERNS: &[&str] = &["prod", "prd", "production"];

/// Parse the marker-delimited body emitted by the probe command. Returns
/// None if either start or end marker is missing. Field lines are
/// permissive: trailing `\r` stripped, empty strings allowed.
pub(crate) fn parse_probe_output(raw: &str) -> Option<RemoteContextSnapshot> {
    // Use the LAST occurrence of the start marker rather than the first.
    // On a real PTY with ECHO enabled (the default for ssh sessions), bash
    // echoes the typed probe command BEFORE executing it, so the byte stream
    // looks like:
    //   <echo @@aish_ctx_start@@\r\n>   <- command echo (typed input reflected)
    //   <@@aish_ctx_start@@\r\n>        <- actual marker output
    //   <id -u ... output>\r\n
    //   ...
    // The first `find` hits the echoed command line and `body` ends up off by
    // one row (uid/os/container/kube all shifted). The real marker output is
    // always emitted AFTER the echo, so `rfind` correctly skips the echo.
    let start = raw.rfind("@@aish_ctx_start@@")?;
    let after_start = &raw[start + "@@aish_ctx_start@@".len()..];
    let end = after_start.find("@@aish_ctx_end@@")?;
    // Skip the single line terminator immediately following the start marker
    // (the marker is emitted on its own line: `... echo @@aish_ctx_start@@\n`).
    // Without this, `lines()` would yield a spurious leading empty field and
    // shift uid/container/kube by one row.
    let body_raw = &after_start[..end];
    let body = body_raw
        .strip_prefix("\r\n")
        .or_else(|| body_raw.strip_prefix('\n'))
        .unwrap_or(body_raw);

    let mut lines = body.lines();
    let _uid = lines.next()?; // consumed but unused (root via $EUID in hook)
    let container = lines.next().and_then(|l| {
        let t = trim_probe_line(l);
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    });
    let kube_raw = lines.next().map(trim_probe_line);
    let kube_context = kube_raw
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let is_kube_prod = kube_context.as_deref().is_some_and(|ctx| {
        DEFAULT_KUBE_PROD_PATTERNS
            .iter()
            .any(|p| ctx.starts_with(p))
    });

    Some(RemoteContextSnapshot {
        container,
        shell_type: ShellKind::Bash,
        kube_context,
        is_kube_prod,
    })
}

/// Send the marker probe to the remote shell and parse the result.
/// Returns None on 5s timeout or when markers are absent from output.
/// Caller is responsible for ensuring this runs only at first prompt
/// detection (gated by `ps1_marker_done_for`).
///
/// In addition to the parsed snapshot, returns the **residual bytes** that
/// were read during the 5s probe window but lie OUTSIDE the recognized
/// marker-delimited region (e.g. reconnected tmux output, delayed MOTD,
/// async notifications, resize echoes). The caller MUST re-inject these
/// into the normal UI data stream so they are not silently swallowed.
/// Bytes inside the residual are the unrecognized content; on success the
/// probe body itself is consumed and not duplicated into the residual.
#[allow(unused_assignments)]
pub(crate) fn probe_remote_command(master_fd: i32) -> (Option<RemoteContextSnapshot>, Vec<u8>) {
    // Guard against fd >= FD_SETSIZE: FD_SET would write past the bitmap
    // end and corrupt the stack. In practice openpty returns low fds, but
    // a long-running session that has cycled through many socket/timer
    // fds can produce master_fd >= 1024. Bail out gracefully rather than
    // corrupt memory.
    if master_fd < 0 || master_fd as usize >= libc::FD_SETSIZE {
        debug!(
            master_fd,
            "probe_remote_command: fd outside FD_SETSIZE range, skipping probe"
        );
        return (None, Vec::new());
    }
    // Multi-command one-shot: id/uname/container/kubectl. Each command
    // silent on failure (`2>/dev/null`, `|| true`). Markers wrap the
    // output so we can parse reliably regardless of which sub-commands
    // returned empty.
    let probe_cmd = concat!(
        " echo @@aish_ctx_start@@;",
        " id -u 2>/dev/null;",
        " [ -f /.dockerenv ] && echo docker;",
        " [ -f /run/.containerenv ] && echo podman;",
        " command -v kubectl >/dev/null 2>&1 && kubectl config current-context 2>/dev/null;",
        " echo @@aish_ctx_end@@\r",
    );
    let cmd_bytes = probe_cmd.as_bytes();
    let write_rc = unsafe {
        libc::write(
            master_fd,
            cmd_bytes.as_ptr() as *const libc::c_void,
            cmd_bytes.len(),
        )
    };
    if write_rc < 0 {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        debug!(
            master_fd,
            err, "probe_remote_command: write failed, aborting probe"
        );
        return (None, Vec::new());
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];
    let mut idle_polls: u32 = 0;
    let mut saw_end_marker = false;

    while std::time::Instant::now() < deadline {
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
        if sel < 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            // EINTR is benign (signal during select); keep polling until
            // deadline. Anything else (EBADF, EINVAL) means the fd is no
            // longer usable — abort so we don't spin for 5s.
            if err != libc::EINTR {
                debug!(
                    master_fd,
                    err, "probe_remote_command: select failed, aborting probe"
                );
                break;
            }
            continue;
        }
        if sel > 0 && unsafe { libc::FD_ISSET(master_fd, &rfds) } {
            let n =
                unsafe { libc::read(master_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                output.extend_from_slice(&buf[..n as usize]);
                idle_polls = 0;
                if let Ok(s) = std::str::from_utf8(&output) {
                    if s.contains("@@aish_ctx_end@@") {
                        saw_end_marker = true;
                        // One more short drain to catch trailing bytes.
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        while let Some(n) = try_read_fd(master_fd, &mut buf) {
                            output.extend_from_slice(&buf[..n]);
                            if n < buf.len() {
                                break;
                            }
                        }
                        break;
                    }
                }
            } else if n == 0 {
                break;
            } else {
                // n < 0: read error. EAGAIN/EWOULDBLOCK should not reach
                // here (select said readable), so treat any error as
                // fatal for this probe — abort instead of spinning.
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err != libc::EAGAIN && err != libc::EWOULDBLOCK {
                    debug!(
                        master_fd,
                        err, "probe_remote_command: read failed, aborting probe"
                    );
                    break;
                }
            }
        } else {
            idle_polls += 1;
            if !output.is_empty() && idle_polls > 5 && saw_end_marker {
                break;
            }
        }
    }

    let raw = String::from_utf8_lossy(&output);
    let residual = compute_probe_residual(&raw);
    (parse_probe_output(&raw), residual)
}

/// Compute the bytes that fall AFTER the recognized marker-delimited probe
/// region. These trailing bytes are real user-visible output that arrived
/// during the 5s probe window after the marker body (e.g. the next shell
/// prompt, resize echoes, async notifications). The caller must re-inject
/// them into the UI stream so they aren't silently dropped.
///
/// Bytes BEFORE the last `@@aish_ctx_start@@` are deliberately NOT returned.
/// On a real PTY with ECHO enabled, that prefix contains the probe command
/// echo (` echo @@aish_ctx_start@@; id -u; ...; echo @@aish_ctx_end@@\r\n`)
/// reflected by bash before execution. Returning those bytes to the UI
/// leaks the command literal to the user's terminal. The rare cost: if a
/// real async output byte arrives interleaved with the command echo, it is
/// dropped. This is an acceptable tradeoff — such interleaving is
/// vanishingly rare (probe fires once per host on first prompt, when the
/// remote is otherwise idle), while the command-echo leak is deterministic.
///
/// If markers are absent or only the start marker is present, returns empty
/// — in those failure modes the entire `raw` is dominated by the echoed
/// command, so re-injecting it would only ever cause the leak described
/// above.
pub(crate) fn compute_probe_residual(raw: &str) -> Vec<u8> {
    let start_tok = "@@aish_ctx_start@@";
    let end_tok = "@@aish_ctx_end@@";
    let bytes = raw.as_bytes();

    // No start marker: probe never produced output. The raw buffer holds the
    // echoed command at most; drop it to avoid leaking the probe literal.
    let Some(start) = raw.rfind(start_tok) else {
        return Vec::new();
    };
    let after_start = &raw[start + start_tok.len()..];
    // No end marker after start: probe incomplete/timed out. Whatever is in
    // `raw` is the echoed command plus a partial body; nothing safe to
    // re-inject.
    let Some(relative_end) = after_start.find(end_tok) else {
        return Vec::new();
    };
    let end = start + start_tok.len() + relative_end + end_tok.len();
    // Trailing bytes only: anything after the end marker is real output that
    // arrived post-probe (next prompt, resize echoes, etc.).
    bytes[end..].to_vec()
}

/// Non-blocking read helper. Returns Some(n) on success (including n==0 for
/// EOF), None on EAGAIN/EWOULDBLOCK.
fn try_read_fd(fd: i32, buf: &mut [u8]) -> Option<usize> {
    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n >= 0 {
        Some(n as usize)
    } else {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == libc::EAGAIN || err == libc::EWOULDBLOCK {
            None
        } else {
            Some(0)
        }
    }
}

/// Strip trailing `\r` (added by PTY OPOST) and trim surrounding whitespace.
fn trim_probe_line(s: &str) -> String {
    s.trim_end_matches('\r').trim().to_string()
}

/// Two-state danger flag for PS1 coloring. Container marks don't escalate.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DangerLevel {
    None,
    Danger,
}

impl DangerLevel {
    /// Max of two levels — Danger dominates None.
    pub fn max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Danger, _) | (_, Self::Danger) => Self::Danger,
            _ => Self::None,
        }
    }
}

/// Parse an SSH/telnet/mosh/sftp/nc/netcat command into structured form.
/// Returns None for any other command (vim, ls, scp, etc.).
pub(crate) fn parse_ssh_command(command: &str) -> Option<SshCommandInfo> {
    let parts: Vec<&str> = command.split_whitespace().collect();
    let cmd = parts.first()?;
    if !matches!(*cmd, "ssh" | "telnet" | "mosh" | "sftp" | "nc" | "netcat") {
        return None;
    }
    // Options that take an argument. `-J` is preserved into jump_chain.
    let opts_with_arg: &[&str] = &[
        "-p", "-l", "-i", "-o", "-L", "-R", "-S", "-W", "-J", "-b", "-c", "-F", "-I", "-K", "-m",
        "-Q", "-q",
    ];
    let mut jump_chain: Vec<String> = Vec::new();
    let mut iter = parts.iter().skip(1).peekable();
    while let Some(part) = iter.next() {
        if part.starts_with('-') {
            let opt_name = if let Some(eq) = part.find('=') {
                &part[..eq]
            } else {
                *part
            };
            let combined_with_eq = part.contains('=');
            if opts_with_arg.contains(&opt_name) && !combined_with_eq {
                if let Some(arg) = iter.next() {
                    if opt_name == "-J" {
                        jump_chain.extend(arg.split(',').map(|s| s.to_string()));
                    }
                }
            }
            continue;
        }
        // First non-option token is the destination.
        let dest_raw = part.to_string();
        let (user, host) = if let Some(at) = dest_raw.rfind('@') {
            (
                Some(dest_raw[..at].to_string()),
                dest_raw[at + 1..].to_string(),
            )
        } else {
            (None, dest_raw.clone())
        };
        return Some(SshCommandInfo {
            user,
            host,
            jump_chain,
            dest_raw,
        });
    }
    None
}

/// Default connection-timeout (seconds) injected into ssh commands when the
/// user has not specified one. Chosen to be short enough that an unreachable
/// host fails fast (the user sees the error in ~5s rather than waiting for
/// the Linux kernel's ~127s SYN retry) but long enough to accommodate slow
/// networks and high-latency links. The ssh client's `ConnectTimeout`
/// option aborts the connection attempt client-side via an alarm signal,
/// interrupting the kernel `connect()` syscall even though the syscall
/// itself is normally uninterruptible (D-state) — this is what makes the
/// timeout effective where Ctrl+C alone is not.
pub(super) const DEFAULT_SSH_CONNECT_TIMEOUT: u32 = 5;

/// Rewrite an ssh command line to inject `-o ConnectTimeout=N` when no
/// explicit ConnectTimeout is already present. Returns the original line
/// unchanged when:
///   - the command is not an ssh invocation (basename != `ssh`)
///   - the line already mentions `ConnectTimeout` (case-sensitive — ssh's
///     option name is conventionally camel-case)
///   - the line is empty or whitespace-only
///
/// Leading whitespace and trailing characters (including any `\n`) are
/// preserved so the caller can write the result back to the PTY without
/// further adjustment.
///
/// Rationale: without this rewrite, ssh falls back to the kernel TCP SYN
/// retry schedule (~127s on default Linux) when the target is unreachable.
/// During this window the ssh process is in D-state (uninterruptible
/// sleep) inside `connect()` and SIGINT cannot abort it — the user sees
/// aish hang for tens of seconds to a couple of minutes regardless of how
/// many times they press Ctrl+C.
pub(super) fn inject_ssh_connect_timeout(line: &str, timeout_secs: u32) -> String {
    if line.trim().is_empty() {
        return line.to_string();
    }
    if line.contains("ConnectTimeout") {
        return line.to_string();
    }
    let leading_ws_len = line.len() - line.trim_start().len();
    let after_leading = &line[leading_ws_len..];
    let first_token_end = after_leading
        .find(|c: char| c.is_whitespace())
        .unwrap_or(after_leading.len());
    let first_token = &after_leading[..first_token_end];
    let basename = first_token.rsplit('/').next().unwrap_or(first_token);
    if basename != "ssh" {
        return line.to_string();
    }
    let mut result = String::with_capacity(line.len() + 24);
    result.push_str(&line[..leading_ws_len]);
    result.push_str(first_token);
    result.push_str(" -o ConnectTimeout=");
    result.push_str(&timeout_secs.to_string());
    result.push_str(&after_leading[first_token_end..]);
    result
}

/// Handle dossier commands (;remember, ;notes, ;forget, ;refresh).
/// Returns Some(display_text) if handled, None to fall through to AI.
pub(super) fn handle_dossier_command(question: &str, remote_host: Option<&str>) -> Option<String> {
    let host_key = remote_host?;
    let lower = question.to_lowercase();

    // Strip prefix helper: returns content after prefix, handling both
    // "verb " (with space) and "verb" (without space, for Chinese).
    fn strip_prefix<'a>(s: &'a str, prefix_with: &str, prefix_without: &str) -> Option<&'a str> {
        if s.starts_with(prefix_with) {
            Some(&s[prefix_with.len()..])
        } else if s.starts_with(prefix_without) && s.len() > prefix_without.len() {
            // For Chinese verbs, users often don't add a space (e.g., "记住这个")
            let rest = &s[prefix_without.len()..];
            if rest.starts_with(char::is_whitespace) {
                Some(rest.trim_start())
            } else {
                Some(rest)
            }
        } else {
            None
        }
    }

    if let Some(content) = strip_prefix(&lower, "remember ", "remember")
        .or_else(|| strip_prefix(question, "记住 ", "记住"))
    {
        let content = content.trim().to_string();
        if content.is_empty() {
            return Some("Empty note, nothing saved.".to_string());
        }
        let mut profile = aish_hosts::get_or_create_profile(host_key);
        let id = profile.add_note(content);
        match aish_hosts::save_profile(&profile) {
            Ok(()) => Some(format!("Note #{} saved to {}", id, host_key)),
            Err(e) => Some(format!("Failed to save: {}", e)),
        }
    } else if lower == "notes" || lower == "档案" || lower == "dossier" {
        match aish_hosts::load_profile(host_key) {
            Some(profile) => Some(profile.format_display()),
            None => Some(format!("No profile found for {}", host_key)),
        }
    } else if let Some(keyword) = strip_prefix(&lower, "forget ", "forget")
        .or_else(|| strip_prefix(question, "忘记 ", "忘记"))
    {
        let keyword = keyword.trim();
        if keyword.is_empty() {
            return Some("Usage: ;forget <keyword>".to_string());
        }
        match aish_hosts::load_profile(host_key) {
            Some(mut profile) => {
                let removed = profile.remove_notes(keyword);
                if removed > 0 {
                    let _ = aish_hosts::save_profile(&profile);
                    Some(format!(
                        "Removed {} note(s) matching '{}'",
                        removed, keyword
                    ))
                } else {
                    Some(format!("No notes matching '{}'", keyword))
                }
            }
            None => Some(format!("No profile found for {}", host_key)),
        }
    } else if lower == "refresh" {
        match aish_hosts::load_profile(host_key) {
            Some(mut profile) => {
                profile.system = aish_hosts::SystemInfo::default();
                let _ = aish_hosts::save_profile(&profile);
                Some(format!(
                    "Profile for {} cleared. Re-probe on next connection.",
                    host_key
                ))
            }
            None => Some(format!("No profile found for {}", host_key)),
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
