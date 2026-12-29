//! Bash command read-only analysis for the bash tool.
//!
//! Classifies whether a command string is read-only in the literal shell sense.
//! Enforcement (block vs allow) is decided by callers: bash preflight policy,
//! `/diagnose` verify gate, future sub-agents, etc.

use aish_i18n::{t, t_with_args};
use aish_llm::{PreflightResult, PreflightSecurityContext, SecurityPanelMode, WritePolicy};
use aish_security::sudo::strip_sudo_prefix;
use std::collections::HashMap;

/// Result of classifying a bash command for read-only semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOnlyVerdict {
    ReadOnly,
    NotReadOnly { reason: String },
    Unparseable,
}

/// Classify whether a bash command string is read-only.
pub fn classify(command: &str) -> ReadOnlyVerdict {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ReadOnlyVerdict::Unparseable;
    }
    if has_background_operator(trimmed) {
        return ReadOnlyVerdict::NotReadOnly {
            reason: "background job".into(),
        };
    }

    for segment in split_compound_segments(trimmed) {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        let stripped = strip_sudo_prefix(seg);
        if !stripped.ok {
            return ReadOnlyVerdict::Unparseable;
        }
        let seg = stripped.command.trim();
        if seg.is_empty() {
            return ReadOnlyVerdict::Unparseable;
        }
        if let Some(reason) = non_readonly_segment_reason(seg) {
            return ReadOnlyVerdict::NotReadOnly { reason };
        }
        let wrapped =
            extract_subshell_inner(seg).is_some() || extract_wrapper_script(seg).is_some();
        if let Some(verdict) = wrapper_or_subshell_verdict(seg) {
            return verdict;
        }
        if !wrapped && !is_known_read_only_command(seg) {
            let base = segment_base(seg);
            return ReadOnlyVerdict::NotReadOnly {
                reason: format!("unrecognized command: {base}"),
            };
        }
    }

    ReadOnlyVerdict::ReadOnly
}

