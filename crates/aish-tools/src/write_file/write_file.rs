use std::io::Read;
use std::path::{Path, PathBuf};

use aish_i18n;
use aish_llm::{PreflightResult, Tool, ToolResult};

use super::prompt;
use crate::fs::{atomic_write, SharedSnapshotStore, SnapshotOp, SnapshotTag};
use crate::working_dir::resolve_path_string;

/// Upper bound on the total content write_file accepts in a single call.
/// Files larger than this are rejected to avoid unbounded memory use.
const MAX_WRITE_BYTES: usize = 256 * 1024; // 256 KiB

/// Upper bound on the prior content stored for /undo rollback. Files whose
/// existing content exceeds this are still written (up to MAX_WRITE_BYTES)
/// but are not snapshotted — the overwrite is not undoable, which preflight
/// surfaces as a confirmation prompt (issue #454).
const SNAPSHOT_MAX_BYTES: usize = 32 * 1024; // 32 KiB

/// Write file tool (creates or overwrites).
pub struct WriteFileTool {
    store: Option<SharedSnapshotStore>,
    working_dir: Option<PathBuf>,
}

impl Default for WriteFileTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteFileTool {
    pub fn new() -> Self {
        Self {
            store: None,
            working_dir: None,
        }
    }

    pub fn with_store(store: SharedSnapshotStore) -> Self {
        Self {
            store: Some(store),
            working_dir: None,
        }
    }

    pub fn with_working_dir(mut self, working_dir: Option<PathBuf>) -> Self {
        self.working_dir = working_dir;
        self
    }
}

impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        prompt::DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        prompt::parameters()
    }

    fn prompt(&self) -> &str {
        prompt::PROMPT
    }

    /// Overwriting an existing file whose prior content cannot be snapshotted
    /// (unreadable, or larger than the rollback memory cap) is NOT undoable.
    /// Require explicit user confirmation BEFORE the write happens, so the
    /// irreversible action never silently proceeds (issue #454).
    fn preflight(&self, args: &serde_json::Value) -> PreflightResult {
        // Without a snapshot store there is no rollback layer at all, so
        // every overwrite is best-effort; confirm those too.
        let store_missing = self.store.is_none();
        let raw_path = match args.get("path").and_then(|p| p.as_str()) {
            Some(p) => p,
            None => return PreflightResult::Allow,
        };
        let path = resolve_path_string(self.working_dir.as_deref(), raw_path);
        let path = path.as_str();
        if !Path::new(path).exists() {
            return PreflightResult::Allow;
        }
        let unundoable = store_missing
            || match std::fs::metadata(path) {
                Err(_) => true,
                Ok(md) => {
                    md.len() > SNAPSHOT_MAX_BYTES as u64
                        // Within budget: verify readability without loading
                        // the whole prior into memory.
                        || std::fs::File::open(path).is_err()
                }
            };
        if !unundoable {
            return PreflightResult::Allow;
        }
        let mut args_map = std::collections::HashMap::new();
        args_map.insert("path".to_string(), path.to_string());
        PreflightResult::Confirm {
            message: aish_i18n::t_with_args("tools.fs.write_file.not_undoable_confirm", &args_map),
            reason: aish_i18n::t_with_args("tools.fs.write_file.not_undoable_reason", &args_map),
            security: None,
        }
    }

    fn execute(&self, args: serde_json::Value) -> ToolResult {
        let raw_path = match args.get("path").and_then(|p| p.as_str()) {
            Some(p) => p,
            None => return ToolResult::error(aish_i18n::t("tools.fs.write_file.missing_path")),
        };
        let path = resolve_path_string(self.working_dir.as_deref(), raw_path);
        let path = path.as_str();
        let content = match args.get("content").and_then(|c| c.as_str()) {
            Some(c) => c,
            None => return ToolResult::error(aish_i18n::t("tools.fs.write_file.missing_content")),
        };

        if content.len() > MAX_WRITE_BYTES {
            let mut args_map = std::collections::HashMap::new();
            args_map.insert("path".to_string(), path.to_string());
            args_map.insert("size".to_string(), content.len().to_string());
            args_map.insert("limit".to_string(), MAX_WRITE_BYTES.to_string());
            return ToolResult::error(aish_i18n::t_with_args(
                "tools.fs.write_file.content_too_large",
                &args_map,
            ));
        }

        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    let mut args_map = std::collections::HashMap::new();
                    args_map.insert("error".to_string(), e.to_string());
                    return ToolResult::error(aish_i18n::t_with_args(
                        "tools.fs.write_file.create_dirs_failed",
                        &args_map,
                    ));
                }
            }
        }
        // Capture prior content for rollback before overwriting. Use raw
        // bytes (not read_to_string) so binary files are snapshotted too.
        // `None` means the file does not exist yet (undo deletes). A read
        // failure on an existing-but-unreadable file MUST NOT record a bogus
        // empty prior — that would make /undo truncate the file to zero
        // bytes. Instead `skip_rollback` refreshes only the anchor tag (no
        // history entry), so the write stays undoable-safe.
        let (prior, skip_rollback): (Option<Vec<u8>>, bool) = match self.store.as_ref() {
            Some(_) => {
                if !Path::new(path).exists() {
                    (None, false)
                } else {
                    // Read at most one byte past the snapshot budget.
                    // `std::fs::read` would materialize the entire prior
                    // file in memory before checking its length, so
                    // overwriting a huge file could OOM even though the
                    // snapshot is going to be discarded (issue #694).
                    match std::fs::File::open(path) {
                        Ok(file) => {
                            let cap = (SNAPSHOT_MAX_BYTES + 1) as u64;
                            let mut bytes = Vec::with_capacity(SNAPSHOT_MAX_BYTES + 1);
                            match file.take(cap).read_to_end(&mut bytes) {
                                Ok(_) if bytes.len() > SNAPSHOT_MAX_BYTES => {
                                    // Prior larger than the snapshot budget:
                                    // the overwrite still happens, it just
                                    // isn't undoable — preflight already
                                    // surfaced a confirmation prompt for
                                    // this case (issue #454).
                                    (None, true)
                                }
                                Ok(_) => (Some(bytes), false),
                                Err(_) => (None, true),
                            }
                        }
                        Err(_) => (None, true),
                    }
                }
            }
            None => (None, false),
        };
        match atomic_write(Path::new(path), content.as_bytes()) {
            Ok(()) => {
                let tag_suffix = if let Some(store) = &self.store {
                    let mut g = store.lock().unwrap_or_else(|e| e.into_inner());
                    if skip_rollback {
                        // No safe prior to restore: refresh the anchor tag
                        // only, without pushing a rollback entry.
                        g.record_read(Path::new(path), content);
                    } else {
                        g.record_mutation(Path::new(path), prior, content, SnapshotOp::Write);
                    }
                    let new_tag = SnapshotTag::from_content(content);
                    // Surface that this write is not undoable (prior was
                    // unreadable or oversized) so the caller knows /undo
                    // and /rollback cannot bring the old content back.
                    if skip_rollback {
                        format!(
                            "\n[{}#{}]{}",
                            path,
                            new_tag,
                            aish_i18n::t("tools.fs.write_file.not_undoable_suffix")
                        )
                    } else {
                        format!("\n[{}#{}]", path, new_tag)
                    }
                } else {
                    String::new()
                };
                let mut args_map = std::collections::HashMap::new();
                args_map.insert("bytes".to_string(), content.len().to_string());
                args_map.insert("path".to_string(), path.to_string());
                ToolResult::success(format!(
                    "{}{}",
                    aish_i18n::t_with_args("tools.fs.write_file.write_success", &args_map),
                    tag_suffix
                ))
            }
            Err(e) => {
                let mut args_map = std::collections::HashMap::new();
                args_map.insert("path".to_string(), path.to_string());
                args_map.insert("error".to_string(), e.to_string());
                ToolResult::error(aish_i18n::t_with_args(
                    "tools.fs.write_file.write_failed",
                    &args_map,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aish_llm::Tool;
    use std::fs;

    #[test]
    fn test_write_file_creates_parent_dirs() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let file_path = dir.path().join("nested").join("deep").join("test.txt");

        let tool = WriteFileTool::new();
        let result = tool.execute(serde_json::json!({
            "path": file_path.to_str().unwrap(),
            "content": "hello world"
        }));

        assert!(result.ok);
        let content = fs::read_to_string(&file_path).unwrap();
        assert_eq!(content, "hello world");
    }

    #[test]
    fn test_write_file_size_limit() {
        aish_i18n::set_locale("en-US");

        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let file_path = dir.path().join("big.txt");

        let tool = WriteFileTool::new();
        let result = tool.execute(serde_json::json!({
            "path": file_path.to_str().unwrap(),
            "content": "x".repeat(MAX_WRITE_BYTES + 1)
        }));

        assert!(!result.ok);
        assert!(
            result.output.contains("limit") || result.output.contains("bytes"),
            "Expected size limit error, got: {}",
            result.output
        );
        assert!(!file_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_file_unreadable_prior_skips_rollback() {
        // Regression (#1): an existing-but-unreadable file must NOT record
        // an empty prior — otherwise /undo would restore zero bytes and
        // truncate the file. The write still succeeds; the store just skips
        // the rollback entry while refreshing the anchor tag.
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};

        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("write_only.txt");
        fs::write(&f, "secret-prior").unwrap();
        // write-only (0o222): writable, NOT readable
        fs::set_permissions(&f, fs::Permissions::from_mode(0o222)).unwrap();

        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store.clone());
        let res = tool.execute(serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "new-content",
        }));
        assert!(res.ok, "write must succeed on a write-only file");

        let g = store.lock().unwrap();
        assert_eq!(
            g.history_len(),
            0,
            "unreadable prior must not enter the rollback chain"
        );
        assert!(
            g.current_tag(std::path::Path::new(&f)).is_some(),
            "anchor tag should still be refreshed"
        );
    }
    #[test]
    fn write_file_oversized_prior_skips_rollback() {
        // A prior larger than SNAPSHOT_MAX_BYTES must not enter history
        // (memory cap). The overwrite still succeeds; it just isn't
        // undoable — preflight already surfaced a confirmation prompt.
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};

        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("big.log");
        fs::write(&f, "x".repeat(SNAPSHOT_MAX_BYTES + 1)).unwrap();

        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store.clone());
        let res = tool.execute(serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "small",
        }));
        assert!(res.ok, "overwrite of an oversized prior must still succeed");

        let g = store.lock().unwrap();
        assert_eq!(
            g.history_len(),
            0,
            "oversized prior must not enter the rollback chain"
        );
        assert!(
            g.current_tag(std::path::Path::new(&f)).is_some(),
            "anchor tag should still be refreshed"
        );
        drop(g);
        assert_eq!(fs::read_to_string(&f).unwrap(), "small");
    }

    #[test]
    fn write_file_huge_prior_skips_rollback_without_loading_it() {
        // Regression for issue #694: the prior snapshot must be read with a
        // bounded budget. A sparse file keeps the test cheap while still
        // being far past SNAPSHOT_MAX_BYTES, so any full-file read would
        // materialize megabytes before being discarded.
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};

        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("huge.log");
        let file = fs::File::create(&f).unwrap();
        file.set_len(8 * 1024 * 1024).unwrap();
        drop(file);

        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store.clone());
        let res = tool.execute(serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "small",
        }));
        assert!(res.ok, "{}", res.output);
        assert_eq!(
            store.lock().unwrap().history_len(),
            0,
            "oversized prior must not enter the rollback chain"
        );
        assert_eq!(fs::read_to_string(&f).unwrap(), "small");
    }

    #[test]
    fn preflight_confirms_oversized_prior_overwrite() {
        // Issue #454: overwriting an existing file whose prior cannot be
        // snapshotted must require confirmation BEFORE the write.
        use aish_llm::PreflightResult;
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};

        aish_i18n::set_locale("en-US");
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("big.log");
        fs::write(&f, "x".repeat(SNAPSHOT_MAX_BYTES + 1)).unwrap();

        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store);
        let res = tool.preflight(&serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "small",
        }));
        match res {
            PreflightResult::Confirm { message, .. } => {
                assert!(message.contains("NOT undoable"), "got: {message}");
            }
            other => panic!("expected Confirm, got {:?}", other),
        }
    }

    #[cfg(unix)]
    #[test]
    fn preflight_confirms_unreadable_prior_overwrite() {
        // Issue #454 path 2: existing file that cannot be read (e.g. mode
        // 0o222 — writable but not readable). The snapshot cannot be taken,
        // so the overwrite is not undoable and must be confirmed first.
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};
        use aish_llm::PreflightResult;

        aish_i18n::set_locale("en-US");
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("unreadable.bin");
        fs::write(&f, "secret").unwrap();
        // 0o222: writable, NOT readable.
        fs::set_permissions(&f, fs::Permissions::from_mode(0o222)).unwrap();

        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store);
        let res = tool.preflight(&serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "new",
        }));
        match res {
            PreflightResult::Confirm { message, .. } => {
                assert!(message.contains("NOT undoable"), "got: {message}");
            }
            other => panic!("expected Confirm for unreadable prior, got {:?}", other),
        }

        // Restore so tempdir cleanup can remove the file.
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn preflight_confirms_when_no_snapshot_store() {
        // Issue #454 path 1: no snapshot store injected at all — every
        // overwrite is best-effort (no /undo), so confirm before overwriting.
        use aish_llm::PreflightResult;

        aish_i18n::set_locale("en-US");
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let f = dir.path().join("plain.txt");
        fs::write(&f, "prior").unwrap();

        // WriteFileTool::new() has store = None.
        let tool = WriteFileTool::new();
        let res = tool.preflight(&serde_json::json!({
            "path": f.to_str().unwrap(),
            "content": "next",
        }));
        match res {
            PreflightResult::Confirm { message, .. } => {
                assert!(message.contains("NOT undoable"), "got: {message}");
            }
            other => panic!("expected Confirm without store, got {:?}", other),
        }
    }

    #[test]
    fn preflight_allows_normal_overwrite_and_new_file() {
        use aish_llm::PreflightResult;
        use std::sync::{Arc, Mutex};

        use crate::fs::{SharedSnapshotStore, SnapshotStore};

        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let store: SharedSnapshotStore = Arc::new(Mutex::new(SnapshotStore::new()));
        let tool = WriteFileTool::with_store(store);

        // Existing small file (snapshot possible): allow.
        let small = dir.path().join("small.txt");
        fs::write(&small, "prior").unwrap();
        assert!(matches!(
            tool.preflight(&serde_json::json!({
                "path": small.to_str().unwrap(),
                "content": "next",
            })),
            PreflightResult::Allow
        ));

        // New file: allow.
        let fresh = dir.path().join("fresh.txt");
        assert!(matches!(
            tool.preflight(&serde_json::json!({
                "path": fresh.to_str().unwrap(),
                "content": "next",
            })),
            PreflightResult::Allow
        ));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn test_write_file_preserves_posix_acl_when_tools_available() {
        use std::process::Command;

        aish_i18n::set_locale("en-US");
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let file_path = dir.path().join("acl.conf");
        fs::write(&file_path, "port=8080\n").unwrap();
        // Restrict the base mode and make the directory traversable so the
        // only way uid 65534 can read the file is the ACL entry below.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600)).unwrap();
        let path = file_path.to_str().unwrap();

        let Ok(out) = Command::new("setfacl")
            .args(["-m", "u:65534:r", path])
            .output()
        else {
            eprintln!("skipping: setfacl not installed");
            return;
        };
        if !out.status.success() {
            eprintln!(
                "skipping: setfacl failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }

        if let Some(ok) = crate::fs::test_support::readable_as_uid(&file_path, 65534) {
            assert!(ok, "test setup: ACL should grant uid 65534 read access");
        }

        let tool = WriteFileTool::new();
        let result = tool.execute(serde_json::json!({
            "path": path,
            "content": "port=9090\n"
        }));
        assert!(result.ok, "write failed: {}", result.output);

        let Ok(out) = Command::new("getfacl").args(["-c", "-p", path]).output() else {
            eprintln!("skipping: getfacl not installed");
            return;
        };
        let acl = String::from_utf8_lossy(&out.stdout);
        assert!(
            acl.contains("user:65534:r--") || acl.contains("user:nobody:r--"),
            "write_file did not preserve the access ACL:\n{acl}"
        );
        if let Some(ok) = crate::fs::test_support::readable_as_uid(&file_path, 65534) {
            assert!(
                ok,
                "the preserved ACL should still let uid 65534 read the file"
            );
        }
    }
}
