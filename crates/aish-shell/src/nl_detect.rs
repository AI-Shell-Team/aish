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
    // Variable expansion such as `$HOME`, `$(cmd)`, `${var}` or `$1` is shell
    // syntax. Bare dollar text without an identifier is left to the scorer.
    let chars: Vec<char> = trimmed.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == '$' {
            if let Some(next) = chars.get(i + 1) {
                if next.is_ascii_alphanumeric() || matches!(next, '_' | '(' | '{') {
                    return true;
                }
            }
        }
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let Some(first) = tokens.first().copied() else {
        return false;
    };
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
        || first.contains('(')
    {
        return true;
    }
    // Flags and globs belong to shell commands.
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
pub fn detect(input: &str) -> NlVerdict {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return NlVerdict::not_nl();
    }

    // Shell syntax wins over natural language; never route constructs such as
    // pipelines, assignments, explicit paths or builtins to AI.
    if is_shell_command_form(trimmed) {
        return NlVerdict::not_nl();
    }

    // If the first token is found in PATH, treat as command (not NL).
    let first_token = trimmed.split_whitespace().next().unwrap_or("");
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
        assert!(!detect("FOO=1 show all").is_natural_language);
        assert!(!detect("foo | show all").is_natural_language);
        assert!(!detect("show all > out.txt").is_natural_language);
        assert!(!detect("./show all").is_natural_language);
        assert!(!detect("show all -la").is_natural_language);
        assert!(!detect("for all files").is_natural_language);
        assert!(!detect("$HOME show all").is_natural_language);
        assert!(!detect("gti status").is_natural_language);
    }

    #[test]
    fn test_detect_plain_nl_still_matches() {
        let v = detect("列出所有文件");
        assert!(v.is_natural_language);
        assert_eq!(v.language, NlLanguage::Chinese);
    }
}
