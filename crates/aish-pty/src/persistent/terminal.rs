use std::os::fd::RawFd;

use nix::sys::signal::Signal;
use tracing::debug;

use super::child::{kill_pg, pty_foreground_pgrp, shell_quote_escape};
use super::remote::{DangerLevel, RemoteContextSnapshot, ShellKind, SshCommandInfo};

pub(super) fn write_all_with_retry<F>(buf: &[u8], mut write_once: F) -> bool
where
    F: FnMut(&[u8]) -> Result<usize, i32>,
{
    // Returns true iff every byte of `buf` was handed to `write_once`
    // successfully. EINTR is retried; Ok(0) and other errnos give up early
    // and return false so the caller can decide whether to retry at a
    // higher level (e.g. re-injecting a PS1 marker on the next prompt).
    let mut remaining = buf;
    while !remaining.is_empty() {
        match write_once(remaining) {
            Ok(0) => return false,
            Ok(written) => remaining = &remaining[written.min(remaining.len())..],
            Err(errno) if errno == libc::EINTR => continue,
            Err(errno) => {
                debug!(errno, "failed to forward PTY output to stdout");
                return false;
            }
        }
    }
    true
}

/// Write child output to the real terminal verbatim (plus the CRLF fixup in
/// [`crate::term_stream::normalize_crlf`]).
///
/// aish used to delete terminal device-query *requests* here for commands that
/// were not on the interactive whitelist. That broke full-screen programs: the
/// real terminal never saw the query, so it never answered, and TUI layout /
/// resize anchoring degraded (see `term_stream` module docs). Leaked answers to
/// a line-oriented command are instead filtered out of stdin by
/// [`crate::term_stream::TerminalStreamFilter`], which keeps the same
/// protection without editing the child's byte stream.
pub(super) fn write_stdout_all(buf: &[u8]) {
    let normalized = crate::term_stream::normalize_crlf(buf);
    // Return value intentionally ignored: callers fire-and-forget stdout writes.
    let _ = write_all_with_retry(&normalized, |remaining| {
        let rc = unsafe {
            libc::write(
                libc::STDOUT_FILENO,
                remaining.as_ptr() as *const libc::c_void,
                remaining.len(),
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO))
        } else {
            Ok(rc as usize)
        }
    });
}

/// Forward a terminal window-size change to the child PTY while a command runs.
///
/// `last` carries the size seen on the previous poll. When the real terminal
/// changed, the child PTY is resized and its foreground process group gets
/// SIGWINCH, so TUIs re-layout instead of drawing for the stale geometry (which
/// wraps their frames on the real terminal). Returns true when a resize was
/// forwarded.
pub(crate) fn follow_terminal_resize(master_fd: RawFd, last: &mut Option<(u16, u16)>) -> bool {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if rc < 0 || ws.ws_row == 0 || ws.ws_col == 0 {
        return false;
    }
    let current = (ws.ws_row, ws.ws_col);
    if *last == Some(current) {
        return false;
    }
    *last = Some(current);
    unsafe {
        libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
    }
    // The kernel usually signals the PTY's foreground group on TIOCSWINSZ, but
    // only for the tty the ioctl targeted; signal explicitly so the running
    // program is guaranteed to see it.
    if let Some(fg) = pty_foreground_pgrp(master_fd) {
        let _ = kill_pg(fg, Signal::SIGWINCH);
    }
    true
}