fn segment_base(segment: &str) -> String {
    let tokens = tokenize_shell_words(segment);
    tokens
        .first()
        .map(|token| normalize_shell_word(token))
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

const READ_ONLY_COMMANDS: &str = "\
systemctl journalctl service ss ps pstree pgrep which whereis type command \
cat head tail less more rg grep egrep fgrep find fd locate tree \
df du free ls lsblk blkid findmnt mount stat file lsattr getfacl \
wc sort uniq cut tr paste column nl tac rev od hexdump strings \
base64 md5sum sha1sum sha256sum sha512sum cksum echo printf seq sleep true false test [ \
uname hostname hostnamectl uptime w who whoami id groups last lastlog loginctl \
dmesg lscpu lsmem lspci lsusb dmidecode sensors \
ip ifconfig route netstat lsof ping ping6 dig nslookup host traceroute tracepath mtr \
iostat vmstat mpstat sar pidstat top htop iotop date cal locale printenv \
realpath readlink basename dirname pwd sed curl dd git";

fn is_known_read_only_command(segment: &str) -> bool {
    let base = segment_base(segment);
    READ_ONLY_COMMANDS.split_whitespace().any(|cmd| cmd == base)
}

/// Returns `true` when the command is classified as read-only.
pub fn is_read_only(command: &str) -> bool {
    matches!(classify(command), ReadOnlyVerdict::ReadOnly)
}

/// Apply the session write policy to a shell command.
///
/// Read-only commands always pass. Under `ReadOnly`, write commands are
/// blocked; under `Confirm`, they require explicit confirmation with the
/// command and classification reason shown to the user.
pub fn write_gate(command: &str, policy: WritePolicy) -> Option<PreflightResult> {
    match policy {
        WritePolicy::Allow => None,
        WritePolicy::ReadOnly => match classify(command) {
            ReadOnlyVerdict::ReadOnly => None,
            ReadOnlyVerdict::NotReadOnly { reason } => Some(PreflightResult::Block {
                message: block_message(&reason),
                security: None,
            }),
            ReadOnlyVerdict::Unparseable => Some(PreflightResult::Block {
                message: t("tools.bash.read_only.unparseable"),
                security: None,
            }),
        },
        WritePolicy::Confirm => match classify(command) {
            ReadOnlyVerdict::ReadOnly => None,
            ReadOnlyVerdict::NotReadOnly { reason } => Some(confirm_write_result(command, reason)),
            ReadOnlyVerdict::Unparseable => Some(confirm_write_result(
                command,
                t("tools.bash.write_confirm.unparseable"),
            )),
        },
    }
}

pub(crate) fn merge_write_gate(
    command: &str,
    write_policy: WritePolicy,
    security_result: PreflightResult,
) -> PreflightResult {
    if write_policy != WritePolicy::Confirm {
        return security_result;
    }
    match security_result {
        PreflightResult::Allow => {
            write_gate(command, write_policy).unwrap_or(PreflightResult::Allow)
        }
        PreflightResult::Confirm { message, security } => {
            if matches!(
                write_gate(command, write_policy),
                Some(PreflightResult::WriteConfirm { .. })
            ) {
                PreflightResult::WriteConfirm { message, security }
            } else {
                PreflightResult::Confirm { message, security }
            }
        }
        other => other,
    }
}

fn confirm_write_result(command: &str, reason: String) -> PreflightResult {
    let mut args = HashMap::new();
    args.insert("reason".to_string(), reason);
    let message = t_with_args("tools.bash.write_confirm.confirm", &args);
    PreflightResult::WriteConfirm {
        security: Some(PreflightSecurityContext::fallback(
            "bash",
            Some(command.to_string()),
            message.clone(),
            SecurityPanelMode::Confirm,
        )),
        message,
    }
}

/// Confirmation context for an implicit bash-output temp file write.
pub(crate) fn offload_confirmation_context(
    request: &aish_pty::OffloadWriteRequest,
) -> PreflightSecurityContext {
    let mut args = HashMap::new();
    args.insert("path".to_string(), request.dir.display().to_string());
    args.insert("stdout_bytes".to_string(), request.stdout_bytes.to_string());
    args.insert("stderr_bytes".to_string(), request.stderr_bytes.to_string());
    args.insert(
        "preview_bytes".to_string(),
        request.preview_bytes.to_string(),
    );
    let message = t_with_args("tools.bash.offload_confirm", &args);
    PreflightSecurityContext::fallback(
        "bash",
        Some(request.dir.display().to_string()),
        message,
        SecurityPanelMode::Confirm,
    )
}

fn block_message(reason: &str) -> String {
    let mut args = HashMap::new();
    args.insert("reason".to_string(), reason.to_string());
    t_with_args("tools.bash.read_only.blocked", &args)
}

fn split_compound_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = command.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            current.push(ch);
            continue;
        }
        if ch == '\\' && !in_single_quote {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
            continue;
        }

        if !in_single_quote && !in_double_quote {
            if ch == '&' {
                // `>&N` / `<&N` duplicate a file descriptor; the `&` is part of
                // the redirect token, not a command separator.
                if current.ends_with('>') || current.ends_with('<') {
                    current.push(ch);
                    continue;
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    segments.push(current.clone());
                    current.clear();
                    continue;
                }
                segments.push(current.clone());
                current.clear();
                continue;
            }
            if ch == ';' {
                segments.push(current.clone());
                current.clear();
                continue;
            }
            if ch == '|' {
                if chars.peek() == Some(&'|') {
                    chars.next();
                    segments.push(current.clone());
                    current.clear();
                    continue;
                }
                segments.push(current.clone());
                current.clear();
                continue;
            }
        }

        current.push(ch);
    }

    if !current.is_empty() {
        segments.push(current);
    }

    segments
}

fn has_background_operator(command: &str) -> bool {
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = command.chars().peekable();
    let mut prev: Option<char> = None;

    while let Some(ch) = chars.next() {
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            prev = Some(ch);
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            prev = Some(ch);
            continue;
        }
        if ch == '\\' && !in_single_quote {
            chars.next();
            prev = None;
            continue;
        }
        if !in_single_quote && !in_double_quote && ch == '&' {
            // `>&N` / `<&N` duplicate a file descriptor (e.g. `2>&1`, `<&2`);
            // the `&` is part of the redirect, not a background operator.
            if prev == Some('>') || prev == Some('<') {
                prev = Some(ch);
                continue;
            }
            if chars.peek() == Some(&'&') {
                chars.next();
                prev = Some('&');
                continue;
            }
            return true;
        }
        prev = Some(ch);
    }

    false
}

