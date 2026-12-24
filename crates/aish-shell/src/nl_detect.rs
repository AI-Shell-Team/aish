// NL detection for the local REPL: delegates core scoring to aish-pty and
// adds a PATH-based command check that requires the `which` crate.

// Re-export types from aish-pty so consumers don't need to import from both crates.
pub use aish_pty::nl_detect::NlLanguage;
pub use aish_pty::nl_detect::NlVerdict;

/// Shell builtins and keywords that a PATH lookup cannot resolve but are still
/// shell syntax, never natural-language questions.
const SHELL_BUILTINS: &[&str] = &[
    ".",
    ":",
    "[",
    "[[",
    "]]",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "case",
    "cd",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "coproc",
    "declare",
    "dirs",
    "disown",
    "do",
    "done",
    "echo",
    "elif",
    "else",
    "enable",
    "esac",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fc",
    "fg",
    "fi",
    "for",
    "function",
    "getopts",
    "hash",
    "help",
    "history",
    "if",
    "in",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "printf",
    "pushd",
    "pwd",
    "read",
    "readarray",
    "readonly",
    "return",
    "select",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "then",
    "time",
    "times",
    "trap",
    "true",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "until",
    "wait",
    "while",
];

struct ParsedCommandWord {
    word: String,
    incomplete: bool,
}

/// Parse the first shell word, removing quotes and backslash escapes so
/// `"echo"` and `\echo` resolve to the same command word. Stops at unquoted
/// whitespace or a shell operator. This is a small routing-oriented parser,
/// not a full shell grammar.
fn parse_first_command_word(input: &str) -> ParsedCommandWord {
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in input.trim_start().chars() {
        if escaped {
            word.push(c);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' {
                escaped = true;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => escaped = true,
            c if c.is_whitespace() => break,
            '|' | '&' | ';' | '<' | '>' | '`' | '(' | ')' | '\n' | '\r' => break,
            _ => word.push(c),
        }
    }
    ParsedCommandWord {
        word,
        incomplete: quote.is_some() || escaped,
    }
}

/// True when the line contains shell syntax (operators, assignments, explicit
/// paths, flags, globs, builtins/keywords) and must therefore stay on the
/// shell execution path rather than being auto-routed to AI.
fn is_shell_command_form(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '|' | '&' | ';' | '>' | '<' | '`' | '\n' | '\r'))
    {
        return true;
    }
    // Variable expansion such as `$HOME`, `$(cmd)`, `${var}`, `$1` or a
    // special parameter (`$?`, `$$`, `$!`, `$#`, `$@`, `$-`, `$*`) is shell
    // syntax. Bare dollar text without a parameter is left to the scorer.
    let chars: Vec<char> = trimmed.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == '$' {
            if let Some(next) = chars.get(i + 1) {
                if next.is_ascii_alphanumeric()
                    || matches!(
                        next,
                        '_' | '(' | '{' | '?' | '$' | '!' | '#' | '@' | '-' | '*'
                    )
                {
                    return true;
                }
            }
        }
    }
    let parsed = parse_first_command_word(trimmed);
    if parsed.incomplete || parsed.word.is_empty() {
        return true;
    }
    let first = parsed.word.as_str();
    let raw_first = trimmed.split_whitespace().next().unwrap_or("");
    if SHELL_BUILTINS.contains(&first) {
        return true;
    }
    // Leading environment assignment: `FOO=bar cmd ...`.
    if let Some(eq) = first.find('=') {
        let name = &first[..eq];
        let valid_name = !name.is_empty()
            && !name.as_bytes()[0].is_ascii_digit()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if valid_name {
            return true;
        }
    }
    // Explicit path or home expansion.
    if first.starts_with("./")
        || first.starts_with("../")
        || first.starts_with('~')
        || first.starts_with('/')
    {
        return true;
    }
    // Subshell/group/comment/function syntax.
    if first.starts_with('(')
        || first.starts_with('{')
        || first.starts_with('[')
        || first.starts_with('!')
        || first.starts_with('#')
        || raw_first.contains('(')
    {
        return true;
    }
    // Shell glob in the command word.
    if first.contains('?') || first.contains('[') {
        return true;
    }
    // Flags and globs belong to shell commands.
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens
        .iter()
        .any(|token| token.len() > 1 && token.starts_with('-'))
    {
        return true;
    }
    tokens.iter().any(|token| token.contains('*'))
}

