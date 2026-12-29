use crate::session::LlmSession;

/// How the session treats tool actions that may write or mutate state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WritePolicy {
    /// Writes are allowed without an extra confirmation (trusted/pre-approved).
    /// This is the normal shell mode; `/readonly` switches to `ReadOnly`.
    #[default]
    Allow,
    /// Read-only commands run freely; write commands and implicit temp writes
    /// require explicit user confirmation.
    Confirm,
    /// Only read-only actions are allowed; writes and temp files are blocked.
    ReadOnly,
}

impl WritePolicy {
    /// The more restrictive of two policies.
    pub fn stricter(self, other: Self) -> Self {
        let rank = |policy: Self| match policy {
            Self::Allow => 0,
            Self::Confirm => 1,
            Self::ReadOnly => 2,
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