fn has_command_or_process_substitution(segment: &str) -> bool {
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single_quote {
            if ch == '\'' {
                in_single_quote = false;
            }
            continue;
        }
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == '\'' && !in_double_quote {
            in_single_quote = true;
            continue;
        }
        if ch == '"' {
            in_double_quote = !in_double_quote;
            continue;
        }
        // Command substitutions run inside double quotes as well.
        if ch == '`' || (ch == '$' && chars.peek() == Some(&'(')) {
            return true;
        }
        if !in_double_quote && (ch == '<' || ch == '>') && chars.peek() == Some(&'(') {
            return true;
        }
    }

    false
}

fn non_readonly_segment_reason(segment: &str) -> Option<String> {
    if has_command_or_process_substitution(segment) {
        return Some("command or process substitution".into());
    }
    if scan_outside_quotes(segment, |window| {
        // `>&N` (e.g. `2>&1`) duplicates a file descriptor and `>&-` closes
        // it; both are read-only. But `>&word` where `word` is NOT a digit
        // or `-` redirects stdout to a file (e.g. `echo x >& /tmp/f` writes
        // /tmp/f in bash), which IS a write — let it fall through to the `>`
        // check below instead of blanket-allowing every `>&`.
        if window.starts_with(">&") {
            let after = window[2..].chars().next();
            if matches!(after, Some(c) if c.is_ascii_digit()) || after == Some('-') {
                return false;
            }
        }
        if let Some(rest) = window.strip_prefix(">>") {
            return !rest.trim_start().starts_with("/dev/null");
        }
        if let Some(rest) = window.strip_prefix('>') {
            return !rest.trim_start().starts_with("/dev/null");
        }
        false
    }) {
        return Some("write redirect".into());
    }
    if scan_outside_quotes(segment, |window| {
        window
            .strip_prefix("<<")
            .is_some_and(|rest| !rest.contains("/dev/null"))
    }) {
        return Some("heredoc write".into());
    }

    let tokens = tokenize_shell_words(segment);
    let first = tokens
        .first()
        .map(|token| normalize_shell_word(token))
        .unwrap_or_default();
    let base = first
        .rsplit('/')
        .next()
        .unwrap_or(&first)
        .to_ascii_lowercase();

    const BLOCKED: &[&str] = &[
        "rm", "mv", "cp", "chmod", "chown", "mkdir", "touch", "tee", "truncate", "install", "ln",
        "apt", "yum", "dnf", "pip", "npm", "cargo", "vim", "vi", "nano", "reboot", "shutdown",
        "kill", "pkill", "killall",
    ];
    if BLOCKED.iter().any(|b| base == *b) {
        return Some(format!("blocked command: {base}"));
    }

    if base == "systemctl" || base == "service" {
        for token in segment.split_whitespace().skip(1) {
            let t = token.to_lowercase();
            if matches!(
                t.as_str(),
                "start"
                    | "stop"
                    | "restart"
                    | "reload"
                    | "enable"
                    | "disable"
                    | "daemon-reload"
                    | "mask"
                    | "unmask"
                    | "kill"
                    | "edit"
                    | "set-property"
                    | "reset-failed"
                    | "preset"
                    | "revert"
            ) {
                return Some(format!("service control: {t}"));
            }
        }
    }

    if base == "dd"
        && tokens
            .iter()
            .skip(1)
            .any(|token| token.to_ascii_lowercase().starts_with("of="))
    {
        return Some("dd output file".into());
    }

    if base == "sort"
        && tokens.iter().skip(1).any(|token| {
            let lower = token.to_ascii_lowercase();
            lower == "-o" || lower.starts_with("-o") || lower.starts_with("--output")
        })
    {
        return Some("sort output file".into());
    }

    if base == "journalctl"
        && tokens
            .iter()
            .skip(1)
            .any(|token| token.to_ascii_lowercase().starts_with("--vacuum"))
    {
        return Some("journal vacuum".into());
    }

    if base == "date"
        && tokens.iter().skip(1).any(|token| {
            let lower = token.to_ascii_lowercase();
            lower == "-s" || lower.starts_with("--set")
        })
    {
        return Some("date set".into());
    }

    if base == "hostname" && tokens.iter().skip(1).any(|token| !token.starts_with('-')) {
        return Some("hostname set".into());
    }

    if base == "mount" && tokens.iter().skip(1).any(|token| !token.starts_with('-')) {
        return Some("mount arguments".into());
    }

    if base == "ip"
        && tokens.iter().skip(1).any(|token| {
            matches!(
                token.to_ascii_lowercase().as_str(),
                "add"
                    | "delete"
                    | "del"
                    | "set"
                    | "flush"
                    | "change"
                    | "replace"
                    | "append"
                    | "exec"
            )
        })
    {
        return Some("ip mutation".into());
    }

    if base == "ifconfig" && tokens.len() > 2 {
        return Some("ifconfig mutation".into());
    }

    if base == "git" {
        let sub = tokens
            .get(1)
            .map(|token| token.to_ascii_lowercase())
            .unwrap_or_default();
        const GIT_READ_ONLY: &[&str] = &[
            "status",
            "log",
            "diff",
            "show",
            "branch",
            "rev-parse",
            "describe",
            "blame",
            "remote",
            "tag",
            "grep",
            "ls-files",
            "show-ref",
            "for-each-ref",
            "cat-file",
            "ls-tree",
        ];
        if !GIT_READ_ONLY.contains(&sub.as_str()) {
            return Some(format!("git {sub}"));
        }
        if tokens
            .iter()
            .skip(2)
            .any(|token| token.to_ascii_lowercase().starts_with("--output"))
        {
            return Some("git output file".into());
        }
        if matches!(sub.as_str(), "branch" | "tag")
            && tokens.iter().skip(2).any(|token| !token.starts_with('-'))
        {
            return Some(format!("git {sub} mutation"));
        }
        if sub == "remote"
            && tokens.iter().skip(2).any(|token| {
                matches!(
                    token.to_ascii_lowercase().as_str(),
                    "add" | "remove" | "rm" | "rename" | "set-url" | "set-head" | "prune"
                )
            })
        {
            return Some("git remote mutation".into());
        }
    }

    if base == "find" {
        if let Some(reason) = find_action_not_readonly(&tokens) {
            return Some(reason);
        }
    }

    if base == "curl" && curl_writes_or_mutates(segment) {
        return Some("curl mutating or output write".into());
    }

    let lower = segment.to_lowercase();
    if base == "sed" && lower.contains("-i") {
        return Some("in-place edit".into());
    }

    None
}

