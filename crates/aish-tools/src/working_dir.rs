//! Per-session working-directory resolution for tools running in a shared process.

use std::path::{Path, PathBuf};

/// Resolve a tool path argument against an optional session working directory.
///
/// Absolute paths and `~` expansions stay independent of the working directory;
/// relative paths are joined to it, or left relative when the caller (the
/// interactive shell) relies on the process directory.
pub fn resolve_path(working_dir: Option<&Path>, raw: &str) -> PathBuf {
    let expanded = shellexpand::tilde(raw).to_string();
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        return path;
    }
    match working_dir {
        Some(base) => base.join(path),
        None => path,
    }
}

/// Lossy string form for tools whose existing internals take `&str` paths.
pub fn resolve_path_string(working_dir: Option<&Path>, raw: &str) -> String {
    resolve_path(working_dir, raw)
        .to_string_lossy()
        .into_owned()
}

/// POSIX-safe shell quoting for a single argument.
pub fn shell_quote(value: &str) -> String {
    aish_pty::shell_quote_escape(value)
}

/// Session working directory, else the process directory, else `fallback`.
pub fn base_dir(working_dir: Option<&Path>, fallback: &str) -> PathBuf {
    working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from(fallback))
}

/// Resolve the optional `root` argument: non-empty roots go through
/// [`resolve_path`], otherwise fall back to the session working directory.
pub fn resolve_root(root: Option<&str>, working_dir: Option<&Path>) -> PathBuf {
    match root {
        Some(r) if !r.trim().is_empty() => resolve_path(working_dir, r),
        _ => base_dir(working_dir, "."),
    }
}

/// Some(prefix) when commands should run under a session working directory.
pub fn cd_prefix(working_dir: Option<&Path>) -> Option<String> {
    working_dir.map(|dir| format!("cd -- {} && ", shell_quote(&dir.to_string_lossy())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_path_uses_working_dir() {
        assert_eq!(
            resolve_path(Some(Path::new("/tmp/work")), "src/lib.rs"),
            PathBuf::from("/tmp/work/src/lib.rs")
        );
        assert_eq!(
            resolve_path(Some(Path::new("/tmp/work")), "/etc/hosts"),
            PathBuf::from("/etc/hosts")
        );
        assert_eq!(
            resolve_path(None, "src/lib.rs"),
            PathBuf::from("src/lib.rs")
        );
    }

    #[test]
    fn shell_quote_handles_single_quotes() {
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
