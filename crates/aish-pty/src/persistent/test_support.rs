use crate::persistent::remote::{RemoteContextSnapshot, ShellKind, SshCommandInfo};

pub(super) fn make_simple_info(host: &str) -> SshCommandInfo {
    SshCommandInfo {
        user: None,
        host: host.to_string(),
        jump_chain: vec![],
        dest_raw: host.to_string(),
    }
}

pub(super) fn make_minimal_snapshot() -> RemoteContextSnapshot {
    RemoteContextSnapshot::minimal(ShellKind::Bash)
}
