// Suppress clippy lints that fire on Rust 1.95 stable but not on older versions.
#![allow(
    clippy::type_complexity,
    clippy::redundant_closure,
    clippy::module_inception,
    clippy::match_like_matches_macro,
    clippy::option_as_ref_deref,
    clippy::field_reassign_with_default,
    clippy::len_zero,
    clippy::borrowed_box,
    clippy::new_without_default,
    clippy::needless_borrow,
    clippy::manual_strip,
    clippy::too_many_arguments
)]

pub mod registry;

/// Internal worker artifacts kept beside the worker's files; directory walks
/// must not treat the conversation log as source code or evidence.
pub(crate) const INTERNAL_FILES: &[&str] = &[".aish-dialog.jsonl", ".aish-worker.log"];

/// Return comma-separated unknown argument names, sorted for stable errors.
pub(crate) fn unknown_argument(args: &serde_json::Value, allowed: &[&str]) -> Option<String> {
    let object = args.as_object()?;
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !allowed.contains(key))
        .collect();
    unknown.sort_unstable();
    (!unknown.is_empty()).then(|| unknown.join(", "))
}

pub mod ask_supervisor;
pub mod build;
pub mod check_command;

pub mod agent_tool {
    mod agent_tool;
    mod prompt;

    pub use self::agent_tool::{AgentTool, SpawnFn};
}

pub mod ask_user {
    mod ask_user;
    mod prompt;

    pub use self::ask_user::*;
}

pub mod bash {
    mod bash;
    mod prompt;
    mod read_only;

    pub use self::bash::*;
    pub use self::read_only::{classify, is_read_only, preflight_enforce, ReadOnlyVerdict};
}

pub mod channel_ask_user {
    mod channel_ask_user;
    mod prompt;

    pub use self::channel_ask_user::*;
}

pub mod channel_bash {
    mod channel_bash;
    mod prompt;

    pub use self::channel_bash::*;
}

pub mod edit_file {
    mod edit_file;
    mod prompt;

    pub use self::edit_file::*;
}

pub mod undo_edit {
    mod prompt;
    mod undo_edit;

    pub use self::undo_edit::UndoEditTool;
}

pub mod fs {
    mod atomic_write;
    mod snapshot_store;
    pub use self::atomic_write::{
        atomic_write, atomic_write_splice, read_window, SourceFingerprint, SpliceError,
        SpliceOutput,
    };
    pub use self::snapshot_store::{
        ApplyError, ApplyOutcome, DriftStatus, FileSnapshot, SharedSnapshotStore, SnapshotOp,
        SnapshotStore, SnapshotTag, StreamingTagHasher, UndoResult,
    };
    pub use crate::edit_file::EditFileTool;
    pub use crate::read_file::{ReadFileTool, SshReadFileTool};
    pub use crate::undo_edit::UndoEditTool;
    pub use crate::write_file::WriteFileTool;

    /// Helpers shared by filesystem tool tests.
    #[cfg(all(test, unix))]
    pub(crate) mod test_support {
        use std::path::Path;
        use std::process::Command;

        /// Run `cat <path>` as `uid`. Returns `None` when the test process is
        /// not privileged enough to switch uids, so callers can skip the
        /// check instead of failing in an unprivileged CI environment.
        pub(crate) fn readable_as_uid(path: &Path, uid: u32) -> Option<bool> {
            // SAFETY: geteuid takes no arguments and has no side effects.
            if unsafe { libc::geteuid() } != 0 {
                return None;
            }
            use std::os::unix::process::CommandExt;
            let out = Command::new("cat")
                .arg(path)
                .uid(uid)
                .gid(uid)
                .output()
                .ok()?;
            Some(out.status.success())
        }
    }
}

pub mod glob_tool {
    mod glob_tool;
    mod prompt;

    pub use self::glob_tool::*;
}

pub mod grep_tool {
    mod grep_tool;
    mod prompt;

    pub use self::grep_tool::*;
}

pub mod host_note {
    mod host_note;
    mod prompt;

    pub use self::host_note::*;
}

pub mod memory_tool {
    mod memory_tool;
    mod prompt;

    pub use self::memory_tool::*;
}

pub mod plan_tool {
    mod enter_plan_mode;
    mod exit_plan_mode;
    mod list_plan_templates;
    mod prompt;

    pub use self::enter_plan_mode::EnterPlanModeTool;
    pub use self::exit_plan_mode::ExitPlanModeTool;
    pub use self::list_plan_templates::ListTemplatesTool;
}

pub mod python {
    mod prompt;
    mod python;

    pub use self::python::*;
}

pub mod read_file {
    mod prompt;
    mod read_file;

    pub use self::read_file::*;
}

pub mod secure_bash {
    mod secure_bash;

    pub use self::secure_bash::*;
}

pub mod skill_tool {
    mod prompt;
    mod skill_tool;

    pub use self::skill_tool::*;
}

pub mod skill_registry {
    mod skill_registry;

    pub use self::skill_registry::*;
}

pub mod web_fetch {
    mod preapproved;
    mod prompt;
    mod utils;
    mod web_fetch;

    pub use self::web_fetch::*;
}
pub mod web_search {
    mod bing;
    mod duckduckgo;
    mod engines;
    mod prompt;
    mod provider;
    mod types;
    mod web_search;
    mod web_search_config;

    pub use self::types::{SearchProviderError, SearchResponse, SearchResult};
    pub use self::web_search::WebSearchTool;
    pub use self::web_search_config::WebSearchConfig;
}

pub mod write_file {
    mod prompt;
    mod write_file;

    pub use self::write_file::*;
}

pub use agent_tool::{AgentTool, SpawnFn};
pub use ask_user::AskUserTool;
pub use channel_ask_user::ChannelAskUserTool;
pub use channel_bash::ChannelBashTool;
pub use fs::{EditFileTool, ReadFileTool, WriteFileTool};
pub use glob_tool::GlobTool;
pub use grep_tool::GrepTool;
pub use host_note::{HostNoteEntry, HostNoteTool};
pub use memory_tool::{MemorySearchResult, MemoryTool, MemoryWiring};
pub use plan_tool::{EnterPlanModeTool, ExitPlanModeTool, ListTemplatesTool};
pub use python::PythonTool;
pub use registry::ToolRegistry;
pub use secure_bash::SecureBashTool;
pub use skill_registry::{SkillInstallTool, SkillSearchTool, SkillTrustTool};
pub use skill_tool::{SkillInfo, SkillSpawnFn, SkillSpawnRequest, SkillTool};
pub use web_fetch::WebFetchTool;
pub use web_search::SearchProviderError;
pub use web_search::SearchResponse;
pub use web_search::SearchResult;
pub use web_search::WebSearchConfig;
pub use web_search::WebSearchTool;
