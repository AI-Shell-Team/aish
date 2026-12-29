use std::ffi::CString;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrippedSudoCommand {
    pub command: String,
    pub sudo_detected: bool,
    pub ok: bool,
    pub user: Option<String>,
    pub group: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoPayloadKind {
    NotSudo,
    Root,
    User { uid: u32, gid: u32 },
}

impl StrippedSudoCommand {
    fn unchanged(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            sudo_detected: false,
            ok: true,
            user: None,
            group: None,
        }
    }

    fn sudo(command: String, ok: bool, user: Option<String>, group: Option<String>) -> Self {
        Self {
            command,
            sudo_detected: true,
            ok,
            user,
            group,
        }
    }

    pub fn payload_kind(&self) -> Result<SudoPayloadKind, String> {
        if !self.sudo_detected {
            return Ok(SudoPayloadKind::NotSudo);
        }
        if !self.ok {
            return Err("sudo_without_command".to_string());
        }

        let Some(user) = self.user.as_deref().filter(|user| !user.is_empty()) else {
            return Ok(SudoPayloadKind::Root);
        };

        let (uid, default_gid) = lookup_user(user)?;
        if uid == 0 {
            return Ok(SudoPayloadKind::Root);
        }

        let gid = match self.group.as_deref().filter(|group| !group.is_empty()) {
            Some(group) => lookup_group(group)?,
            None => default_gid,
        };
        Ok(SudoPayloadKind::User { uid, gid })
    }
}

pub fn strip_sudo_prefix(command: &str) -> StrippedSudoCommand {
    let raw_l = command.trim_start();
    if !raw_l.starts_with("sudo ") && raw_l != "sudo" {
        return StrippedSudoCommand::unchanged(command.to_string());
    }

    let (token, next_index) = read_token(raw_l, 0);
    if token != "sudo" {
        return StrippedSudoCommand::unchanged(command.to_string());
    }

    let mut index = next_index;
    let mut user = None;
    let mut group = None;
    let options_with_value = ["-u", "--user", "-g", "--group", "-h", "-p", "--prompt"];

    loop {
        index = skip_ws(raw_l, index);
        if index >= raw_l.len() {
            return StrippedSudoCommand::sudo(String::new(), false, user, group);
        }

        let (opt, opt_end) = read_token(raw_l, index);
        if opt.is_empty() {
            return StrippedSudoCommand::sudo(String::new(), false, user, group);
        }

        if opt == "--" {
            index = opt_end;
            break;
        }

        if opt.starts_with('-') {
            if options_with_value.contains(&opt.as_str()) {
                index = opt_end;
                let (value, value_end) = read_token(raw_l, index);
                index = value_end;
                match opt.as_str() {
                    "-u" | "--user" => user = Some(value),
                    "-g" | "--group" => group = Some(value),
                    _ => {}
                }
                continue;
            }

            if opt.starts_with("-u") && opt != "-u" {
                user = Some(opt[2..].to_string());
                index = opt_end;
                continue;
            }

            if opt.starts_with("-g") && opt != "-g" {
                group = Some(opt[2..].to_string());
                index = opt_end;
                continue;
            }

            if let Some(value) = opt.strip_prefix("--user=") {
                user = Some(value.to_string());
                index = opt_end;
                continue;
            }

            if let Some(value) = opt.strip_prefix("--group=") {
                group = Some(value.to_string());
                index = opt_end;
                continue;
            }

            if opt.starts_with("--prompt=") {
                index = opt_end;
                continue;
            }

            index = opt_end;
            continue;
        }

        break;
    }

    let stripped = raw_l[index..].trim_start().to_string();
    if stripped.is_empty() {
        return StrippedSudoCommand::sudo(String::new(), false, user, group);
    }

    StrippedSudoCommand::sudo(stripped, true, user, group)
}

fn lookup_user(spec: &str) -> Result<(u32, u32), String> {
    if let Ok(uid) = spec.parse::<u32>() {
        return Ok(match lookup_passwd_by_uid(uid) {
            Some(gid) => (uid, gid),
            None => (uid, uid),
        });
    }

    lookup_passwd_by_name(spec).ok_or_else(|| "sudo_unknown_user".to_string())
}

