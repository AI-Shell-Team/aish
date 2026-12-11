//! Test-only helpers for process-global environment isolation.
//!
//! `AISH_CONFIG_DIR`, `XDG_CONFIG_HOME` and `HOME` are process-global, so two
//! tests that point them at different temp directories must not run at the
//! same time: one would resolve the other's path, and the other's temp
//! directory may already be gone. Every test in this binary that mutates them
//! takes [`lock`] first.

use std::ffi::OsString;
use std::path::PathBuf;

/// Serializes tests that mutate process-global environment variables.
pub fn lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A temp config tree with the environment pointed at it.
///
/// The aish config directory is `root/config/aish`, matching what
/// `AISH_CONFIG_DIR` names (the loader appends `config.yaml` itself). Every
/// path a test resolves through `ConfigLoader::config_dir` or
/// `MemoryManager::default_path` therefore lands inside the temp tree, never in
/// the developer's real profile.
pub struct ConfigSandbox {
    root: tempfile::TempDir,
    previous: Vec<(&'static str, Option<OsString>)>,
}

impl ConfigSandbox {
    /// Create the tree and point the environment at it. Caller holds [`lock`].
    pub fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let config_dir = root.path().join("config/aish");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        let previous = ["AISH_CONFIG_DIR", "XDG_CONFIG_HOME", "HOME"]
            .into_iter()
            .map(|key| {
                let value = std::env::var_os(key);
                (key, value)
            })
            .collect::<Vec<_>>();
        std::env::set_var("AISH_CONFIG_DIR", &config_dir);
        std::env::set_var("XDG_CONFIG_HOME", root.path().join("config"));
        std::env::set_var("HOME", root.path());
        Self { root, previous }
    }

    /// The directory `AISH_CONFIG_DIR` names.
    pub fn config_dir(&self) -> PathBuf {
        self.root.path().join("config/aish")
    }
}

impl Drop for ConfigSandbox {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}