/// Check whether input looks like natural language rather than a shell command.
/// Wraps `aish_pty::nl_detect::looks_like_natural_language` with an additional
/// PATH check: if the first token resolves to an executable, it is never NL.
/// Shell-syntax guarding for automatic routing lives in
/// [`is_auto_route_candidate`], so the default Y/n confirmation path keeps its
/// existing behavior.
pub fn detect(input: &str) -> NlVerdict {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return NlVerdict::not_nl();
    }

    // If the first command word resolves to an executable, treat as command.
    // Parse quotes/escapes first so `"ls"` and `\ls` resolve like `ls`.
    let parsed = parse_first_command_word(trimmed);
    let raw_first = trimmed.split_whitespace().next().unwrap_or("");
    let first_token = if parsed.word.is_empty() {
        raw_first
    } else {
        parsed.word.as_str()
    };
    if which::which(first_token).is_ok() {
        return NlVerdict::not_nl();
    }

    // Delegate core NL detection to aish-pty.
    if aish_pty::nl_detect::looks_like_natural_language(input) {
        // Determine language for the verdict.
        let is_cjk = input
            .chars()
            .filter(|c| !c.is_whitespace())
            .any(|c| matches!(c, '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' | '\u{F900}'..='\u{FAFF}'));
        NlVerdict {
            is_natural_language: true,
            score: 0,
            language: if is_cjk {
                NlLanguage::Chinese
            } else {
                NlLanguage::English
            },
        }
    } else {
        NlVerdict::not_nl()
    }
}

/// Strict auto-routing predicate for `auto_detect_nl`: shell syntax stays on
/// the shell path; otherwise defer to the base detection used by the
/// interactive Y/n prompt.
pub fn is_auto_route_candidate(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() || is_shell_command_form(trimmed) {
        return false;
    }
    detect(input).is_natural_language
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_single_token_not_nl() {
        let v = detect("whoami");
        assert!(!v.is_natural_language);
    }

    #[test]
    fn test_detect_real_command_not_nl() {
        let v = detect("ls -la");
        assert!(!v.is_natural_language);
    }

    #[test]
    fn test_detect_english_sentence() {
        let v = detect("list all files");
        if which::which("list").is_err() {
            assert!(v.is_natural_language);
            assert_eq!(v.language, NlLanguage::English);
        }
    }

    #[test]
    fn test_detect_chinese() {
        let v = detect("列出所有文件");
        assert!(v.is_natural_language);
        assert_eq!(v.language, NlLanguage::Chinese);
    }

    #[test]
    fn test_detect_chinese_with_command_prefix() {
        let v = detect("ls 列出文件");
        assert!(!v.is_natural_language);
    }

    #[test]
    fn test_detect_empty() {
        assert!(!detect("").is_natural_language);
        assert!(!detect("   ").is_natural_language);
    }

    #[test]
    fn test_detect_git_command_not_nl() {
        let v = detect("git status");
        assert!(!v.is_natural_language);
    }

    #[test]
    fn test_detect_shell_constructs_not_nl() {
        // Base detection keeps the pre-existing confirmation-path behavior;
        // the strict shell guard only applies to automatic routing.
        assert!(detect("如何查找 *.log 文件").is_natural_language);
        assert!(!is_auto_route_candidate("如何查找 *.log 文件"));
        assert!(!is_auto_route_candidate("FOO=1 show all"));
        assert!(!is_auto_route_candidate("foo | show all"));
        assert!(!is_auto_route_candidate("show all > out.txt"));
        assert!(!is_auto_route_candidate("./show all"));
        assert!(!is_auto_route_candidate("show all -la"));
        assert!(!is_auto_route_candidate("for all files"));
        assert!(!is_auto_route_candidate("$HOME show all"));
        assert!(!is_auto_route_candidate("gti status"));
    }

    #[test]
    fn test_auto_route_rejects_missing_shell_forms() {
        assert!(!is_auto_route_candidate("help read"));
        assert!(!is_auto_route_candidate("coproc echo all files"));
        assert!(!is_auto_route_candidate("show all files $?"));
        assert!(!is_auto_route_candidate("show all files $$"));
        assert!(!is_auto_route_candidate("\"echo\" all files"));
        assert!(!is_auto_route_candidate("chec? all files"));
        assert!(!is_auto_route_candidate("chec[0] all files"));
        assert!(!is_auto_route_candidate("\"ls\" all files"));
    }

    #[test]
    fn test_detect_normalizes_quoted_command_word() {
        assert!(!detect("\"ls\" all files").is_natural_language);
        assert!(!detect("\\ls all files").is_natural_language);
    }

    #[test]
    fn test_auto_route_accepts_plain_nl() {
        let v = detect("列出所有文件");
        assert!(v.is_natural_language);
        assert!(is_auto_route_candidate("列出所有文件"));
        if which::which("list").is_err() {
            assert!(is_auto_route_candidate("list all files"));
        }
    }
}