/// Judge `find` action flags. `-delete` is inherently destructive; `-exec`,
/// `-execdir`, `-ok` and `-okdir` run an embedded command whose read-only
/// status is determined by recursively classifying it. This lets
/// `find ... -exec grep/wc/head {} \;` through while still blocking
/// `find ... -exec rm {} \;`.
fn find_action_not_readonly(tokens: &[String]) -> Option<String> {
    const EXEC_FLAGS: [&str; 4] = ["-exec", "-execdir", "-ok", "-okdir"];
    let mut index = 0;
    while index < tokens.len() {
        let flag = tokens[index].to_ascii_lowercase();
        if flag == "-delete" {
            return Some("find -delete".into());
        }
        if EXEC_FLAGS.contains(&flag.as_str()) {
            // Collect the embedded command up to the terminator `\;` or `+`.
            let mut end = index + 1;
            while end < tokens.len() {
                let term = normalize_shell_word(&tokens[end]);
                if term == ";" || term == "+" {
                    break;
                }
                end += 1;
            }
            let embedded = tokens[index + 1..end].join(" ");
            if embedded.trim().is_empty() {
                return Some("find -exec without command".into());
            }
            if !matches!(classify(&embedded), ReadOnlyVerdict::ReadOnly) {
                return Some("find -exec non-read-only command".into());
            }
            index = end + 1;
        } else {
            index += 1;
        }
    }
    None
}

