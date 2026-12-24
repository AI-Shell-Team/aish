// NL detection for the local REPL: delegates core scoring to aish-pty and
// adds a PATH-based command check that requires the `which` crate.

// Re-export types from aish-pty so consumers don't need to import from both crates.
pub use aish_pty::nl_detect::NlLanguage;
pub use aish_pty::nl_detect::NlVerdict;

/// Bash's default IFS whitespace. Rust's `char::is_whitespace` is broader
/// (e.g. U+00A0) and must not be used to split shell words.
fn is_bash_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

/// First Bash-delimited word of a line.
pub fn first_bash_word(input: &str) -> Option<&str> {
    input
        .split(is_bash_whitespace)
        .find(|word| !word.is_empty())
}

/// Positive allowlist for plain-prose input.
///
/// Automatic routing must not depend on enumerating shell syntax: any
/// character that could carry shell meaning (operators, quotes, expansions,
/// globs, paths, assignments, flags) is rejected here. Only ordinary words,
/// whitespace, safe prose punctuation and non-ASCII text remain; command-word
/// resolution is then delegated to the live shell session.
pub fn is_plain_prose(input: &str) -> bool {
    let trimmed = input.trim_matches(is_bash_whitespace);
    if trimmed.is_empty() {
        return false;
    }
    // A single non-ASCII token ending in `?` is ambiguous: it may be a shell
    // glob (`文件?`) rather than sentence punctuation. Keep it on the shell
    // path; multi-word sentences and full-width `？` remain auto-routable.
    let single_non_ascii_token = !trimmed.is_ascii()
        && trimmed
            .split(is_bash_whitespace)
            .filter(|word| !word.is_empty())
            .count()
            == 1;
    // Trailing `!!` / `??` are shell history expansion / double globs, not
    // prose punctuation. A lone terminal `!` or `?` is safe.
    let mut trailing_bangs = 0usize;
    let mut trailing_questions = 0usize;
    for c in trimmed.chars().rev().take_while(|c| matches!(c, '?' | '!')) {
        if c == '!' {
            trailing_bangs += 1;
        } else {
            trailing_questions += 1;
        }
    }
    if trailing_bangs > 1 || trailing_questions > 1 {
        return false;
    }
    // A trailing run of sentence punctuation is prose. `?` elsewhere is a
    // shell glob and `!` elsewhere triggers history expansion.
    let sentence_end = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, c)| matches!(c, '?' | '!'))
        .last()
        .map(|(idx, _)| idx)
        .unwrap_or(trimmed.len());
    for (idx, c) in trimmed.char_indices() {
        if c.is_control() {
            return false;
        }
        if c.is_whitespace() || c.is_alphanumeric() || c == '_' {
            continue;
        }
        if !c.is_ascii() {
            // Non-ASCII text (CJK and other scripts/punctuation) is not
            // shell syntax in bash.
            continue;
        }
        match c {
            '.' | ',' | ':' | '-' => {}
            '?' if idx >= sentence_end && !single_non_ascii_token => {}
            '!' if idx >= sentence_end => {}
            _ => return false,
        }
    }
    // Leading dash/dot tokens are options, paths or command names.
    !trimmed
        .split(is_bash_whitespace)
        .filter(|word| !word.is_empty())
        .any(|token| token.starts_with('-') || token.starts_with('.'))
}

/// Check whether input looks like natural language rather than a shell command.
/// Wraps `aish_pty::nl_detect::looks_like_natural_language` with an additional
/// PATH check: if the first token resolves to an executable, it is never NL.
///
/// This is the legacy detector used by the interactive Y/n confirmation path;
/// automatic routing additionally requires `is_plain_prose` and a live-shell
/// command-word check.
pub fn detect(input: &str) -> NlVerdict {
    let trimmed = input.trim();
    if trimmed.is_empty() {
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
    fn test_legacy_confirm_path_keeps_quoted_input_behavior() {
        // The legacy detector intentionally keeps its raw-token PATH lookup;
        // auto routing is the path that adds stricter command resolution.
        assert!(detect("\"ls\" all files").is_natural_language);
        assert!(detect("如何查找 *.log 文件").is_natural_language);
    }

    #[test]
    fn test_plain_prose_accepts_natural_language() {
        assert!(is_plain_prose("list all files"));
        assert!(is_plain_prose("what time is it?"));
        assert!(is_plain_prose("really?!"));
        assert!(is_plain_prose("show all files!"));
        assert!(is_plain_prose("你好!"));
        assert!(is_plain_prose("你好？"));
        assert!(is_plain_prose("列出所有文件"));
        assert!(is_plain_prose("帮我看一下磁盘使用情况，谢谢。"));
        assert!(is_plain_prose("how to check well-known disk usage"));
        assert_eq!(first_bash_word("  show all"), Some("show"));
        assert_eq!(first_bash_word("文件\u{a0}?"), Some("文件\u{a0}?"));
    }

    #[test]
    fn test_plain_prose_rejects_shell_forms() {
        for input in [
            "FOO=1 show all",
            "foo | show all",
            "show all > out.txt",
            "show all; ls",
            "./show all",
            "scripts/show all files",
            "show all -la",
            "show all files *.log",
            "show all files [ab]",
            "show all files file?.txt",
            "show all files {a,b}",
            "show all files $?",
            "$HOME show all",
            "\"echo\" all files",
            "chec? all files",
            "chec[0] all files",
            "show all (files)",
            "show all # comment",
            "show all `date`",
            "show all files\nls",
            "what? why",
            "what??",
            "show all files !!",
            "文件?",
            "文件\u{a0}?",
        ] {
            assert!(!is_plain_prose(input), "must reject shell form: {input:?}");
        }
    }
}
