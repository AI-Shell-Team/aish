use crate::session::LlmSession;

/// Mode notice appended as a dynamic context block while `/readonly` is
/// active. Bash and python_exec are constrained by this prompt (not by
/// static command classification); dedicated write tools are blocked at the
/// session layer.
pub const READ_ONLY_MODE_REMINDER: &str = "**Mode Update:**\n- Read-only mode is ACTIVE for this session (this supersedes earlier mode notices).\n- Do not call write_file, edit_file, undo_edit, skill_install, skill_trust, or any file-mutating tool.\n- Do not create, modify, or delete files or temporary files through bash or python_exec. Use only read/inspection operations.\n- If a write is essential, explain its purpose, exact path, and impact, and let the user leave read-only mode with `/readonly exit` first.";

/// Mode notice appended after leaving `/readonly`, superseding the stale
/// ACTIVE notice still present in append-only history.
pub const WRITABLE_MODE_REMINDER: &str = "**Mode Update:**\n- Read-only mode is INACTIVE for this session (this supersedes earlier mode notices).\n- Normal write rules apply; file-mutating tools remain subject to normal security checks.";

/// How the session treats tool actions that may write or mutate state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WritePolicy {
    /// Writes are allowed without an extra confirmation (trusted/pre-approved).
    /// This is the normal shell mode; `/readonly` switches to `ReadOnly`.
    #[default]
    Allow,
    /// Dedicated file-mutating tools are blocked; bash/python_exec are
    /// constrained by the read-only prompt reminder; offload temp files are
    /// denied.
    ReadOnly,
}

impl WritePolicy {
    /// The more restrictive of two policies.
    pub fn stricter(self, other: Self) -> Self {
        let rank = |policy: Self| match policy {
            Self::Allow => 0,
            Self::ReadOnly => 1,
        };
        if rank(self) >= rank(other) {
            self
        } else {
            other
        }
    }
}

/// Tool execution policy for the current session context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolExecutionPolicy {
    pub write_policy: WritePolicy,
}

impl ToolExecutionPolicy {
    pub fn read_only() -> Self {
        Self {
            write_policy: WritePolicy::ReadOnly,
        }
    }
}

/// Context passed to tools during preflight and execution.
pub struct ToolContext<'a> {
    pub session: &'a LlmSession,
    pub parent: Option<&'a LlmSession>,
    pub policy: ToolExecutionPolicy,
}

impl<'a> ToolContext<'a> {
    pub fn for_session(session: &'a LlmSession) -> Self {
        Self {
            session,
            parent: None,
            policy: session.tool_execution_policy(),
        }
    }

    pub fn with_policy(session: &'a LlmSession, policy: ToolExecutionPolicy) -> Self {
        Self {
            session,
            parent: None,
            policy,
        }
    }
}