fn curl_writes_or_mutates(segment: &str) -> bool {
    let compact = segment
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if compact.contains("-xpost")
        || compact.contains("-xput")
        || compact.contains("-xdelete")
        || compact.contains("-xpatch")
    {
        return true;
    }
    let lower = segment.to_ascii_lowercase();
    if lower.contains("--request") {
        let rest = lower.split("--request").nth(1).unwrap_or("");
        let method = rest.split_whitespace().next().unwrap_or("");
        if matches!(
            method,
            "post" | "put" | "delete" | "patch" | "connect" | "trace"
        ) {
            return true;
        }
    }
    for token in tokenize_shell_words(segment).iter().skip(1) {
        let t = token.to_ascii_lowercase();
        if t == "-d" || t == "--data" || t == "--data-raw" || t == "--data-binary" {
            return true;
        }
        if t == "-o" || t == "--output" {
            return true;
        }
        if let Some(path) = t.strip_prefix("-o") {
            if !path.is_empty() {
                return true;
            }
        }
        if let Some(path) = t.strip_prefix("--output=") {
            if !path.is_empty() {
                return true;
            }
        }
        if let Some(method) = t.strip_prefix("-x") {
            if matches!(
                method,
                "post" | "put" | "delete" | "patch" | "connect" | "trace"
            ) {
                return true;
            }
        }
    }
    false
}

fn wrapper_or_subshell_verdict(segment: &str) -> Option<ReadOnlyVerdict> {
    if let Some(inner) = extract_subshell_inner(segment) {
        return propagate_inner_verdict(&inner);
    }

    match extract_wrapper_script(segment) {
        None => None,
        Some(WrapperScript::Unparseable) => Some(ReadOnlyVerdict::Unparseable),
        Some(WrapperScript::WithoutScript) => Some(ReadOnlyVerdict::NotReadOnly {
            reason: "shell or interpreter wrapper".into(),
        }),
        Some(WrapperScript::Script(script)) => propagate_inner_verdict(&script),
    }
}

fn propagate_inner_verdict(inner: &str) -> Option<ReadOnlyVerdict> {
    match classify(inner) {
        ReadOnlyVerdict::ReadOnly => None,
        other => Some(other),
    }
}

enum WrapperScript {
    WithoutScript,
    Unparseable,
    Script(String),
}

fn extract_subshell_inner(segment: &str) -> Option<String> {
    let trimmed = segment.trim();
    if !trimmed.starts_with('(') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut end_index = None;

    for (index, ch) in trimmed.char_indices() {
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }
        if in_single_quote || in_double_quote {
            continue;
        }
        if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 {
                end_index = Some(index);
                break;
            }
        }
    }

    let end = end_index?;
    if trimmed[end + ')'.len_utf8()..].trim().is_empty() {
        Some(trimmed[1..end].trim().to_string())
    } else {
        None
    }
}

fn extract_wrapper_script(segment: &str) -> Option<WrapperScript> {
    let tokens = tokenize_shell_words(segment);
    if tokens.is_empty() {
        return None;
    }
    let base = tokens[0]
        .rsplit('/')
        .next()
        .unwrap_or(&tokens[0])
        .to_ascii_lowercase();

    const SHELL_WRAPPERS: &[&str] = &["bash", "sh", "dash", "zsh", "fish", "ksh", "ash"];
    const INTERPRETERS: &[&str] = &["python", "python3", "perl", "node", "ruby", "php"];

    if base == "env" || base == "command" {
        let inner = tokens[1..].join(" ");
        return Some(if inner.is_empty() {
            WrapperScript::WithoutScript
        } else {
            WrapperScript::Script(inner)
        });
    }

    if SHELL_WRAPPERS.contains(&base.as_str()) {
        return Some(parse_script_flag(&tokens[1..]));
    }

    if INTERPRETERS.contains(&base.as_str()) {
        if let Some(script) = parse_script_flag_value(&tokens[1..]) {
            return Some(WrapperScript::Script(script));
        }
        return Some(WrapperScript::WithoutScript);
    }

    None
}

fn parse_script_flag(tokens: &[String]) -> WrapperScript {
    if let Some(script) = parse_script_flag_value(tokens) {
        WrapperScript::Script(script)
    } else if tokens.iter().any(|t| is_script_flag_token(t)) {
        WrapperScript::Unparseable
    } else {
        WrapperScript::WithoutScript
    }
}

fn is_script_flag_token(token: &str) -> bool {
    let t = token.to_ascii_lowercase();
    t == "-c" || t == "-e" || t == "--command" || t.starts_with("-c") || t.starts_with("-e")
}

