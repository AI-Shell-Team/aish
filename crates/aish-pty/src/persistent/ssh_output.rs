use super::remote::parse_ssh_command;
use super::terminal::looks_like_remote_prompt;

pub(super) fn strip_ansi_escapes(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    // CSI sequence: skip parameter/intermediate bytes + final byte
                    i += 2;
                    while i < bytes.len() && !((0x40..=0x7e).contains(&bytes[i])) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence: skip until BEL or ST
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    i += 2; // two-byte escape
                }
            }
        } else if bytes[i] == 0x0d {
            // Treat bare CR (without LF) as whitespace — shells use
            // CR to redraw the current line during interactive editing.
            i += 1;
        } else if bytes[i] == 0x08 {
            // BS (backspace) — remove last char from result.
            // Terminals use BS to correct typos in echoed input.
            if !result.is_empty() {
                pop_last_utf8_from_string(&mut result);
            }
            i += 1;
        } else {
            // Preserve complete UTF-8 characters instead of pushing
            // individual bytes (which would break CJK/multi-byte text).
            let start = i;
            if bytes[i] & 0x80 == 0 {
                // ASCII — single byte
                i += 1;
            } else if bytes[i] & 0xE0 == 0xC0 {
                // 2-byte UTF-8
                i += 2;
            } else if bytes[i] & 0xF0 == 0xE0 {
                // 3-byte UTF-8
                i += 3;
            } else if bytes[i] & 0xF8 == 0xF0 {
                // 4-byte UTF-8
                i += 4;
            } else {
                // Stray continuation byte — skip
                i += 1;
                continue;
            }
            // Clamp to slice bounds in case of truncated UTF-8
            let end = i.min(bytes.len());
            if end > start {
                // from_utf8 is safe here because the input `s` is valid UTF-8
                // and we are slicing at character boundaries (or skipping).
                result.push_str(&s[start..end]);
            }
        }
    }
    result
}

/// Pop the last complete UTF-8 character from a String.
fn pop_last_utf8_from_string(s: &mut String) {
    let last_char_len = s.chars().last().map(|c| c.len_utf8()).unwrap_or(0);
    s.truncate(s.len() - last_char_len);
}

/// Find where a trailing shell prompt begins on `line`, if any.
fn prompt_suffix_start(line: &str) -> Option<usize> {
    // Include an injected SSH marker prefix such as `[ssh:host] `.
    if let Some(pos) = line.find("[ssh:") {
        if looks_like_remote_prompt(&line.as_bytes()[pos..]) {
            return Some(pos);
        }
    }
    // Bracket-delimited prompt such as `[user@host dir]$ `.
    if let Some(pos) = line.rfind('[') {
        if looks_like_remote_prompt(&line.as_bytes()[pos..]) {
            return Some(pos);
        }
    }
    // `user@host:~$ ` prompt, possibly preceded by output on the same line.
    if let Some(at) = line.rfind('@') {
        let mut start = at;
        while start > 0 {
            let Some(ch) = line[..start].chars().next_back() else {
                break;
            };
            if ch.is_whitespace() || ch == '[' || ch == ']' {
                break;
            }
            start -= ch.len_utf8();
        }
        if looks_like_remote_prompt(&line.as_bytes()[start..]) {
            return Some(start);
        }
    }
    // Bare zsh/fish prompt token such as `host% `.
    let token_start = line
        .trim_end()
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    if token_start < line.len() && looks_like_remote_prompt(&line.as_bytes()[token_start..]) {
        return Some(token_start);
    }
    if looks_like_remote_prompt(line.as_bytes()) {
        return Some(0);
    }
    None
}

/// Strip ANSI escapes and trim a detected trailing shell prompt from captured
/// output, preserving all output when no prompt is recognized.
pub(super) fn strip_ansi_and_prompt(raw: &str) -> String {
    let clean = strip_ansi_escapes(raw);
    let trimmed = clean.trim_end_matches('\n');
    if trimmed.trim().is_empty() {
        return String::new();
    }
    let (prefix, last_line) = match trimmed.rfind('\n') {
        Some(idx) => (&trimmed[..=idx], &trimmed[idx + 1..]),
        None => ("", trimmed),
    };
    let kept = match prompt_suffix_start(last_line) {
        Some(pos) => format!("{}{}", prefix, &last_line[..pos]),
        None => trimmed.to_string(),
    };
    kept.trim().to_string()
}

