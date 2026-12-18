//! Explicit working-directory extraction from worker task text.
//!
//! The supervisor's ticket workspace is an internal scratch directory. When a
//! person names a project directory in their request (`工作目录 /repo`,
//! `working directory: /repo`, `cwd: /repo`), the external agent must run in
//! that directory instead of silently editing files in the scratch tree.
//! Planner prompts are told to repeat the directory verbatim on its own
//! `工作目录：<absolute path>` line; this parser is the deterministic bridge from
//! that prose to the child process `--cwd`.

use std::path::PathBuf;

/// Keywords that introduce a working directory in user or planner text.
const KEYS: &[&str] = &[
    "working directory",
    "working_directory",
    "work directory",
    "workdir",
    "work dir",
    "工作目录",
    "cwd",
];

/// Extract the first absolute working directory named in `text`.
///
/// The returned path is not checked against the filesystem here: callers that
/// are about to spawn a worker should require `is_dir()`. A relative path is
/// ignored because the worker's own current directory would make it ambiguous.
pub fn working_directory_from_text(text: &str) -> Option<PathBuf> {
    let lower = text.to_ascii_lowercase();
    for key in KEYS {
        let needle = key.to_ascii_lowercase();
        let mut offset = 0usize;
        while let Some(found) = lower[offset..].find(&needle) {
            let start = offset + found;
            let end = start + needle.len();
            if key.is_ascii() && !ascii_boundary(text, start, end) {
                offset = end;
                continue;
            }
            if let Some(path) = parse_directory_after(text, end) {
                return Some(PathBuf::from(path));
            }
            offset = end;
        }
    }
    None
}

fn ascii_boundary(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    let wordish = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    !wordish(before) && !wordish(after)
}

/// Characters that end an unquoted directory token.
fn breaks_unquoted_directory(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '。' | '，'
                | ','
                | '；'
                | ';'
                | '、'
                | '）'
                | ')'
                | '('
                | '（'
                | ']'
                | '}'
                | '」'
                | '』'
                | '”'
                | '"'
                | '\''
                | '`'
        )
}

/// Append the project directory as a worker hint when `text` names no
/// explicit working directory.
///
/// The parser ignores relative paths, so an unusable cwd leaves the text
/// untouched rather than inventing an ambiguous directory. The user's own
/// text is preserved verbatim ahead of the hint.
pub fn with_working_directory_hint(text: &str, cwd: &str) -> String {
    if text.trim().is_empty()
        || cwd.is_empty()
        || !std::path::Path::new(cwd).is_absolute()
        || working_directory_from_text(text).is_some()
    {
        return text.to_string();
    }
    let path =
        if cwd.chars().any(breaks_unquoted_directory) || cwd.ends_with('.') || cwd.ends_with(':') {
            let quote = ['"', '\'', '`']
                .into_iter()
                .find(|quote| !cwd.contains(*quote))
                .unwrap_or('"');
            format!("{quote}{cwd}{quote}")
        } else {
            cwd.to_string()
        };
    format!("{}\n\n工作目录：{path}", text.trim_end())
}

fn parse_directory_after(text: &str, index: usize) -> Option<String> {
    let mut rest = text.get(index..)?.trim_start();
    if let Some(ch) = rest.chars().next() {
        if matches!(ch, ':' | '：' | '=') {
            rest = rest[ch.len_utf8()..].trim_start();
        }
    }
    let first = rest.chars().next()?;
    let (token, quoted) = if matches!(first, '"' | '\'' | '`') {
        let body = &rest[first.len_utf8()..];
        let end = body.find(first)?;
        (&body[..end], true)
    } else {
        let end = rest
            .char_indices()
            .find(|(_, ch)| breaks_unquoted_directory(*ch))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        (&rest[..end], false)
    };
    // A quoted path is taken verbatim so a directory whose name ends in a
    // punctuation character survives; only unquoted prose needs the trailing
    // sentence punctuation stripped.
    let token = if quoted {
        token
    } else {
        token.trim_end_matches(['.', ',', ';', ':', ')', '。', '，', '；', '、'])
    };
    if token.starts_with('/') && token.len() > 1 && !token.contains('\0') {
        Some(token.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chinese_and_english_directory_hints() {
        assert_eq!(
            working_directory_from_text(
                "调用 omp，工作目录 /tmp/aish-live/repo（请先 cd 到该目录）。"
            ),
            Some(PathBuf::from("/tmp/aish-live/repo"))
        );
        assert_eq!(
            working_directory_from_text(
                "调用 omp\n\n工作目录：/tmp/aish-live/repo。先 cd 到该目录"
            ),
            Some(PathBuf::from("/tmp/aish-live/repo"))
        );
        assert_eq!(
            working_directory_from_text("working directory: `/workspace/project`"),
            Some(PathBuf::from("/workspace/project"))
        );
        assert_eq!(
            working_directory_from_text("cwd=/srv/app, run the tests"),
            Some(PathBuf::from("/srv/app"))
        );
    }

    #[test]
    fn ignores_relative_and_ambiguous_values() {
        assert_eq!(working_directory_from_text("cwd: relative/path"), None);
        assert_eq!(working_directory_from_text("abcwd: /tmp/x"), None);
        assert_eq!(working_directory_from_text("没有目录信息"), None);
    }

    #[test]
    fn quoted_paths_preserve_spaces_and_trailing_punctuation() {
        assert_eq!(
            working_directory_from_text("工作目录：\"/tmp/my project\""),
            Some(PathBuf::from("/tmp/my project"))
        );
        // Sentence punctuation outside the quotes is prose, not part of the path.
        assert_eq!(
            working_directory_from_text("工作目录：\"/tmp/my project\"。先 cd 到该目录"),
            Some(PathBuf::from("/tmp/my project"))
        );
        // A directory whose own name ends in a dot survives inside quotes.
        assert_eq!(
            working_directory_from_text("工作目录：\"/tmp/dir.\""),
            Some(PathBuf::from("/tmp/dir."))
        );
        // Unquoted prose still loses its sentence punctuation.
        assert_eq!(
            working_directory_from_text("workdir: /tmp/repo。"),
            Some(PathBuf::from("/tmp/repo"))
        );
        let dotted = with_working_directory_hint("do the work", "/tmp/repo.");
        assert_eq!(
            working_directory_from_text(&dotted),
            Some(PathBuf::from("/tmp/repo."))
        );
    }
}