/// Strip ANSI escape sequences from a byte slice, returning the visible
/// text. Used by prompt detection so colorized prompts are recognized.
///
/// Handles the three common escape forms:
/// * CSI: `\x1b[...<letter>` (colours, cursor moves)
/// * OSC: `\x1b]...<BEL>` or `\x1b]...\x1b\\` (terminal title — emitted by
///   bash's default PS1 on most distros)
/// * Other: `\x1b<single char>` (e.g. `\x1b7` save cursor)
fn strip_ansi(data: &[u8]) -> String {
    let s = String::from_utf8_lossy(data);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' {
                        if chars.peek().copied() == Some('\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Heuristic: does this byte slice (assumed to be one terminal line) look
/// like a remote shell prompt?
///
/// Matches bash `[user@host dir]# `, Ubuntu `user@host:dir$ `, zsh `host% `,
/// and similar — including ANSI-coloured variants. Rejects long lines or
/// lines that lack typical prompt punctuation to avoid misclassifying
/// command output that happens to end in `# ` or `$ `.
pub(super) fn looks_like_remote_prompt(line: &[u8]) -> bool {
    if line.is_empty() || line.len() > 200 {
        return false;
    }
    let stripped = strip_ansi(line);
    if stripped.is_empty() || stripped.len() > 80 {
        return false;
    }
    let ends_ok = stripped.ends_with("# ")
        || stripped.ends_with("$ ")
        || stripped.ends_with("% ")
        || stripped.ends_with("> ");
    if !ends_ok {
        return false;
    }
    // Require at least one typical prompt character so command output that
    // coincidentally ends in `# ` is rejected.
    if stripped.contains('@') || stripped.contains('[') || stripped.contains(']') {
        return true;
    }
    // zsh's default prompt is often just `host% ` — no `@`/`[`/`]`. Accept it
    // only when the stem looks like a bare hostname (alphanumeric, `.`, `_`,
    // `-`, no whitespace, at least one letter) so command output trailing in
    // `% ` (e.g. `50% ` progress lines) is not matched.
    if stripped.ends_with("% ") {
        let stem = stripped.trim_end().trim_end_matches('%').trim();
        return !stem.is_empty()
            && !stem.chars().any(char::is_whitespace)
            && stem.chars().any(|c| c.is_ascii_alphabetic())
            && stem
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    }
    false
}

/// Detect whether the last terminal line in `data` looks like a remote
/// shell prompt. Returns true when the chunk ends with a prompt-shaped
/// line (e.g. `[root@host ~]# `, `user@host:~$ `, ANSI-coloured variants).
///
/// Used to find a safe moment to inject the `PS1=...` command that bakes
/// the `[ssh:host]` marker into the remote prompt. We only inject at a
/// clean prompt boundary; injecting mid-line would interrupt the user.
pub(super) fn last_line_is_remote_prompt(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let last_sep = data.iter().rposition(|&b| b == b'\n' || b == b'\r');
    let last_line_start = last_sep.map(|p| p + 1).unwrap_or(0);
    looks_like_remote_prompt(&data[last_line_start..])
}

/// Return the ANSI-stripped last line of `data` if non-empty.
///
/// Mirrors the line-splitting logic in `last_line_is_remote_prompt` so
/// callers can inspect the candidate prompt's content (e.g. to detect
/// zsh `% `-style prompts vs bash `$ `/`# `-style). Returns `None` when
/// the last line is empty (no prompt candidate to inspect).
pub(super) fn stripped_last_line(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let last_sep = data.iter().rposition(|&b| b == b'\n' || b == b'\r');
    let last_line = match last_sep {
        Some(p) => &data[p + 1..],
        None => data,
    };
    if last_line.is_empty() {
        return None;
    }
    Some(strip_ansi(last_line).into_bytes())
}

/// Build the bash command that prepends a yellow `[ssh:host]` marker to
/// the remote PS1. Uses `\[\]` readline zero-width markers so bash's own
/// cursor-column tracking accounts for the colour escapes correctly —
/// arrow keys, Ctrl-R and Tab completion all keep working.
///
/// `\e` is bash's PS1 escape for ASCII ESC (shorter than `\033`). The
/// trailing `printf '\33[A\33[J'` moves the cursor up one line (where bash
/// echoed this very `PS1=...` command) and erases from there to end of
/// screen — this reliably clears the echo even when it wraps across
/// multiple visual lines on narrow terminals.
///
/// The leading space keeps the command out of bash's history list on
/// any system with `HISTCONTROL=ignorespace` or `ignoreboth` (the
/// default on most Linux distros, including UOS). Without it, the user
/// would see this injection every time they press Up arrow.
///
/// Build the bash command that injects an environment-aware prefix into
/// the remote PS1. The prefix is split into:
///
/// - **static** (baked into the PS1 literal): `[ssh:user@host ⤴ jumps | shell | container | kube:ctx]`
///   wrapped in `\[\]` so bash's readline treats color escapes as zero-width.
/// - **live** (updated by `__aish_ctx_hook` each prompt): git branch, venv
///   name, sudo-escalation `[ROOT]` badge.
///
/// When `enable_git=false` or `shell_type != Bash`, falls back to a minimal
/// legacy-style injection with no hook (matches pre-#249 behavior).
///
/// The host string is shell-quoted before splicing into the single-quoted
/// PS1 literal. `parse_ssh_command` is regex-based and could in principle
/// produce a value containing `'`, which would otherwise break out of the
/// PS1 assignment and let arbitrary bytes run on the remote shell. Quoting
/// collapses that risk to a benignly-mangled PS1.
pub(crate) fn build_ps1_marker_command(
    info: &SshCommandInfo,
    snapshot: &RemoteContextSnapshot,
    danger: DangerLevel,
    enable_git: bool,
    show_venv: bool,
    show_container: bool,
    show_kube: bool,
) -> Vec<u8> {
    let color_code = match danger {
        DangerLevel::Danger => "31;1",
        DangerLevel::None => "33",
    };
    let user_at = match &info.user {
        Some(u) if !u.is_empty() => format!("{}@", u),
        _ => String::new(),
    };
    let jumps = info.display_jumps();
    // Legacy fallback: minimal `[ssh:host]` literal. Non-bash shells can't
    // host the PROMPT_COMMAND hook, and the DejaGnu opt-out test expects no
    // `| seg` after the marker in this path.
    if !enable_git || !matches!(snapshot.shell_type, ShellKind::Bash) {
        let static_parts = format!("[ssh:{}{}{}]", user_at, info.host, jumps);
        let prefix = format!("\\[\\e[{}m\\]{}\\[\\e[0m\\]", color_code, static_parts);
        let cmd = format!(
            " PS1={}\"$PS1\"; printf '\\33[A\\33[J'\r",
            shell_quote_escape(&prefix)
        );
        return cmd.into_bytes();
    }

    let shell_name = "bash";
    let container_seg = match &snapshot.container {
        Some(c) if show_container && !c.is_empty() => format!(" | {}", c),
        _ => String::new(),
    };
    let kube_seg = match &snapshot.kube_context {
        Some(ctx) if show_kube && !ctx.is_empty() => format!(" | kube:{}", ctx),
        _ => String::new(),
    };

    let static_parts = format!(
        "[ssh:{}{}{} | {}{}{}]",
        user_at, info.host, jumps, shell_name, container_seg, kube_seg
    );

    let prefix = format!("\\[\\e[{}m\\]{}\\[\\e[0m\\]", color_code, static_parts);

    // Live segments (venv/git/ROOT) must be plain text — no ANSI colour.
    // Bash only parses `\[ \]` from the literal PS1, not from variable
    // expansion; embedding ESC bytes in `__aish_ctx_live` would let readline
    // count them as visible columns and break Up/Down history navigation.
    //   * Leading space → HISTCONTROL=ignorespace keeps this out of history.
    //   * ${PROMPT_COMMAND[*]} collapses array form (bash 5.1+) to string.
    //   * The leading space before __aish_ctx_hook() makes the start anchor
    //     unambiguous (user input never starts with a space) — the echo
    //     strip path relies on this.
    //   * `concat!`/`format!` with explicit spaces: Rust's `\` line
    //     continuation strips leading whitespace.
    //   * `__aish_ctx_hook()` is defined FIRST so the echo-strip anchor sits
    //     at offset 0 of the injected command.
    let was_root_lit = if info.user.as_deref() == Some("root") {
        "1"
    } else {
        "0"
    };
    let venv_block = if show_venv {
        concat!(
            " local v=\"$VIRTUAL_ENV\";",
            " [ -z \"$v\" ] && v=\"$CONDA_DEFAULT_ENV\";",
            " if [ -n \"$v\" ]; then",
            " __aish_ctx_live=\"${__aish_ctx_live}|$(basename \"$v\")\";",
            " fi;",
        )
    } else {
        ""
    };
    let body = format!(
        concat!(
            " __aish_ctx_hook() {{",
            " __aish_ctx_live=\"\";",
            " {venv_block}",
            " local b;",
            " if b=$(git symbolic-ref --short HEAD 2>/dev/null); then",
            " __aish_ctx_live=\"${{__aish_ctx_live}}|\"$b;",
            " fi;",
            " if [ \"$EUID\" = 0 ] && [ \"{was_root}\" != \"1\" ]; then",
            " __aish_ctx_live=\"${{__aish_ctx_live}}[ROOT]\";",
            " fi;",
            " if [ -n \"$__aish_orig_pc\" ]; then",
            " eval \"$__aish_orig_pc\" 2>/dev/null || true;",
            " fi;",
            " }};",
            " __aish_orig_pc=\"${{PROMPT_COMMAND[*]}}\";",
            " __aish_ctx_live=\"\";",
            " PROMPT_COMMAND=__aish_ctx_hook;",
        ),
        venv_block = venv_block,
        was_root = was_root_lit
    );

    let ps1_prefix = format!("{}${{__aish_ctx_live}} ", prefix);
    let cmd = format!(
        "{} PS1={}\"$PS1\"; printf '\\33[A\\33[J'\r",
        body,
        shell_quote_escape(&ps1_prefix)
    );
    cmd.into_bytes()
}

/// Active PS1-echo suppression state. Installed whenever we write a PS1
/// marker command to `master_fd`, used to strip the resulting PTY echo
/// before it reaches the user's terminal.
///
/// `remaining` decrements per stripped echo. After it hits 0 (or after the
/// 10-second safety timeout) the suppressor becomes inert.
pub(crate) struct Ps1EchoSuppressor {
    /// The literal command bytes we wrote to master_fd (host-substituted,
    /// including the trailing `\r`).
    pub(crate) pattern: Vec<u8>,
    /// How many echoes we still expect to strip.
    pub(crate) remaining: u8,
    /// When the suppressor was installed — used for the safety timeout.
    pub(crate) started: std::time::Instant,
    /// Bytes from the trailing edge of the previous chunk that could be the
    /// start of a pattern match but couldn't be confirmed because the match
    /// would extend past the chunk boundary. Prepended to the next chunk so a
    /// pattern split across two PTY reads is still stripped. Used by the
    /// byte-exact path only.
    pub(crate) pending: Vec<u8>,
    /// When Some, an echo's `\r\n` has been stripped (ERASE_LINE emitted) but
    /// the trailing `printf '\33[A\33[J'` sequence — which bash sends as the
    /// last step of the injected command — has only partially arrived. Holds
    /// the bytes after the echo's `\n` that could still be a prefix of
    /// PRINTF_ERASE. Without this, a chunk boundary between `\n` and
    /// `\x1b[A\x1b[J` would let the cursor-positioning escapes leak to the
    /// user's terminal and corrupt cursor tracking.
    pub(crate) pending_printf_erase: Option<Vec<u8>>,
}

impl Ps1EchoSuppressor {
    /// Maximum lifetime of a suppressor. If echoes haven't arrived by this
    /// point, give up so we don't accidentally strip legitimate output
    /// containing `PS1=...` text the user might type later.
    pub(crate) const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
}

/// Construct a suppressor for a freshly-injected PS1 marker. The `pattern`
/// matches what `build_ps1_marker_command(info, snapshot, ...)` produced.
pub(crate) fn build_ps1_echo_suppressor(
    info: &SshCommandInfo,
    snapshot: &RemoteContextSnapshot,
    danger: DangerLevel,
    enable_git: bool,
    show_venv: bool,
    show_container: bool,
    show_kube: bool,
) -> Ps1EchoSuppressor {
    Ps1EchoSuppressor {
        pattern: build_ps1_marker_command(
            info,
            snapshot,
            danger,
            enable_git,
            show_venv,
            show_container,
            show_kube,
        ),
        remaining: 2,
        started: std::time::Instant::now(),
        pending: Vec::new(),
        pending_printf_erase: None,
    }
}

/// Strip the injected PS1 marker echo from `data`.
///
/// Two strategies, selected by `pattern` shape:
///
/// - **Byte-exact** (`strip_ps1_echo_exact`): for the short legacy injection
///   (~70 bytes). Pattern matches the echo byte-for-byte and tolerates
///   chunk-boundary splits via `pending`.
///
/// - **Anchor-based** (`strip_ps1_echo_anchor`): for the long git-aware
///   injection (~410 bytes). Bash readline inserts wrap artifacts (bare
///   `\r`, extra spaces) at terminal-width boundaries that break byte-exact
///   matching, so we anchor on ` __aish_ctx_hook()` plus the next `\n`
///   and strip everything in between.
pub(crate) fn strip_ps1_echo(data: &[u8], sup: &mut Ps1EchoSuppressor) -> Vec<u8> {
    if sup.remaining == 0 || sup.pattern.is_empty() {
        return data.to_vec();
    }
    let uses_anchor_strategy = find_subslice(&sup.pattern, b"__aish_ctx_hook()").is_some();
    if uses_anchor_strategy {
        strip_ps1_echo_anchor(data, sup)
    } else {
        strip_ps1_echo_exact(data, sup)
    }
}

/// Echo count armed at injection time. The suppressor is built with
/// `remaining = 2` (one for local-PTY echo, one for remote-bash echo).
/// Both strip strategies key off this constant to decide how aggressively
/// to buffer pending bytes after the first echo has already been consumed.
/// Hoisted to module scope so `strip_ps1_echo_exact` and
/// `strip_ps1_echo_anchor` cannot drift apart.
const PS1_ECHO_INITIAL_REMAINING: u8 = 2;

/// Minimum trailing-prefix length worth buffering once at least one echo
/// has been stripped. Below this threshold a partial anchor/pattern prefix
/// is treated as user input and emitted immediately. Without this gate,
/// the spacebar would appear dead for ~10s after every injection because
/// both patterns start with `' '` — a single space looks like the start of
/// a split echo. The value is conservative: the smallest realistic echo
/// fragment is far longer than 5 bytes.
const PS1_ECHO_MIN_PREFIX_AFTER_STRIP: usize = 5;

/// Byte-exact strip for the legacy short injection. See `strip_ps1_echo`.
fn strip_ps1_echo_exact(data: &[u8], sup: &mut Ps1EchoSuppressor) -> Vec<u8> {
    // `PS1_ECHO_INITIAL_REMAINING` / `PS1_ECHO_MIN_PREFIX_AFTER_STRIP` are
    // shared with `strip_ps1_echo_anchor` — see their definitions at module
    // scope for the rationale (spacebar-dead-after-injection regression).
    let combined: Vec<u8> = if sup.pending.is_empty() {
        data.to_vec()
    } else {
        let mut v = std::mem::take(&mut sup.pending);
        v.extend_from_slice(data);
        v
    };
    let mut out: Vec<u8> = Vec::with_capacity(combined.len());
    let mut cursor: usize = 0;
    while sup.remaining > 0 && cursor < combined.len() {
        let region = &combined[cursor..];
        let pos = match find_subslice(region, &sup.pattern) {
            Some(p) => p,
            None => {
                let min_prefix = if sup.remaining < PS1_ECHO_INITIAL_REMAINING {
                    PS1_ECHO_MIN_PREFIX_AFTER_STRIP
                } else {
                    1
                };
                let split = (0..region.len())
                    .find(|&i| {
                        let suffix = &region[i..];
                        suffix.len() >= min_prefix
                            && suffix.len() <= sup.pattern.len()
                            && sup.pattern.starts_with(suffix)
                    })
                    .unwrap_or(region.len());
                out.extend_from_slice(&region[..split]);
                if split < region.len() {
                    sup.pending.extend_from_slice(&region[split..]);
                }
                cursor = combined.len();
                break;
            }
        };
        out.extend_from_slice(&region[..pos]);
        cursor += pos + sup.pattern.len();
        sup.remaining = sup.remaining.saturating_sub(1);
    }
    if cursor < combined.len() {
        out.extend_from_slice(&combined[cursor..]);
    }
    out
}

/// Anchor-based strip for the long git-aware injection.
///
/// Find the start anchor ` __aish_ctx_hook()` (leading space makes it
/// specific to our injection — bash function definitions in user input
/// never start with a space), then the next `\n` (bash command terminator),
/// then optionally `\x1b[A\x1b[J` (the trailing printf's cursor-up + erase).
/// Strip everything from the previous `\n` boundary (or the anchor if none)
/// through the end of the printf erase sequence. Single-shot: the full
/// echo must be visible in the current `data` slice; if any piece is
/// missing the suppressor is dropped and `data` passes through unchanged.
/// After strip, `remaining = 0` so the caller discards the suppressor.
///
/// `ERASE_LINE` is emitted in the output so the terminal wipes the line
/// where the initial remote prompt sat (it was displayed to the user in
/// a prior chunk before we could strip it); the new prompt then arrives
/// in the next chunk on a clean line.
fn strip_ps1_echo_anchor(data: &[u8], sup: &mut Ps1EchoSuppressor) -> Vec<u8> {
    const START_ANCHOR: &[u8] = b" __aish_ctx_hook()";
    const PRINTF_ERASE: &[u8] = b"\x1b[A\x1b[J";
    const ERASE_LINE: &[u8] = b"\r\x1b[2K";
    // Upper bound on bytes buffered while waiting for the rest of a split
    // echo. The git-aware injection is ~410 bytes; 1 KiB covers that plus
    // readline wrap artifacts. Beyond this the suppressor gives up and
    // flushes pending so a stray anchor fragment can't swallow an unbounded
    // amount of real output.
    const PENDING_LIMIT: usize = 1024;
    // `PS1_ECHO_INITIAL_REMAINING` / `PS1_ECHO_MIN_PREFIX_AFTER_STRIP` are
    // shared with `strip_ps1_echo_exact` at module scope — see comments there.

    let mut out: Vec<u8> = Vec::with_capacity(data.len() + 16);

    // If the previous chunk left us with bytes that could still be a prefix
    // of PRINTF_ERASE (i.e. we committed an echo strip but the trailing
    // `\x1b[A\x1b[J` hadn't fully arrived), resolve that state first.
    // Without this branch, those bytes would leak to the user's terminal
    // and corrupt cursor tracking — bash/readline would think the cursor
    // is one line below where it visually is, causing symptoms like
    // "cursor position abnormal" and "space needs multiple presses".
    let combined: Vec<u8> = if let Some(pending) = sup.pending_printf_erase.take() {
        let mut v = pending;
        v.extend_from_slice(data);
        // We have at least 1 byte after the echo's \n. Decide whether the
        // combined buffer confirms or refutes PRINTF_ERASE.
        if v.len() >= PRINTF_ERASE.len() {
            if v.starts_with(PRINTF_ERASE) {
                // PRINTF_ERASE confirmed — strip it. This finalises the
                // echo we partially stripped last chunk.
                sup.remaining = sup.remaining.saturating_sub(1);
                v[PRINTF_ERASE.len()..].to_vec()
            } else {
                // Enough bytes and they don't match — no PRINTF_ERASE was
                // sent. Emit the held bytes (they're real output) and
                // finalise the echo.
                out.extend_from_slice(&v);
                sup.remaining = sup.remaining.saturating_sub(1);
                Vec::new()
            }
        } else if PRINTF_ERASE.starts_with(&v) {
            // Still a strict prefix of PRINTF_ERASE — keep buffering until
            // we can confirm or refute.
            sup.pending_printf_erase = Some(v);
            return out;
        } else {
            // Shorter than PRINTF_ERASE and not a prefix — definitely not
            // PRINTF_ERASE. Emit and finalise.
            out.extend_from_slice(&v);
            sup.remaining = sup.remaining.saturating_sub(1);
            Vec::new()
        }
    } else if sup.pending.is_empty() {
        data.to_vec()
    } else {
        let mut v = std::mem::take(&mut sup.pending);
        v.extend_from_slice(data);
        v
    };

    // Loop over echoes: build_ps1_echo_suppressor arms `remaining = 2`
    // because the injected command can be echoed twice (local PTY echo +
    // remote bash echo). Strip each occurrence independently so neither
    // leaks to the terminal.
    let mut cursor: usize = 0;
    while sup.remaining > 0 && cursor < combined.len() {
        let region = &combined[cursor..];
        let anchor_rel = match find_subslice(region, START_ANCHOR) {
            Some(s) => s,
            None => {
                // Once at least one echo has been stripped, the second
                // echo (when it exists at all) arrives back-to-back
                // with the first. Holding back a short trailing prefix
                // of START_ANCHOR at this point would swallow user
                // keystrokes — a literal space is the most common
                // victim since START_ANCHOR begins with `' '`, and the
                // symptom is the spacebar appearing dead for ~10s
                // (until the suppressor's safety timeout fires). Only
                // buffer prefixes long enough to plausibly be a real
                // anchor fragment.
                let min_prefix = if sup.remaining < PS1_ECHO_INITIAL_REMAINING {
                    PS1_ECHO_MIN_PREFIX_AFTER_STRIP
                } else {
                    1
                };
                let split = (0..region.len())
                    .find(|&i| {
                        let suffix = &region[i..];
                        suffix.len() >= min_prefix
                            && suffix.len() <= START_ANCHOR.len()
                            && START_ANCHOR.starts_with(suffix)
                    })
                    .unwrap_or(region.len());
                out.extend_from_slice(&region[..split]);
                if split < region.len() {
                    sup.pending.extend_from_slice(&region[split..]);
                }
                if sup.pending.len() > PENDING_LIMIT {
                    out.append(&mut sup.pending);
                    sup.remaining = 0;
                }
                return out;
            }
        };

        let abs_anchor = cursor + anchor_rel;
        let after_anchor = abs_anchor + START_ANCHOR.len();
        let newline_rel = match combined[after_anchor..].iter().position(|&b| b == b'\n') {
            Some(p) => p,
            None => {
                // Anchor found but the command echo hasn't terminated yet.
                // Hold back the line containing the anchor; emit everything
                // before it.
                let strip_start = match combined[cursor..abs_anchor]
                    .iter()
                    .rposition(|&b| b == b'\n')
                {
                    Some(p) => cursor + p + 1,
                    None => cursor,
                };
                out.extend_from_slice(&combined[cursor..strip_start]);
                sup.pending.extend_from_slice(&combined[strip_start..]);
                if sup.pending.len() > PENDING_LIMIT {
                    out.append(&mut sup.pending);
                    sup.remaining = 0;
                }
                return out;
            }
        };
        let after_newline = after_anchor + newline_rel + 1;

        let strip_start = match combined[cursor..abs_anchor]
            .iter()
            .rposition(|&b| b == b'\n')
        {
            Some(p) => cursor + p + 1,
            None => abs_anchor,
        };

        // Decide where this strip ends. Three cases:
        //   1. PRINTF_ERASE fully present → strip through it.
        //   2. PRINTF_ERASE refuted (enough bytes, no match) → strip
        //      through the echo's \n only.
        //   3. PRINTF_ERASE could still be arriving (chunk ended at or
        //      inside a prefix of PRINTF_ERASE) → emit ERASE_LINE now,
        //      buffer the bytes after \n, and DON'T decrement remaining.
        //      The next chunk resolves case 1 vs 2 via the preamble above.
        let end = if combined.len() >= after_newline + PRINTF_ERASE.len() {
            if &combined[after_newline..after_newline + PRINTF_ERASE.len()] == PRINTF_ERASE {
                after_newline + PRINTF_ERASE.len()
            } else {
                after_newline
            }
        } else {
            let tail = &combined[after_newline..];
            if PRINTF_ERASE.starts_with(tail) {
                // Case 3: emit ERASE_LINE and buffer the pending prefix.
                out.extend_from_slice(&combined[cursor..strip_start]);
                out.extend_from_slice(ERASE_LINE);
                sup.pending_printf_erase = Some(tail.to_vec());
                return out;
            }
            after_newline
        };

        out.extend_from_slice(&combined[cursor..strip_start]);
        out.extend_from_slice(ERASE_LINE);
        cursor = end;
        sup.remaining = sup.remaining.saturating_sub(1);
    }

    if cursor < combined.len() {
        out.extend_from_slice(&combined[cursor..]);
    }
    out
}

/// Find the first occurrence of `needle` in `haystack`. Equivalent to
/// `haystack.windows(needle.len()).position(|w| w == needle)` but
/// handles `needle.len() > haystack.len()` gracefully (returns None).
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests;