/// Clean PTY output: strip ANSI, command echo, trailing prompt.
pub(super) fn clean_pty_output(raw: &str, command: &str) -> String {
    // Strip ANSI escape sequences.
    let re = regex_simple();
    let text = re.replace_all(raw, "").to_string();

    // CRLF -> LF.
    let text = text.replace("\r\n", "\n").replace('\r', "");

    // Remove command echo.
    let cmd_trimmed = command.trim();
    if let Some(pos) = text.find(cmd_trimmed) {
        let after = &text[pos + cmd_trimmed.len()..];
        // Skip to next newline after the echo.
        if let Some(nl) = after.find('\n') {
            let cleaned = after[nl + 1..].to_string();
            return strip_auth_interaction_noise(&cleaned, command);
        }
    }

    strip_auth_interaction_noise(&text, command)
}

fn strip_auth_interaction_noise(text: &str, command: &str) -> String {
    if !command_may_prompt_for_auth(command) {
        return text.trim().to_string();
    }

    text.lines()
        .filter(|line| !is_auth_interaction_line(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn command_may_prompt_for_auth(command: &str) -> bool {
    let lower = command.to_lowercase();
    lower.contains("sudo")
        || lower.starts_with("su ")
        || lower == "su"
        || lower.contains(" su ")
        || lower.starts_with("ssh ")
        || lower.contains(" ssh ")
}

fn is_auth_interaction_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }

    let lower = trimmed.to_lowercase();
    lower.contains("password:")
        || lower.ends_with("password")
        || lower.contains("password for ")
        || trimmed.contains("请输入密码")
        || trimmed.contains("密码：")
        || trimmed.contains("验证成功")
        || trimmed.contains("认证成功")
        || lower.contains("authentication successful")
        || lower.contains("authentication succeeded")
}

fn regex_simple() -> regex::Regex {
    regex::Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").unwrap()
}

/// Detect unclosed heredoc in a shell command and close it.
/// Returns the command with missing heredoc closing delimiters appended.
/// e.g. "cat > f << 'EOF'" → "cat > f << 'EOF'\nEOF"
pub(super) fn close_unclosed_heredoc(cmd: &str) -> String {
    let bytes = cmd.as_bytes();
    let mut i = 0;
    let len = bytes.len();
    let mut result = cmd.to_string();
    let mut appended = false;

    while i + 1 < len {
        if bytes[i] == b'<' && bytes[i + 1] == b'<' {
            // Skip << and optional -
            let mut j = i + 2;
            if j < len && bytes[j] == b'-' {
                j += 1;
            }
            // Skip whitespace
            while j < len && bytes[j] == b' ' {
                j += 1;
            }
            // Skip optional quote
            if j < len && (bytes[j] == b'\'' || bytes[j] == b'"') {
                j += 1;
            }
            // Extract delimiter word
            let delim_start = j;
            while j < len
                && ![b' ', b'\n', b'\r', b';', b'&', b'|', b'<', b'>', b'#'].contains(&bytes[j])
                && bytes[j] != b'\''
                && bytes[j] != b'"'
            {
                j += 1;
            }
            let delimiter = &cmd[delim_start..j];

            if !delimiter.is_empty() {
                // Check if delimiter appears as a standalone line after the <<
                let search_start = if appended { 0 } else { j.min(len) };
                let rest = &result[search_start..];
                let closed = rest.lines().any(|line| line.trim() == delimiter);
                if !closed {
                    result.push('\n');
                    result.push_str(delimiter);
                    appended = true;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }

    result
}

/// Return whether the submitted shell source contains a here-document whose
/// delimiter never appears in the corresponding body. Output text is not
/// evidence because a command can print Bash's warning verbatim.
pub(super) fn command_has_unclosed_heredoc(cmd: &str) -> bool {
    if !cmd.contains("<<") {
        return false;
    }

    let mut pending = Vec::<(String, bool)>::new();
    let mut quote = 0u8;

    for line in cmd.lines() {
        if let Some((delimiter, strip_tabs)) = pending.first() {
            let candidate = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delimiter {
                pending.remove(0);
            }
            continue;
        }

        scan_heredoc_operators(line, &mut quote, &mut pending);
    }

    !pending.is_empty()
}

fn scan_heredoc_operators(line: &str, quote: &mut u8, pending: &mut Vec<(String, bool)>) {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match *quote {
            1 => {
                if bytes[index] == b'\'' {
                    *quote = 0;
                }
                index += 1;
            }
            2 => {
                if bytes[index] == b'\\' && index + 1 < bytes.len() {
                    index += 2;
                } else {
                    if bytes[index] == b'"' {
                        *quote = 0;
                    }
                    index += 1;
                }
            }
            _ => match bytes[index] {
                b'\\' => index = (index + 2).min(bytes.len()),
                // `<<` inside an arithmetic context is a left shift, not a
                // here-document operator: `$((1<<3))`, `((n=1<<3))`, `$[1<<3]`.
                b'$' if bytes[index + 1..].starts_with(b"((") => {
                    index = skip_balanced(bytes, index + 3, b'(', b')');
                }
                b'(' if bytes.get(index + 1) == Some(&b'(') => {
                    index = skip_balanced(bytes, index + 2, b'(', b')');
                }
                b'$' if bytes.get(index + 1) == Some(&b'[') => {
                    index = skip_balanced(bytes, index + 2, b'[', b']');
                }
                b'\'' => {
                    *quote = 1;
                    index += 1;
                }
                b'"' => {
                    *quote = 2;
                    index += 1;
                }
                b'#' if index == 0 || bytes[index - 1].is_ascii_whitespace() => break,
                b'<' if index + 1 < bytes.len() && bytes[index + 1] == b'<' => {
                    if index + 2 < bytes.len() && bytes[index + 2] == b'<' {
                        index += 3;
                        continue;
                    }

                    let (delimiter, strip_tabs, next) = parse_heredoc_delimiter(bytes, index + 2);
                    if let Some(delimiter) = delimiter {
                        pending.push((delimiter, strip_tabs));
                        index = next;
                    } else {
                        index += 2;
                    }
                }
                _ => index += 1,
            },
        }
    }
}

/// Skip a balanced `open`/`close` pair so operators inside an arithmetic or
/// index expression are not read as shell word operators.
fn skip_balanced(bytes: &[u8], mut index: usize, open: u8, close: u8) -> usize {
    let mut depth = 1usize;
    while index < bytes.len() {
        match bytes[index] {
            b if b == open => depth += 1,
            b if b == close => {
                depth -= 1;
                if depth == 0 {
                    return (index + 1).min(bytes.len());
                }
            }
            _ => {}
        }
        index += 1;
    }
    bytes.len()
}

fn parse_heredoc_delimiter(bytes: &[u8], mut index: usize) -> (Option<String>, bool, usize) {
    let mut strip_tabs = false;
    if bytes.get(index) == Some(&b'-') {
        strip_tabs = true;
        index += 1;
    }
    while bytes
        .get(index)
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        index += 1;
    }

    let mut delimiter = Vec::new();
    let mut word_quote = 0u8;
    while index < bytes.len() {
        let byte = bytes[index];
        match word_quote {
            1 => {
                if byte == b'\'' {
                    word_quote = 0;
                } else {
                    delimiter.push(byte);
                }
                index += 1;
            }
            2 => {
                if byte == b'\\' && index + 1 < bytes.len() {
                    delimiter.push(bytes[index + 1]);
                    index += 2;
                } else {
                    if byte == b'"' {
                        word_quote = 0;
                    } else {
                        delimiter.push(byte);
                    }
                    index += 1;
                }
            }
            _ => match byte {
                b'\'' => {
                    word_quote = 1;
                    index += 1;
                }
                b'"' => {
                    word_quote = 2;
                    index += 1;
                }
                b'\\' if index + 1 < bytes.len() => {
                    delimiter.push(bytes[index + 1]);
                    index += 2;
                }
                b' ' | b'\t' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' => break,
                _ => {
                    delimiter.push(byte);
                    index += 1;
                }
            },
        }
    }

    if delimiter.is_empty() {
        (None, strip_tabs, index)
    } else {
        (
            Some(String::from_utf8_lossy(&delimiter).into_owned()),
            strip_tabs,
            index,
        )
    }
}

/// Detect if PTY output looks like a continuation prompt (PS2: `> `).
/// Used to detect stuck heredoc/quote states after command injection.
pub(super) fn looks_like_continuation_prompt(output: &[u8]) -> bool {
    if output.is_empty() {
        return false;
    }
    let stripped = strip_ansi_escapes(&String::from_utf8_lossy(output));
    let lines: Vec<&str> = stripped.lines().collect();
    if let Some(last_line) = lines.last() {
        let trimmed_line = last_line.trim();
        return trimmed_line == ">" || trimmed_line.ends_with("> ");
    }
    false
}

/// Scan PTY output for an SSH command and extract the target host.
/// Only checks complete lines (terminated by \r\n) so that partial
/// typing echoes don't trigger false positives.
///
/// Accepts one shape:
/// * Line has ` ssh ` in the middle, with the **prefix ending in a shell
///   prompt terminator** (`#`, `$`, `%`, `>`). This is the shape produced
///   when the user runs ssh from inside an already-connected remote bash
///   — bash redraws the line as `<prompt> ssh ...`, then echoes it on
///   Enter. The terminator check rejects command output that happens to
///   mention ssh (e.g. `w | grep ssh` prints `root pts/1 ... 0.05s ssh
///   -l root 10.10.17.243` — the prefix ends with `s`, not a prompt
///   terminator).
///
/// Bare `ssh ` at the start of a line is intentionally NOT accepted: the
/// outer session's initial ssh command is echoed verbatim at the top of
/// the PTY (no prompt prefix), and treating it as a nested session would
/// push a fake stack frame and re-enable PS1 injection against the local
/// prompt after disconnect. Callers that need to detect a freshly submitted
/// outer ssh command should use stdin shadowing, not this scan.
pub(super) fn scan_output_for_ssh_host(output: &str) -> Option<String> {
    // Only scan up to the last newline — anything after it is an
    // incomplete line (user still typing, reverse-i-search, etc.).
    let scanable = match output.rfind('\n') {
        Some(pos) => &output[..pos + 1],
        None => return None,
    };
    // Split on \r AND \n BEFORE strip_ansi_escapes, because
    // strip_ansi_escapes removes bare \r (used by bash to redraw
    // lines during reverse-i-search).  Without splitting on \r first,
    // the search display and the redrawn command merge into one
    // line — the merged line contains `(reverse-i-search)` and gets
    // skipped, hiding the real command.
    for segment in scanable.split(|c| c == '\n' || c == '\r') {
        // Truncate at the first run of 2+ consecutive \x08 bytes.
        // After Ctrl+R Enter, bash redraws [prompt]$ command then sends
        // a burst of backspaces for cursor repositioning.  strip_ansi_escapes
        // would apply these as character deletions, eating the command text.
        let seg_bytes = segment.as_bytes();
        let mut trunc_len = seg_bytes.len();
        let mut k = 0;
        while k < seg_bytes.len() {
            if seg_bytes[k] == 0x08 {
                let run_start = k;
                while k < seg_bytes.len() && seg_bytes[k] == 0x08 {
                    k += 1;
                }
                if k - run_start >= 2 {
                    trunc_len = run_start;
                    break;
                }
            } else {
                k += 1;
            }
        }
        let segment = &segment[..trunc_len];
        let clean = strip_ansi_escapes(segment);
        let stripped: String = clean.chars().filter(|c| !c.is_control()).collect();
        let line = stripped.trim();
        if line.is_empty() {
            continue;
        }
        tracing::debug!(
            "scan_output_for_ssh_host: segment={:?} (raw_len={} clean_len={} stripped_len={})",
            line,
            segment.len(),
            clean.len(),
            stripped.len()
        );
        // Skip reverse-i-search lines — they show history matches, not
        // executed commands.  When the user confirms a search with Enter,
        // the command appears as a normal line in subsequent PTY output.
        let is_isearch = line.contains("(reverse-i-search)")
            || line.contains("(i-search)")
            || line.contains("(failed reverse-i-search)")
            || line.contains("(failed i-search)");
        if is_isearch {
            continue;
        }
        // Locate where the `ssh ...` part starts in the line. Only accept
        // the `<prompt> ssh ...` shape (ssh appears after a space, preceded
        // by a prompt terminator). A bare `ssh ...` at the start of a line
        // is the outer session's own command echo and must NOT be treated
        // as a nested session — see the function doc comment.
        //
        // `before` is everything in the line up to (but excluding) the
        // leading space of ` ssh ` — so for `[root@host ~]# ssh ...` it is
        // `[root@host ~]#`, ending in `#`.
        //
        // We match against `line` directly (not `line.to_lowercase()`)
        // because the ssh command is itself lowercase — `SSH user@host` is
        // not a valid command and bash would reject it. Skipping the
        // lowercase conversion avoids a UTF-8 panic: `str::to_lowercase`
        // can change byte length for some Unicode chars (e.g. `İ` → `i̇`),
        // so an offset found in the lowercased string might not land on a
        // char boundary when used to slice the original `line`.
        let idx = match line.find(" ssh ") {
            Some(idx) => idx,
            None => continue,
        };
        let before = &line[..idx];
        let after = &line[idx + 1..];
        // Prefix must end with a shell prompt terminator — otherwise this
        // is command output that merely mentions ssh.
        let prompt_terminated = before.ends_with('#')
            || before.ends_with('$')
            || before.ends_with('%')
            || before.ends_with('>');
        if !prompt_terminated {
            continue;
        }
        if let Some(info) = parse_ssh_command(after.trim()) {
            if is_plausible_ssh_host(&info.dest_raw) {
                return Some(info.dest_raw);
            }
        }
    }
    None
}

/// Extract the matched command from the last `(reverse-i-search)` line
/// in the PTY output buffer.  When the user presses Enter after a
/// reverse-i-search, bash executes the *matched* command but does not
/// echo `[prompt]$ command` — so neither stdin_shadow nor the output
/// scanner can see the command.  The only place it appears is inside the
/// `(reverse-i-search)\`search': command` line that bash drew while
/// searching.
///
/// Returns the command portion, or `None` if no search line is found.
pub(super) fn extract_isearch_command(output: &str) -> Option<String> {
    let pos = output
        .rfind("(reverse-i-search)")
        .or_else(|| output.rfind("(i-search)"))?;
    let mut end = (pos + 1024).min(output.len());
    while end > pos && !output.is_char_boundary(end) {
        end -= 1;
    }
    let chunk = &output[pos..end];
    let bytes = chunk.as_bytes();

    let mut visible: Vec<(usize, u8)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    i += 2;
                    while i < bytes.len() && !((0x40..=0x7e).contains(&bytes[i])) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                } else {
                    i += 2;
                }
            }
            0x08 | 0x0d => {
                i += 1;
            }
            _ => {
                visible.push((i, bytes[i]));
                i += 1;
            }
        }
    }

    let mut ssh_byte_start = None;
    for j in 0..visible.len().saturating_sub(4) {
        if visible[j].1 == b' '
            && visible[j + 1].1 == b's'
            && visible[j + 2].1 == b's'
            && visible[j + 3].1 == b'h'
            && visible[j + 4].1 == b' '
        {
            ssh_byte_start = Some(visible[j + 1].0);
            break;
        }
    }

    let start = ssh_byte_start?;

    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut j = start;
    while j < bytes.len() {
        match bytes[j] {
            0x0d | 0x0a => break,
            0x08 => {
                let run_start = j;
                while j < bytes.len() && bytes[j] == 0x08 {
                    j += 1;
                }
                if j - run_start >= 2 {
                    break;
                }
            }
            0x1b => {
                if j + 1 < bytes.len() && bytes[j + 1] == b'[' {
                    j += 2;
                    while j < bytes.len() && !((0x40..=0x7e).contains(&bytes[j])) {
                        j += 1;
                    }
                    if j < bytes.len() {
                        j += 1;
                    }
                } else {
                    j += 2;
                }
            }
            b if b < 0x20 => {
                j += 1;
            }
            b => {
                cmd_bytes.push(b);
                j += 1;
            }
        }
    }

    let cmd = String::from_utf8_lossy(&cmd_bytes).trim().to_string();
    if cmd.is_empty() {
        None
    } else {
        Some(cmd)
    }
}

