//! One place that decides which tools exist, for every process that needs them.
//!
//! The shell, the supervisor daemon and the supervisor's verification turn all
//! need tools, and before this module each built its own list. The daemon built
//! its list from a freshly constructed `LlmSession`, which holds no tools at
//! all, so daemon-mode workers ran with an empty tool set and could only talk.
//! A single builder removes that class of bug: a profile names *what the caller
//! is*, and the tool set follows from it.
//!
//! Profiles differ by what the caller is allowed to do, never by convenience:
//!
//! - [`ToolProfile::Shell`] is the interactive session: everything, including
//!   the tools that prompt the person on the terminal.
//! - [`ToolProfile::Worker`] is a supervisor worker. It keeps the file and
//!   shell tools but drops the ones that need a foreground terminal
//!   (`ask_user`, plan mode), because a worker runs on a background thread
//!   where a blocking question box cannot be answered. Its question tool
//!   (`ask_supervisor`) is added per turn by the executor that owns the ticket's
//!   answer slot.
//! - [`ToolProfile::Check`] is the verification turn. It may only look, plus
//!   rerun recognized tests and read-only git checks through `run_check`.

use std::path::PathBuf;
use std::sync::Arc;

use aish_config::ConfigModel;
use aish_llm::Tool;

use crate::bash::{BashTool, PolicySlot, PtySlot, VaultSlot};
use crate::fs::SharedSnapshotStore;
use crate::web_search::WebSearchConfig;

/// What the caller of [`build_tools`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProfile {
    /// The interactive shell session.
    Shell,
    /// A supervisor worker: a background turn working on a ticket.
    Worker,
    /// A supervisor check: a read-only verification turn with a narrow test/git
    /// runner.
    Check,
}

/// Handles the tools share with the rest of their process.
///
/// A worker has no interactive PTY, no secret vault and no terminal on which to
/// prompt a person, so those stay empty for it. The shell fills every field; a
/// supervisor worker (daemon or `--exec` child) fills the policy slot, because
/// it must still refuse what the person's policy forbids, and the memory slot,
/// because a ticket must be able to record and recall the same `MEMORY.md` the
/// interactive session uses.
#[derive(Default, Clone)]
pub struct ToolSlots {
    /// The interactive PTY a shell command runs in.
    pub pty: Option<PtySlot>,
    /// Live security policy.
    pub policy: Option<PolicySlot>,
    /// Secret vault, for redaction.
    pub vault: Option<VaultSlot>,
    /// Snapshot store backing undo for file edits.
    pub snapshots: Option<SharedSnapshotStore>,
    /// The terminal question box, used by [`ToolProfile::Shell`] only.
    pub ask_user: Option<crate::ask_user::AskUserRuntime>,
    /// The interactive session's cancellation token, so a shell command
    /// already running stops when the person interrupts.
    pub cancel: Option<Arc<aish_llm::CancellationToken>>,
    /// Long-term memory wiring for [`ToolProfile::Worker`].
    ///
    /// A worker's memory is the same `MEMORY.md` the interactive session
    /// uses, but the worker cannot prompt on a terminal, so the shell
    /// registers the tool itself and leaves this empty (registering here too
    /// would replace the shell's instance with a second, redundant one).
    /// Workers receive [`crate::memory_tool::MemoryTool::wire`], which does the
    /// secret redaction inside the callbacks.
    pub memory: Option<crate::memory_tool::MemoryWiring>,
    /// Per-session working directory for a shared-process executor. The
    /// interactive shell leaves this `None` so tools keep using its process cwd.
    pub working_dir: Option<PathBuf>,
}

impl ToolSlots {
    /// The shell's slots: everything wired to live shell state.
    #[allow(clippy::too_many_arguments)]
    pub fn interactive(
        pty: PtySlot,
        policy: PolicySlot,
        vault: VaultSlot,
        snapshots: SharedSnapshotStore,
        ask_user: crate::ask_user::AskUserRuntime,
        cancel: Arc<aish_llm::CancellationToken>,
    ) -> Self {
        Self {
            pty: Some(pty),
            policy: Some(policy),
            vault: Some(vault),
            snapshots: Some(snapshots),
            ask_user: Some(ask_user),
            cancel: Some(cancel),
            // The shell registers its memory tool directly from live shell
            // state; `build_tools` must not add a second one.
            memory: None,
            working_dir: None,
        }
    }

    fn snapshots_or_default(&self) -> SharedSnapshotStore {
        match &self.snapshots {
            Some(store) => Arc::clone(store),
            None => Arc::new(std::sync::Mutex::new(crate::fs::SnapshotStore::new())),
        }
    }
}

