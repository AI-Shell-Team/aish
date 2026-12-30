//! C/S remote extensions: SSH-backed remote session access, policy sync,
//! and fleet diagnostics (issues #586, #587, #588).
//!
//! Design constraints:
//! - No resident central server: every remote operation runs `ssh <host> aish
//!   <hidden-subcommand>` on demand; the remote aish binary is located via
//!   `AISH_REMOTE_BIN` (env override) or by probing common install paths.
//! - Local behavior is untouched: all new code paths live behind explicit
//!   subcommands; the single-machine shell/daemon flow never calls into here.

mod agent;
mod audit;
mod diag;
mod dispatch;
mod policy;
mod policy_install;
mod session;
mod ssh;

#[allow(unused_imports)]
pub use agent::{
    agent_action_name, agent_attach, agent_list_sessions, agent_session_kill, agent_session_rename,
    agent_session_replay, resolve_session_id,
};
pub use audit::{agent_audit_events, cmd_audit_pull};
pub use diag::{agent_diagnose, cmd_remote_doctor, diag_list, diag_run, diag_status};
pub(crate) use dispatch::run_remote_command;
pub use policy::{cmd_policy_push, cmd_policy_push_group, cmd_policy_show, cmd_policy_status};
pub use policy_install::{agent_policy_install, agent_policy_show};
#[allow(unused_imports)]
pub use session::{
    cmd_session_attach, cmd_session_kill, cmd_session_list, cmd_session_rename, cmd_session_replay,
    resolve_session,
};
#[allow(unused_imports)]
pub use ssh::{agent_action_from_args, SshChannel};
#[allow(unused_imports)]
pub(crate) use ssh::{
    probe_remote_bin, probe_remote_bin_full, probe_remote_bin_with_override, ssh_json_lines,
    ssh_json_lines_with_password,
};