/// Decide whether `host` looks like a real SSH destination (IPv4, hostname,
/// or `user@...`). Used to filter out garbage produced when
/// `output_ssh_scan` concatenates partial typing across chunks (e.g. the
/// user typed `ssh 10.10.17.243` and then `ssh` while poking around in
/// reverse-i-search — the accumulated buffer becomes `ssh 10.10.17.243ssh`,
/// which the extractor would otherwise happily return as a host).
fn is_plausible_ssh_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    let host_part = host.rsplit('@').next().unwrap_or(host);
    if host_part.is_empty() {
        return false;
    }
    let labels: Vec<&str> = host_part.split('.').collect();
    // Strict IPv4: 4 octets, each 0-255.
    let is_strict_ipv4 = labels.len() == 4
        && labels.iter().all(|o| {
            !o.is_empty()
                && o.len() <= 3
                && o.chars().all(|c| c.is_ascii_digit())
                && o.parse::<u32>().map(|n| n <= 255).unwrap_or(false)
        });
    if is_strict_ipv4 {
        return true;
    }
    // 4-label all-numeric that is NOT strict IPv4 (e.g. `999.999.999.999`)
    // is never a valid hostname either — fall-through to the general
    // hostname check would accept it because each label is alphanumeric.
    // Reject explicitly so we don't poison remote_host_for_probe with an
    // impossible address.
    let is_ipv4_like = labels.len() == 4
        && labels
            .iter()
            .all(|o| !o.is_empty() && o.chars().all(|c| c.is_ascii_digit()));
    if is_ipv4_like {
        return false;
    }
    // Corruption pattern: three leading octets look like IPv4 but the last
    // label glues digits together with trailing letters (e.g. "243ssh").
    // Real hostnames don't normally look like that.
    if labels.len() == 4
        && labels[..3]
            .iter()
            .all(|o| !o.is_empty() && o.chars().all(|c| c.is_ascii_digit()))
        && labels[3].chars().any(|c| c.is_ascii_digit())
        && labels[3].chars().any(|c| c.is_ascii_alphabetic())
    {
        return false;
    }
    // General hostname: each label alphanumeric + hyphens, not at edges.
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_alphanumeric() || c == '-')
    })
}