/// Build the tool set for `profile`.
///
/// Order is not significant: every caller registers into a registry keyed by
/// name, and a later entry replaces an earlier one of the same name.
pub fn build_tools(
    config: &ConfigModel,
    slots: &ToolSlots,
    profile: ToolProfile,
) -> Vec<Box<dyn Tool>> {
    if profile == ToolProfile::Check {
        // Read-only filesystem tools plus a narrow test/git command runner: a
        // checker that could edit files would repair the gap it was sent to
        // find, but it must be able to re-run the reported test command.
        let working_dir = slots.working_dir.clone();
        return vec![
            Box::new(crate::fs::ReadFileTool::new().with_working_dir(working_dir.clone())),
            Box::new(crate::glob_tool::GlobTool::new().with_working_dir(working_dir.clone())),
            Box::new(crate::grep_tool::GrepTool::new().with_working_dir(working_dir.clone())),
            Box::new(crate::check_command::CheckCommandTool::new()),
        ];
    }

    let mut tools: Vec<Box<dyn Tool>> = Vec::new();
    let working_dir = slots.working_dir.clone();

    let mut bash = BashTool::new();
    bash.set_working_dir(working_dir.clone());
    if let Some(cancel) = &slots.cancel {
        bash.set_cancellation_token(Arc::clone(cancel));
    }
    if let Some(pty) = &slots.pty {
        bash.set_pty_slot(Arc::clone(pty));
    }
    if let Some(policy) = &slots.policy {
        bash.set_policy_slot(Arc::clone(policy));
    }
    if let Some(vault) = &slots.vault {
        bash.set_secret_vault(Arc::clone(vault));
    }
    if let Some(offload) = &config.bash_output_offload {
        bash.set_offload_base_dir(offload.base_dir.clone());
    }
    tools.push(Box::new(bash));

    let snapshots = slots.snapshots_or_default();
    tools.push(Box::new(
        crate::fs::ReadFileTool::with_store(Arc::clone(&snapshots))
            .with_working_dir(working_dir.clone()),
    ));
    tools.push(Box::new(
        crate::fs::WriteFileTool::with_store(Arc::clone(&snapshots))
            .with_working_dir(working_dir.clone()),
    ));
    tools.push(Box::new(
        crate::fs::EditFileTool::with_store(Arc::clone(&snapshots))
            .with_working_dir(working_dir.clone()),
    ));
    tools.push(Box::new(
        crate::fs::UndoEditTool::new(snapshots).with_working_dir(working_dir.clone()),
    ));

    // A worker has no terminal: the gated form turns every program into a
    // question the approval ladder can put in front of a person. The shell
    // keeps the un-gated tool, where the person typing is the confirmation.
    if profile == ToolProfile::Worker {
        tools.push(Box::new(
            crate::python::PythonTool::gated().with_working_dir(working_dir.clone()),
        ));
    } else {
        tools.push(Box::new(
            crate::python::PythonTool::new().with_working_dir(working_dir.clone()),
        ));
    }
    tools.push(Box::new(
        crate::glob_tool::GlobTool::new().with_working_dir(working_dir.clone()),
    ));
    tools.push(Box::new(
        crate::grep_tool::GrepTool::new().with_working_dir(working_dir.clone()),
    ));
    tools.push(Box::new(crate::web_fetch::WebFetchTool::new(
        &config.api_base,
        &config.api_key,
        &config.model,
        Some(config.temperature),
        config.max_tokens,
    )));
    tools.push(Box::new(crate::web_search::WebSearchTool::from_config(
        &WebSearchConfig::from_env(),
    )));

    if profile == ToolProfile::Shell {
        match &slots.ask_user {
            Some(runtime) => tools.push(Box::new(crate::ask_user::AskUserTool::with_runtime(
                Arc::clone(runtime),
            ))),
            None => tools.push(Box::new(crate::ask_user::AskUserTool::new())),
        }
        tools.push(Box::new(crate::plan_tool::EnterPlanModeTool::new()));
        tools.push(Box::new(crate::plan_tool::ExitPlanModeTool::new()));
    } else if let Some(runtime) = &slots.ask_user {
        tools.push(Box::new(crate::ask_user::AskUserTool::with_runtime(
            Arc::clone(runtime),
        )));
    }

    // Workers share the shell's `MEMORY.md` (both resolve it through
    // `AISH_CONFIG_DIR`), so a fact remembered in one path is visible to the
    // other. The shell profile stays out of this branch: it registers the tool
    // from live shell state and a second registration would overwrite it.
    if profile == ToolProfile::Worker {
        if let Some(wiring) = &slots.memory {
            tools.push(Box::new(crate::memory_tool::MemoryTool::wire(
                wiring.clone(),
            )));
        }
    }

    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ConfigModel {
        ConfigModel::default()
    }

    fn names(tools: &[Box<dyn Tool>]) -> Vec<String> {
        tools.iter().map(|tool| tool.name().to_string()).collect()
    }

    #[test]
    fn shell_profile_has_every_tool_the_interactive_session_uses() {
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Shell);
        let names = names(&tools);
        for expected in [
            "bash",
            "read_file",
            "write_file",
            "edit_file",
            "undo_edit",
            "python_exec",
            "glob",
            "grep",
            "WebFetch",
            "WebSearch",
            "ask_user",
            "enter_plan_mode",
            "exit_plan_mode",
        ] {
            assert!(names.iter().any(|name| name == expected), "{expected}");
        }
    }

    #[test]
    fn worker_profile_can_edit_files_and_shell_out() {
        // The daemon-mode regression: a worker with no tools could only talk.
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Worker);
        let names = names(&tools);
        for expected in ["bash", "read_file", "write_file", "edit_file", "grep"] {
            assert!(names.iter().any(|name| name == expected), "{expected}");
        }
    }

    #[test]
    fn a_worker_must_confirm_python_but_the_shell_does_not() {
        use aish_llm::PreflightResult;
        let preflight = |profile| {
            let tools = build_tools(&config(), &ToolSlots::default(), profile);
            tools
                .iter()
                .find(|tool| tool.name() == "python_exec")
                .expect("python is registered")
                .preflight(&serde_json::json!({ "code": "open('x','w')" }))
        };
        let program = "open('x','w')";
        let confirm = preflight(ToolProfile::Worker);
        match &confirm {
            PreflightResult::Confirm { security, .. } => {
                let security = security.as_ref().expect("the card carries the decision");
                assert_eq!(
                    security.target.as_deref(),
                    Some(program),
                    "the card names the program it is asking about"
                );
                assert_eq!(
                    security
                        .decision
                        .as_ref()
                        .expect("the preflight carries a security decision")
                        .level,
                    aish_security::RiskLevel::High,
                    "worker python is high risk and requires a person"
                );
            }
            other => panic!("worker python must ask: {other:?}"),
        }
        assert_eq!(
            preflight(ToolProfile::Shell),
            PreflightResult::Allow,
            "the interactive shell keeps its behaviour"
        );
    }

    #[test]
    fn worker_profile_drops_tools_that_need_a_foreground_terminal() {
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Worker);
        let names = names(&tools);
        for absent in ["ask_user", "enter_plan_mode", "exit_plan_mode"] {
            assert!(!names.iter().any(|name| name == absent), "{absent}");
        }
    }

    #[test]
    fn check_profile_is_read_only_plus_narrow_check_runner() {
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Check);
        let mut names = names(&tools);
        names.sort();
        assert_eq!(names, vec!["glob", "grep", "read_file", "run_check"]);
    }

    #[test]
    fn worker_profile_without_snapshots_still_has_an_undo_store() {
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Worker);
        assert!(names(&tools).iter().any(|name| name == "undo_edit"));
    }

    fn slots_with_memory() -> ToolSlots {
        ToolSlots {
            memory: Some(crate::memory_tool::MemoryWiring::default()),
            ..ToolSlots::default()
        }
    }

    #[test]
    fn worker_profile_gets_the_memory_tool_when_wired() {
        let tools = build_tools(&config(), &slots_with_memory(), ToolProfile::Worker);
        assert!(names(&tools).iter().any(|name| name == "memory"));
    }

    #[test]
    fn worker_profile_without_memory_wiring_has_no_memory_tool() {
        let tools = build_tools(&config(), &ToolSlots::default(), ToolProfile::Worker);
        assert!(!names(&tools).iter().any(|name| name == "memory"));
    }

    #[test]
    fn shell_profile_never_gets_the_memory_tool_from_the_builder() {
        // The shell registers its own instance from live shell state; a second
        // registration would replace it.
        let tools = build_tools(&config(), &slots_with_memory(), ToolProfile::Shell);
        assert!(!names(&tools).iter().any(|name| name == "memory"));
    }

    #[test]
    fn check_profile_never_gets_the_memory_tool() {
        let tools = build_tools(&config(), &slots_with_memory(), ToolProfile::Check);
        assert!(!names(&tools).iter().any(|name| name == "memory"));
    }
}