fn lookup_group(spec: &str) -> Result<u32, String> {
    if let Ok(gid) = spec.parse::<u32>() {
        return Ok(gid);
    }

    lookup_group_by_name(spec).ok_or_else(|| "sudo_unknown_group".to_string())
}

fn lookup_passwd_by_name(name: &str) -> Option<(u32, u32)> {
    let c_name = CString::new(name).ok()?;
    let mut pwd = empty_passwd();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 4096];
    let rc = unsafe {
        libc::getpwnam_r(
            c_name.as_ptr(),
            &mut pwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    Some((pwd.pw_uid, pwd.pw_gid))
}

fn lookup_passwd_by_uid(uid: u32) -> Option<u32> {
    let mut pwd = empty_passwd();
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
    if rc != 0 || result.is_null() {
        return None;
    }
    Some(pwd.pw_gid)
}

fn lookup_group_by_name(name: &str) -> Option<u32> {
    let c_name = CString::new(name).ok()?;
    let mut grp = libc::group {
        gr_name: std::ptr::null_mut(),
        gr_passwd: std::ptr::null_mut(),
        gr_gid: 0,
        gr_mem: std::ptr::null_mut(),
    };
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0_u8; 4096];
    let rc = unsafe {
        libc::getgrnam_r(
            c_name.as_ptr(),
            &mut grp,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    Some(grp.gr_gid)
}

fn empty_passwd() -> libc::passwd {
    libc::passwd {
        pw_name: std::ptr::null_mut(),
        pw_passwd: std::ptr::null_mut(),
        pw_uid: 0,
        pw_gid: 0,
        pw_gecos: std::ptr::null_mut(),
        pw_dir: std::ptr::null_mut(),
        pw_shell: std::ptr::null_mut(),
    }
}

fn skip_ws(s: &str, mut index: usize) -> usize {
    while index < s.len() {
        let ch = s[index..].chars().next().expect("valid char boundary");
        if !ch.is_whitespace() {
            break;
        }
        index += ch.len_utf8();
    }
    index
}

fn read_token(s: &str, index: usize) -> (String, usize) {
    let mut index = skip_ws(s, index);
    if index >= s.len() {
        return (String::new(), index);
    }

    let mut out = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;

    while index < s.len() {
        let ch = s[index..].chars().next().expect("valid char boundary");
        if !in_single_quote && !in_double_quote && ch.is_whitespace() {
            break;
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

        if ch == '\\' && !in_single_quote {
            index += ch.len_utf8();
            if index < s.len() {
                let next = s[index..].chars().next().expect("valid char boundary");
                out.push(next);
                index += next.len_utf8();
            }
            continue;
        }

        out.push(ch);
        index += ch.len_utf8();
    }

    (out, index)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellToken {
    Word(String),
    Separator,
    Redirect,
}

#[derive(Debug, Default)]
struct ShellLexed {
    tokens: Vec<ShellToken>,
    substitutions: Vec<String>,
}

/// Return true when `command` invokes `sudo` (or `sudoedit`) as a command.
///
/// This is intentionally conservative around wrappers and nested shells: it
/// finds explicit sudo commands in compound commands, command substitutions,
/// `sh -c` scripts and common command wrappers. A false positive only disables
/// sandbox preflight for that command; a false negative is still safe because
/// the sandbox never derives execution privileges from command text.
pub fn command_contains_sudo(command: &str) -> bool {
    contains_sudo_inner(command, 0)
}

/// Maximum nesting depth for command substitutions, shell scripts and wrappers.
///
/// Exceeding it fails closed: such a command is treated as possibly invoking
/// sudo, which only disables sandbox preflight / requires explicit confirmation.
const MAX_SUDO_NESTING_DEPTH: usize = 8;

/// Split a shell command into normalized simple-command segments for static
/// policy evaluation (without executing or expanding anything).
pub fn shell_command_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    collect_shell_segments(command, 0, &mut segments);
    segments
}

fn contains_sudo_inner(command: &str, depth: usize) -> bool {
    if depth > MAX_SUDO_NESTING_DEPTH {
        return true;
    }

    let lexed = tokenize_shell_tokens(command);
    if lexed
        .substitutions
        .iter()
        .any(|sub| contains_sudo_inner(sub, depth + 1))
    {
        return true;
    }

    for segment in split_token_segments(&lexed.tokens) {
        if segment_contains_sudo(&segment, depth) {
            return true;
        }
    }

    false
}

fn collect_shell_segments(command: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 8 {
        return;
    }

    let lexed = tokenize_shell_tokens(command);
    for sub in &lexed.substitutions {
        collect_shell_segments(sub, depth + 1, out);
    }

    for segment in split_token_segments(&lexed.tokens) {
        let rendered = render_segment(&segment);
        if rendered.is_empty() {
            continue;
        }
        if !out.contains(&rendered) {
            out.push(rendered.clone());
        }

        if let Some(nested) = nested_script_from_segment(&segment) {
            collect_shell_segments(&nested, depth + 1, out);
        }
    }
}

fn split_token_segments(tokens: &[ShellToken]) -> Vec<Vec<ShellToken>> {
    let mut segments = Vec::new();
    let mut current = Vec::new();
    for token in tokens {
        if matches!(token, ShellToken::Separator) {
            if !current.is_empty() {
                segments.push(std::mem::take(&mut current));
            }
        } else {
            current.push(token.clone());
        }
    }
    if !current.is_empty() {
        segments.push(current);
    }
    segments
}

fn render_segment(segment: &[ShellToken]) -> String {
    let mut parts = Vec::new();
    for token in segment {
        match token {
            ShellToken::Word(word) => parts.push(render_shell_word(word)),
            ShellToken::Redirect => parts.push(">".to_string()),
            ShellToken::Separator => {}
        }
    }
    parts.join(" ")
}

fn render_shell_word(word: &str) -> String {
    if !word.is_empty()
        && word.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '_' | '-' | '.' | '/' | ':' | ',' | '=' | '@' | '%' | '+'
                )
        })
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

fn segment_contains_sudo(segment: &[ShellToken], depth: usize) -> bool {
    let mut index = 0;
    while index < segment.len() {
        match &segment[index] {
            ShellToken::Redirect => {
                index = skip_redirect(segment, index);
            }
            ShellToken::Separator => {
                index += 1;
            }
            ShellToken::Word(word) => {
                if is_shell_assignment(word) || is_leading_reserved_word(word) {
                    index += 1;
                    continue;
                }
                return command_word_contains_sudo(word, &segment[index + 1..], depth);
            }
        }
    }
    false
}

fn skip_redirect(segment: &[ShellToken], index: usize) -> usize {
    // A redirection operator is immediately followed by its target. If the
    // target is a separator or missing, only advance past the operator.
    if matches!(segment.get(index + 1), Some(ShellToken::Word(_))) {
        index + 2
    } else {
        index + 1
    }
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.trim_end_matches('+');
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_leading_reserved_word(word: &str) -> bool {
    matches!(
        word,
        "!" | "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "time" | "{"
    )
}

fn command_word_contains_sudo(word: &str, args: &[ShellToken], depth: usize) -> bool {
    if depth > MAX_SUDO_NESTING_DEPTH {
        return true;
    }
    let base = command_basename(word);
    if base == "sudo" || base == "sudoedit" {
        return true;
    }

    match base {
        "env" => command_after_wrapper(args, &["-u", "--unset", "-C", "--chdir"], depth + 1)
            .unwrap_or(false),
        "command" => {
            let mut index = 0;
            while index < args.len() {
                match &args[index] {
                    ShellToken::Redirect => index = skip_redirect(args, index),
                    ShellToken::Word(word) if word == "--" => break,
                    ShellToken::Word(word) if word == "-v" || word == "-V" => return false,
                    ShellToken::Word(word) if word.starts_with('-') => index += 1,
                    _ => break,
                }
            }
            command_after_wrapper(args, &[], depth + 1).unwrap_or(false)
        }
        "exec" => command_after_wrapper(args, &["-a"], depth + 1).unwrap_or(false),
        "nohup" | "setsid" => command_after_wrapper(args, &[], depth + 1).unwrap_or(false),
        "nice" => command_after_wrapper(args, &["-n", "--adjustment"], depth + 1).unwrap_or(false),
        "ionice" => command_after_wrapper(args, &["-c", "--class", "-n", "--classdata"], depth + 1)
            .unwrap_or(false),
        "stdbuf" => command_after_wrapper(
            args,
            &["-i", "-o", "-e", "--input", "--output", "--error"],
            depth + 1,
        )
        .unwrap_or(false),
        "timeout" => {
            let rest = skip_wrapper_positional(args, &["-s", "--signal", "-k", "--kill-after"]);
            command_after_wrapper(&rest, &[], depth + 1).unwrap_or(false)
        }
        "xargs" => command_after_wrapper(
            args,
            &[
                "-a",
                "--arg-file",
                "-d",
                "--delimiter",
                "-E",
                "-e",
                "-I",
                "-L",
                "-l",
                "-n",
                "-P",
                "-s",
                "--max-args",
                "--max-procs",
                "--max-chars",
            ],
            depth + 1,
        )
        .unwrap_or(false),
        "watch" => command_after_wrapper(
            args,
            &["-n", "--interval", "-d", "--differences", "-g", "--chgexit"],
            depth + 1,
        )
        .unwrap_or(false),
        "flock" => {
            // flock [options] <file> <command...>
            // flock [options] <file> -c <command>
            let rest =
                skip_wrapper_positional(args, &["-w", "--timeout", "-E", "--conflict-exit-code"]);
            match rest.first() {
                Some(ShellToken::Word(word)) if word == "-c" || word == "--command" => {
                    match rest.get(1) {
                        Some(ShellToken::Word(script)) => contains_sudo_inner(script, depth + 1),
                        _ => false,
                    }
                }
                Some(ShellToken::Word(_)) => command_word_contains_command(&rest, depth + 1),
                _ => false,
            }
        }
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" => shell_script_contains_sudo(args, depth),
        "eval" => {
            let script = args
                .iter()
                .filter_map(|token| match token {
                    ShellToken::Word(word) => Some(word.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            !script.is_empty() && contains_sudo_inner(&script, depth + 1)
        }
        _ => false,
    }
}

fn command_after_wrapper(
    args: &[ShellToken],
    value_options: &[&str],
    depth: usize,
) -> Option<bool> {
    let mut index = 0;
    while index < args.len() {
        match &args[index] {
            ShellToken::Redirect => {
                index = skip_redirect(args, index);
            }
            ShellToken::Separator => return None,
            ShellToken::Word(word) => {
                if is_shell_assignment(word) {
                    index += 1;
                    continue;
                }
                if word == "--" {
                    index += 1;
                    break;
                }
                if value_options.contains(&word.as_str()) {
                    index += 2;
                    continue;
                }
                if value_options
                    .iter()
                    .any(|option| word.starts_with(&format!("{option}=")))
                {
                    index += 1;
                    continue;
                }
                if word.starts_with('-') {
                    // -S/--split-string for env is a command string, not a flag.
                    if word == "-S" || word == "--split-string" {
                        if let Some(ShellToken::Word(script)) = args.get(index + 1) {
                            if contains_sudo_inner(script, depth) {
                                return Some(true);
                            }
                            index += 2;
                            continue;
                        }
                    }
                    index += 1;
                    continue;
                }
                break;
            }
        }
    }

    // Re-slice from the command word, then inspect it as a command position.
    let rest = &args[index.min(args.len())..];
    Some(command_word_contains_command(rest, depth))
}

fn skip_wrapper_positional(args: &[ShellToken], value_options: &[&str]) -> Vec<ShellToken> {
    let mut index = 0;
    while index < args.len() {
        match &args[index] {
            ShellToken::Redirect => {
                index = skip_redirect(args, index);
            }
            ShellToken::Separator => break,
            ShellToken::Word(word) => {
                if word == "--" {
                    index += 1;
                    break;
                }
                if value_options.contains(&word.as_str()) {
                    index += 2;
                    continue;
                }
                if word.starts_with('-') {
                    index += 1;
                    continue;
                }
                break;
            }
        }
    }
    // Skip one required positional (e.g. timeout duration) after the options.
    if index < args.len() {
        index += 1;
    }
    args[index.min(args.len())..].to_vec()
}

fn command_word_contains_command(rest: &[ShellToken], depth: usize) -> bool {
    let Some(ShellToken::Word(word)) = rest.first() else {
        return false;
    };
    command_word_contains_sudo(word, &rest[1..], depth)
}

fn shell_script_contains_sudo(args: &[ShellToken], depth: usize) -> bool {
    let words: Vec<&str> = args
        .iter()
        .filter_map(|token| match token {
            ShellToken::Word(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();

    for (index, word) in words.iter().enumerate() {
        if *word == "--" {
            break;
        }
        if word.starts_with("--") {
            continue;
        }
        if word.starts_with('-') && word.contains('c') {
            if let Some(script) = words.get(index + 1) {
                return contains_sudo_inner(script, depth + 1);
            }
            return false;
        }
    }

    false
}

fn nested_script_from_segment(segment: &[ShellToken]) -> Option<String> {
    let words: Vec<&str> = segment
        .iter()
        .filter_map(|token| match token {
            ShellToken::Word(word) => Some(word.as_str()),
            _ => None,
        })
        .collect();
    let base = command_basename(words.first()?);
    match base {
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "fish" => {
            for (index, word) in words.iter().enumerate().skip(1) {
                if *word == "--" {
                    break;
                }
                if word.starts_with("--") {
                    continue;
                }
                if word.starts_with('-') && word.contains('c') {
                    return words.get(index + 1).map(|script| (*script).to_string());
                }
            }
            None
        }
        "eval" => {
            let script = words.iter().skip(1).copied().collect::<Vec<_>>().join(" ");
            (!script.is_empty()).then_some(script)
        }
        _ => None,
    }
}

fn command_basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn tokenize_shell_tokens(command: &str) -> ShellLexed {
    let chars: Vec<char> = command.chars().collect();
    let mut tokens = Vec::new();
    let mut substitutions = Vec::new();
    let mut current = String::new();
    let mut index = 0;

    while index < chars.len() {
        let ch = chars[index];

        if ch.is_whitespace() {
            if ch == '\n' || ch == '\r' {
                push_word(&mut tokens, &mut current);
                push_separator(&mut tokens);
            } else {
                push_word(&mut tokens, &mut current);
            }
            index += 1;
            continue;
        }

        match ch {
            '#' if current.is_empty() => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            ';' | '|' | '&' | '(' | ')' | '{' | '}' => {
                if ch == '&' && chars.get(index + 1) == Some(&'>') {
                    push_word(&mut tokens, &mut current);
                    tokens.push(ShellToken::Redirect);
                    index += 2;
                    continue;
                }
                push_word(&mut tokens, &mut current);
                push_separator(&mut tokens);
                // Consume doubled operators (&&, ||) as one separator.
                if matches!(ch, '&' | '|') && chars.get(index + 1) == Some(&ch) {
                    index += 2;
                } else {
                    index += 1;
                }
            }
            '<' | '>' => {
                // A bare fd number directly before a redirect is not a command word.
                if !current.is_empty() && current.chars().all(|c| c.is_ascii_digit()) {
                    current.clear();
                } else {
                    push_word(&mut tokens, &mut current);
                }
                tokens.push(ShellToken::Redirect);
                index += 1;
                if matches!(
                    chars.get(index),
                    Some('>') | Some('<') | Some('&') | Some('|')
                ) {
                    index += 1;
                }
            }
            '\'' => {
                index += 1;
                while index < chars.len() {
                    let c = chars[index];
                    index += 1;
                    if c == '\'' {
                        break;
                    }
                    current.push(c);
                }
            }
            '"' => {
                index += 1;
                while index < chars.len() {
                    let c = chars[index];
                    if c == '"' {
                        index += 1;
                        break;
                    }
                    if c == '\\' {
                        index += 1;
                        if let Some(next) = chars.get(index) {
                            current.push(*next);
                            index += 1;
                        }
                        continue;
                    }
                    if c == '$' && chars.get(index + 1) == Some(&'(') {
                        index = extract_dollar_paren(&chars, index, &mut substitutions);
                        continue;
                    }
                    if c == '`' {
                        index = extract_backtick(&chars, index, &mut substitutions);
                        continue;
                    }
                    current.push(c);
                    index += 1;
                }
            }
            '\\' => {
                index += 1;
                if let Some(next) = chars.get(index) {
                    current.push(*next);
                    index += 1;
                }
            }
            '$' if chars.get(index + 1) == Some(&'(') => {
                if chars.get(index + 2) == Some(&'(') {
                    // Arithmetic expansion: skip it, do not treat as a command.
                    index = skip_arithmetic(&chars, index);
                    current.push_str("$((...))");
                } else {
                    index = extract_dollar_paren(&chars, index, &mut substitutions);
                }
            }
            '`' => {
                index = extract_backtick(&chars, index, &mut substitutions);
            }
            _ => {
                current.push(ch);
                index += 1;
            }
        }
    }

    push_word(&mut tokens, &mut current);
    ShellLexed {
        tokens,
        substitutions,
    }
}

fn push_word(tokens: &mut Vec<ShellToken>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(ShellToken::Word(std::mem::take(current)));
    }
}

fn push_separator(tokens: &mut Vec<ShellToken>) {
    if !matches!(tokens.last(), Some(ShellToken::Separator)) {
        tokens.push(ShellToken::Separator);
    }
}

fn extract_dollar_paren(chars: &[char], index: usize, substitutions: &mut Vec<String>) -> usize {
    // index points at '$'; index + 1 is '('.
    let mut i = index + 2;
    let mut depth = 1usize;
    let mut inner = String::new();
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && !in_single {
            inner.push(ch);
            i += 1;
            if let Some(next) = chars.get(i) {
                inner.push(*next);
                i += 1;
            }
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            inner.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            inner.push(ch);
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    substitutions.push(inner);
                    return i + 1;
                }
            }
        }
        inner.push(ch);
        i += 1;
    }

    substitutions.push(inner);
    chars.len()
}

fn extract_backtick(chars: &[char], index: usize, substitutions: &mut Vec<String>) -> usize {
    let mut i = index + 1;
    let mut inner = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            i += 1;
            if let Some(next) = chars.get(i) {
                inner.push(*next);
                i += 1;
            }
            continue;
        }
        if ch == '`' {
            substitutions.push(inner);
            return i + 1;
        }
        inner.push(ch);
        i += 1;
    }
    substitutions.push(inner);
    chars.len()
}

fn skip_arithmetic(chars: &[char], index: usize) -> usize {
    // index points at '$'; index + 1 and + 2 are '(' '('.
    let mut i = index + 3;
    let mut depth = 2usize;
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    chars.len()
}

#[cfg(test)]
mod tests {
    use super::{
        command_contains_sudo, shell_command_segments, strip_sudo_prefix, SudoPayloadKind,
    };

    #[test]
    fn preserves_shell_operators_after_stripping_leading_sudo() {
        let stripped = strip_sudo_prefix("sudo apt update && sudo apt install -y nginx");

        assert!(stripped.sudo_detected);
        assert!(stripped.ok);
        assert_eq!(stripped.command, "apt update && sudo apt install -y nginx");
        assert_eq!(stripped.user, None);
        assert_eq!(stripped.payload_kind(), Ok(SudoPayloadKind::Root));
    }

    #[test]
    fn strips_options_and_preserves_quotes() {
        let stripped = strip_sudo_prefix("sudo -E -u root bash -lc 'echo hi && echo ok'");

        assert!(stripped.sudo_detected);
        assert!(stripped.ok);
        assert_eq!(stripped.command, "bash -lc 'echo hi && echo ok'");
        assert_eq!(stripped.user.as_deref(), Some("root"));
        assert_eq!(stripped.payload_kind(), Ok(SudoPayloadKind::Root));
    }

    #[test]
    fn returns_failure_when_sudo_has_no_command() {
        let stripped = strip_sudo_prefix("sudo -E -u root");

        assert!(stripped.sudo_detected);
        assert!(!stripped.ok);
        assert!(stripped.command.is_empty());
        assert_eq!(stripped.user.as_deref(), Some("root"));
    }

    #[test]
    fn leaves_non_sudo_command_unchanged() {
        let stripped = strip_sudo_prefix("echo hello");

        assert!(!stripped.sudo_detected);
        assert!(stripped.ok);
        assert_eq!(stripped.command, "echo hello");
        assert_eq!(stripped.payload_kind(), Ok(SudoPayloadKind::NotSudo));
    }

    #[test]
    fn captures_user_and_group_flags() {
        let stripped = strip_sudo_prefix("sudo -u nobody -g nogroup id");

        assert_eq!(stripped.command, "id");
        assert_eq!(stripped.user.as_deref(), Some("nobody"));
        assert_eq!(stripped.group.as_deref(), Some("nogroup"));
    }

    #[test]
    fn captures_attached_and_equals_user_flags() {
        let attached = strip_sudo_prefix("sudo -unobody id");
        assert_eq!(attached.user.as_deref(), Some("nobody"));
        assert_eq!(attached.command, "id");

        let equals = strip_sudo_prefix("sudo --user=nobody id");
        assert_eq!(equals.user.as_deref(), Some("nobody"));
        assert_eq!(equals.command, "id");
    }

    #[test]
    fn numeric_user_without_passwd_still_resolves() {
        let stripped = strip_sudo_prefix("sudo -u 65534 id");
        assert_eq!(
            stripped.payload_kind(),
            Ok(SudoPayloadKind::User {
                uid: 65534,
                gid: lookup_gid_for_uid(65534),
            })
        );
    }

    #[test]
    fn unknown_user_is_rejected() {
        let stripped = strip_sudo_prefix("sudo -u aish-no-such-user-xyz id");
        assert_eq!(
            stripped.payload_kind(),
            Err("sudo_unknown_user".to_string())
        );
    }

    fn lookup_gid_for_uid(uid: u32) -> u32 {
        super::lookup_passwd_by_uid(uid).unwrap_or(uid)
    }

    #[test]
    fn command_contains_sudo_detects_common_forms() {
        for command in [
            "sudo id",
            "  sudo echo hi",
            "/usr/bin/sudo id",
            "/bin/sudo -u root id",
            "s'u'do id",
            "s\"u\"do id",
            "\\sudo id",
            "echo hi && sudo cat /etc/shadow",
            "echo hi || sudo id",
            "echo hi | sudo tee /tmp/x",
            "echo hi; sudo id",
            "(sudo id)",
            "echo $(sudo id)",
            "echo `sudo id`",
            "echo \"$(sudo id)\"",
            "bash -c 'sudo id'",
            "bash -lc 'echo hi && sudo id'",
            "sh -c \"sudo -u root id\"",
            "env FOO=bar sudo id",
            "env -u FOO sudo id",
            "command sudo id",
            "command sudo -v",
            "exec sudo id",
            "nohup sudo id",
            "nice -n 10 sudo id",
            "timeout 5 sudo id",
            "flock /tmp/lock sudo id",
            "flock -w 1 /tmp/lock sudo id",
            "flock /tmp/lock -c 'sudo id'",
            "xargs -0 sudo id",
            "eval 'sudo id'",
            "if true; then sudo id; fi",
            "> /tmp/out sudo id",
            "2>/dev/null sudo id",
        ] {
            assert!(
                command_contains_sudo(command),
                "expected sudo detection: {command}"
            );
        }
    }

    #[test]
    fn command_contains_sudo_ignores_mentions_and_quoted_strings() {
        for command in [
            "echo hi",
            "echo sudo",
            "echo 'sudo id'",
            "echo \"sudo is a command\"",
            "git commit -m 'handle sudo in docs'",
            "command -v sudo",
            "which sudo",
            "echo hi > sudo",
            "> sudo echo hi",
            "echo $(echo sudo)",
            "echo $((1 + 2))",
            "printf '%s\\n' sudo",
            "grep -n sudo /etc/sudoers",
            "flock /tmp/lock id",
            "flock /tmp/lock -c 'id'",
            "env FOO=bar echo hi",
            "timeout 5 ls",
        ] {
            assert!(
                !command_contains_sudo(command),
                "unexpected sudo detection: {command}"
            );
        }
    }

    #[test]
    fn command_contains_sudo_bounds_wrapper_recursion() {
        // Deeply nested wrappers must not exhaust the stack. Failing closed
        // (treating the command as potentially privileged) is the safe answer.
        let command = format!("{}sudo id", "env ".repeat(5_000));
        assert!(command_contains_sudo(&command));
    }

    #[test]
    fn shell_command_segments_splits_compounds_and_nested_shells() {
        let segments = shell_command_segments("echo hi && sudo rm -f /etc/aish/x; ls /tmp");
        assert_eq!(
            segments,
            vec!["echo hi", "sudo rm -f /etc/aish/x", "ls /tmp",]
        );

        let nested = shell_command_segments("bash -lc 'echo hi && sudo rm -f /etc/aish/x'");
        assert!(nested.iter().any(|segment| segment == "echo hi"));
        assert!(nested
            .iter()
            .any(|segment| segment == "sudo rm -f /etc/aish/x"));
    }
}