/// Scan PTY output for SSH disconnection messages like
/// "Connection to X closed." and return the host that disconnected.
pub(super) fn scan_output_for_disconnect(output: &str) -> Option<String> {
    let clean = strip_ansi_escapes(output);
    let marker = "connection to ";
    let lower = clean.to_lowercase();
    if let Some(start) = lower.find(marker) {
        let after = &clean[start + marker.len()..];
        // Extract host (everything up to " closed" or space)
        let host = after
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_string();
        if !host.is_empty() {
            return Some(host);
        }
    }
    None
}

/// Scan PTY output for signals that a nested ssh attempt has *successfully*
/// reached the auth phase or established a session. Used to gate PS1 marker
/// injection in nested-ssh scenarios so we don't inject a dead host's marker
/// when the user cancelled with Ctrl+C — Ctrl+C aborts ssh client-side
/// without emitting any error on stderr, bash simply returns to the outer
/// prompt, and without a positive success signal there is no way to tell
/// that scenario apart from a successful ssh that hasn't emitted MOTD yet.
///
/// Recognized success signals (case-insensitive, after ANSI stripping):
/// - `password:` / `password for` — ssh daemon accepted the TCP connection
///   and is requesting credentials. The connection itself succeeded.
/// - `last login:` — OpenSSH's default MOTD line after successful auth.
///
/// Matching is **line-anchored** for `last login:` (must appear at line
/// start) to avoid false positives like `# last login: 2024-...` in shell
/// comments. The password markers are matched anywhere because ssh's
/// `user@host's password:` prompt is itself a complete line.
pub(super) fn scan_output_for_ssh_success(output: &str) -> bool {
    let clean = strip_ansi_escapes(output);
    for raw_line in clean.lines() {
        let line = raw_line.trim().to_lowercase();
        // OpenSSH password prompt: `user@host's password:` or bare
        // `password:`. Always at end of line (cursor waits for input
        // immediately after the colon). Reject mid-line occurrences like
        // `# I will password: protect this` (shell comments).
        if line.ends_with("password:") || line.ends_with("password: ") {
            return true;
        }
        // `password for X` is emitted by some ssh wrappers (Dropbear, sudo
        // prompts forwarded over ssh) — accept only at line start.
        if line.starts_with("password for ") {
            return true;
        }
        // OpenSSH MOTD line, always at start of line.
        if line.starts_with("last login:") {
            return true;
        }
    }
    false
}