fn parse_script_flag_value(tokens: &[String]) -> Option<String> {
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let lower = token.to_ascii_lowercase();
        if lower == "-c" || lower == "-e" || lower == "--command" {
            if let Some(next) = tokens.get(index + 1) {
                return Some(next.clone());
            }
            return None;
        }
        if let Some(rest) = lower.strip_prefix("-c") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
        if let Some(rest) = lower.strip_prefix("-e") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
        index += 1;
    }
    None
}

fn tokenize_shell_words(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            current.push(ch);
            continue;
        }
        if ch == '\\' && !in_single_quote {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
            continue;
        }
        if ch.is_whitespace() && !in_single_quote && !in_double_quote {
            if !current.is_empty() {
                tokens.push(unquote_shell_word(&current));
                current.clear();
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(unquote_shell_word(&current));
    }
    tokens
}

fn unquote_shell_word(word: &str) -> String {
    if word.len() >= 2
        && ((word.starts_with('\'') && word.ends_with('\''))
            || (word.starts_with('"') && word.ends_with('"')))
    {
        word[1..word.len() - 1].to_string()
    } else {
        word.to_string()
    }
}

fn normalize_shell_word(word: &str) -> String {
    let mut out = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = word.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }
        if ch == '\\' && !in_single_quote {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        out.push(ch);
    }

    out
}