/// Scan PTY output for SSH connection failure errors and return Some(())
/// when one is recognized. Used to roll back nested-SSH state when the
/// inner ssh command fails (host unreachable, refused, timed out, auth
/// failure, etc.) — without this the state machine keeps the dead host
/// as `remote_host_for_probe`, which triggers a 5-second probe block on
/// the next outer-shell prompt and effectively hangs the UI.
///
/// Matching is **line-anchored**: each marker must appear at the start
/// of a line (after stripping leading whitespace and ANSI escapes). This
/// excludes false positives from remote commands that print these
/// phrases mid-line — e.g. `ls: cannot open 'foo': Permission denied`
/// from an `ls` inside a working nested SSH session will NOT trigger a
/// rollback, while genuine `ssh: connect to host ...: Connection timed
/// out` will.
///
/// Recognized line-start markers (case-insensitive, after ANSI strip):
/// - `ssh: connect to host ...` (Network unreachable / refused / timed out /
///   no route; covers the bare-phrase variants `connection timed out`,
///   `no route to host`, `connection refused` via the `ssh:` prefix)
/// - `ssh: could not resolve hostname ...` (DNS failure)
/// - `kex_exchange_identification: ...` (Pre-auth protocol failure)
/// - `received disconnect from ...` (Server-initiated disconnect)
/// - `<user>@<host>: Permission denied (...)` or `<host>: Permission denied
///   (...)` — SSH auth failure. Requires the `(...)` auth-method suffix to
///   exclude generic file-access errors like `ls: ...: Permission denied`
///   or `bash: ./x: Permission denied`.
///
/// Returns `Some(())` (not the host) because the failure message format
/// varies and the host is not always extractable; callers only need to
/// know that the nested session will never produce a usable prompt.
pub(super) fn scan_output_for_ssh_failure(output: &str) -> Option<()> {
    let clean = strip_ansi_escapes(output);
    for raw_line in clean.lines() {
        let line = raw_line.trim_start().to_lowercase();
        // ssh-prefixed errors. OpenSSH always emits these at line start.
        if line.starts_with("ssh: connect to host ")
            || line.starts_with("ssh: could not resolve hostname ")
            || line.starts_with("kex_exchange_identification")
            || line.starts_with("received disconnect from ")
        {
            return Some(());
        }
        // SSH auth failure: "user@host: Permission denied (publickey,password)."
        // The `(...)` suffix is mandatory — generic `bash: ./x: Permission
        // denied` and `ls: ...: Permission denied` lines lack it, so they
        // don't false-positive.
        if line.contains(": permission denied (") {
            return Some(());
        }
    }
    None
}

#[cfg(test)]
mod tests;