fn scan_outside_quotes(segment: &str, mut predicate: impl FnMut(&str) -> bool) -> bool {
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut index = 0;

    while index < segment.len() {
        let ch = segment[index..].chars().next().expect("valid utf8");
        if ch == '\\' && !in_single_quote {
            index += ch.len_utf8();
            if index < segment.len() {
                let next = segment[index..].chars().next().expect("valid utf8");
                index += next.len_utf8();
            }
            continue;
        }
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            index += ch.len_utf8();
            continue;
        }
        if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            index += ch.len_utf8();
            continue;
        }
        if !in_single_quote && !in_double_quote && predicate(&segment[index..]) {
            return true;
        }
        index += ch.len_utf8();
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_read_only(command: &str) {
        assert_eq!(classify(command), ReadOnlyVerdict::ReadOnly, "{command}");
        assert!(is_read_only(command));
    }

    fn assert_not_read_only(command: &str) {
        assert!(matches!(
            classify(command),
            ReadOnlyVerdict::NotReadOnly { .. }
        ));
        assert!(!is_read_only(command));
    }

    #[test]
    fn empty_command_is_unparseable() {
        assert_eq!(classify("   "), ReadOnlyVerdict::Unparseable);
    }

    #[test]
    fn read_only_status_commands() {
        assert_read_only("systemctl status nginx");
        assert_read_only("journalctl -u foo --no-pager");
        assert_read_only("ss -tlnp");
        assert_read_only("ps aux");
        assert_read_only("which foo");
    }

    #[test]
    fn read_only_file_inspection() {
        assert_read_only("cat /etc/hosts");
        assert_read_only("head -n 5 file.txt");
        assert_read_only("tail -f /var/log/syslog");
        assert_read_only("rg pattern src/");
        assert_read_only("grep -R foo .");
        assert_read_only("find . -name '*.rs'");
    }

    #[test]
    fn read_only_resource_commands() {
        assert_read_only("df -h");
        assert_read_only("free -m");
        assert_read_only("curl -s https://example.com");
    }

    #[test]
    fn blocks_write_redirect() {
        assert_not_read_only("echo x > /tmp/foo");
        assert_not_read_only("echo x >> /tmp/foo");
    }

    #[test]
    fn allows_redirect_to_dev_null() {
        assert_read_only("ls 2>/dev/null");
        assert_read_only("ls >>/dev/null");
    }

    #[test]
    fn quote_redirect_is_not_write() {
        assert_read_only(r#"echo 'foo > bar'"#);
        assert_read_only(r#"echo "foo > bar""#);
    }

    #[test]
    fn blocks_destructive_commands() {
        assert_not_read_only("rm -rf /");
        assert_not_read_only("mv a b");
        assert_not_read_only("cp a b");
        assert_not_read_only("touch /tmp/x");
        assert_not_read_only("chmod +x script.sh");
    }

    #[test]
    fn blocks_service_control() {
        assert_not_read_only("systemctl restart nginx");
        assert_not_read_only("service nginx restart");
    }

    #[test]
    fn blocks_compound_if_any_segment_writes() {
        assert_not_read_only("systemctl status nginx && rm x");
        assert_not_read_only("true; echo x > /tmp/a");
        assert_not_read_only("cat file || systemctl restart nginx");
        assert_not_read_only("ls | tee out.txt");
    }

    #[test]
    fn compound_all_read_only() {
        assert_read_only("systemctl status nginx && journalctl -u nginx --no-pager");
        assert_read_only("ps aux | grep nginx");
    }

    #[test]
    fn sudo_stripped_before_analysis() {
        assert_read_only("sudo systemctl status nginx");
        assert_not_read_only("sudo rm -rf /");
    }

    #[test]
    fn sudo_in_later_compound_segment_is_stripped() {
        assert_not_read_only("ls && sudo rm -rf /tmp/x");
        assert_not_read_only("true; sudo touch /tmp/x");
    }

    #[test]
    fn escaped_quotes_do_not_hide_writes_or_separators() {
        assert_not_read_only(r"echo \' > /tmp/a");
        assert_not_read_only(r"echo \' ; rm -rf /tmp/a");
    }

    #[test]
    fn blocks_command_substitution() {
        assert_not_read_only("echo $(rm -rf /)");
        assert_not_read_only("echo `rm -rf /`");
        assert_not_read_only(r#"printf '%s' "$(touch /tmp/x)""#);
        assert_not_read_only(r#"echo "`touch /tmp/x`""#);
        assert_read_only(r#"echo '$(touch /tmp/x)'"#);
        assert_read_only(r#"echo "\$(touch /tmp/x)""#);
    }

    #[test]
    fn allows_unquoted_glob() {
        // Glob expansion does not mutate the filesystem; write commands
        // (`rm *.txt`, `cp *.x /d`) are still caught by the BLOCKED list and
        // redirects (`echo *.x > f`) by the write-redirect check.
        assert_read_only("ls *.txt");
        assert_read_only("grep -r foo *.md");
        assert_read_only("cat *.log");
    }

    #[test]
    fn blocks_package_managers() {
        assert_not_read_only("apt update");
        assert_not_read_only("npm install foo");
        assert_not_read_only("cargo build");
    }

    #[test]
    fn blocks_shell_wrapper_commands() {
        assert_not_read_only("bash -c 'rm -rf /'");
        assert_not_read_only("sh -c 'rm -rf /'");
        assert_read_only("bash -c 'systemctl status nginx'");
        assert_not_read_only("env rm -rf /tmp/x");
        assert_not_read_only("python3 -c 'rm -rf /tmp/x'");
    }

    #[test]
    fn blocks_background_job_segments() {
        assert_not_read_only("sleep 1 & rm -rf /tmp/x");
    }

    #[test]
    fn blocks_trailing_background_operator() {
        assert_not_read_only("sleep 9999 &");
    }
    #[test]
    fn fd_redirects_are_read_only() {
        // `2>&1`, `>&2`, `<&2` duplicate file descriptors; they are read-only
        // and must not be misclassified as background jobs or write redirects.
        assert_read_only("ls 2>&1");
        assert_read_only("cat foo 2>&1");
        assert_read_only("grep bar file 2>&1 | head");
        assert_read_only("echo hi >&2");
        assert_read_only("echo hi >&-");
        assert_read_only("ls <&2");
        // Real background operators and write redirects are still caught.
        assert_not_read_only("sleep 10 &");
        assert_not_read_only("ls > file &");
        assert_not_read_only("echo hi > file");
        // `>&word` where `word` is NOT a digit redirects stdout to a file
        // (verified in bash: `echo x >& /tmp/f` writes the file). These must
        // NOT slip through the `>&N` allowance.
        assert_not_read_only("echo x >& /tmp/f");
        assert_not_read_only("echo x >&/tmp/f");
        assert_not_read_only("echo x >& f");
    }

    #[test]
    fn blocks_find_exec_mutating_and_allows_read_only() {
        // -exec/-ok/-execdir running a mutating command -> blocked
        assert_not_read_only("find . -exec rm {} \\;");
        assert_not_read_only("find . -ok rm {} \\;");
        assert_not_read_only("find . -execdir mv {} /tmp \\;");
        // -exec/-ok running a read-only command -> allowed
        assert_read_only("find . -exec grep foo {} \\;");
        assert_read_only("find . -exec wc -l {} \\;");
        assert_read_only("find . -exec head -n 1 {} \\;");
        assert_read_only("find . -ok grep foo {} \\;");
        // -delete stays destructive
        assert_not_read_only("find . -name '*.tmp' -delete");
    }

    #[test]
    fn blocks_escaped_command_names() {
        assert_not_read_only(r"r\m -rf /tmp/x");
        assert_not_read_only(r"'r'm -rf /tmp/x");
    }

    #[test]
    fn blocks_process_substitution() {
        assert_not_read_only("cat <(rm -rf /tmp/x)");
    }

    #[test]
    fn blocks_subshell_commands() {
        assert_not_read_only("( rm -rf /tmp/x )");
    }

    #[test]
    fn allows_read_only_sed_without_inplace_edit() {
        assert_read_only("sed -n '1,20p' file");
    }

    #[test]
    fn blocks_curl_compact_mutators_and_output() {
        assert_not_read_only("curl -XPOST https://example.com");
        assert_not_read_only("curl -o/tmp/x https://example.com");
        assert_not_read_only("curl --request POST https://example.com");
    }

    #[test]
    fn blocks_sed_inplace() {
        assert_not_read_only("sed -i 's/a/b/' file");
    }

    #[test]
    fn blocks_find_delete() {
        assert_not_read_only("find . -name '*.tmp' -delete");
    }

    #[test]
    fn blocks_curl_write() {
        assert_not_read_only("curl -o /tmp/x https://example.com");
        assert_not_read_only("curl -X POST https://example.com");
    }

    #[test]
    fn split_respects_quotes_for_separators() {
        let segments = split_compound_segments(r#"echo 'a;b' && ls"#);
        assert_eq!(segments.len(), 2);
        assert!(segments[0].contains("'a;b'"));
    }

    #[test]
    fn blocks_unrecognized_commands_and_write_options() {
        assert_not_read_only("dd if=/dev/null of=marker status=none");
        assert_read_only("dd if=/dev/null status=none");
        assert_not_read_only("sort -o /tmp/out file");
        assert_not_read_only("git commit -m x");
        assert_not_read_only("git push");
        assert_read_only("git status");
        assert_read_only("git log --oneline -5");
        assert_not_read_only("totally-unknown-command --flag");
    }

    #[test]
    fn merge_write_gate_keeps_fail_closed_on_security_confirm() {
        let security = PreflightResult::Confirm {
            message: "security confirmation".into(),
            security: None,
        };
        match merge_write_gate("printf x > /tmp/x", WritePolicy::Confirm, security) {
            PreflightResult::WriteConfirm { message, .. } => {
                assert_eq!(message, "security confirmation");
            }
            other => panic!("expected WriteConfirm, got {other:?}"),
        }
        let read_only = PreflightResult::Confirm {
            message: "security confirmation".into(),
            security: None,
        };
        assert!(matches!(
            merge_write_gate("seq 1 3", WritePolicy::Confirm, read_only),
            PreflightResult::Confirm { .. }
        ));
        let security = PreflightResult::Confirm {
            message: "security confirmation".into(),
            security: None,
        };
        assert!(matches!(
            merge_write_gate("printf x > /tmp/x", WritePolicy::ReadOnly, security),
            PreflightResult::Confirm { .. }
        ));
    }

    #[test]
    fn write_gate_allows_readonly_and_gates_mutations_by_policy() {
        assert!(write_gate("seq 1 10", WritePolicy::ReadOnly).is_none());
        assert!(write_gate("seq 1 10", WritePolicy::Confirm).is_none());
        assert!(write_gate("printf x > /tmp/x", WritePolicy::Allow).is_none());

        assert!(matches!(
            write_gate("printf x > /tmp/x", WritePolicy::ReadOnly),
            Some(PreflightResult::Block { .. })
        ));
        match write_gate("printf x > /tmp/x", WritePolicy::Confirm) {
            Some(PreflightResult::WriteConfirm { message, security }) => {
                assert!(message.contains("requires confirmation"), "{message}");
                let security = security.expect("confirmation context");
                assert_eq!(security.mode, SecurityPanelMode::Confirm);
                assert_eq!(security.target.as_deref(), Some("printf x > /tmp/x"));
            }
            other => panic!("expected Confirm for write command, got {other:?}"),
        }
    }
}
