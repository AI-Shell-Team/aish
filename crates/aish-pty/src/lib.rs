// Suppress clippy lints that fire on Rust 1.95 stable but not on older versions.
#![allow(
    clippy::type_complexity,
    clippy::redundant_closure,
    clippy::match_like_matches_macro,
    clippy::option_as_ref_deref,
    clippy::field_reassign_with_default,
    clippy::len_zero,
    clippy::borrowed_box,
    clippy::new_without_default,
    clippy::needless_borrow,
    clippy::manual_strip,
    clippy::too_many_arguments,
    clippy::manual_pattern_char_comparison
)]

pub mod backend;
pub mod command_state;
pub mod control;
pub mod ctrl_o;
pub mod daemon;
pub mod daemon_protocol;
pub mod executor;
pub mod exit_code;
pub mod fd_util;
pub mod nl_detect;
pub mod offload;
pub mod output_buffer;
pub mod persistent;
pub mod readline_tab;
pub mod resource;
pub mod scrollback;
pub mod session_interceptor;
pub mod session_recording;
pub mod term_stream;
pub mod types;

/// Result returned by the SSH secret-check closure.
pub struct SshSecretCheckResult {
    /// Formatted warning message (title + detected secrets).
    pub warning: String,
    /// Detected secret matches for vault redaction.
    pub detected_secrets: Vec<aish_security::secret::SecretMatch>,
}

pub use backend::{AttachedBackend, OwnedBackend, PtyBackend, PtyEvent};
pub use command_state::CommandState;
pub use control::{
    decode_control_chunk, encode_control_event, BackendControlEvent, CompletionCandidate,
    CompletionResponse,
};
pub use daemon::{
    check_daemon_alive, discover_sessions, kill_session, pty_session_dir, pty_socket_dir,
    rename_session, run_pty_daemon_shell, DaemonSessionInfo,
};
pub use daemon_protocol::{
    try_decode_frame, AttachAck, AttachRequest, DaemonError as PtyDaemonError, ExitNotice, Frame,
    FrameDecodeError, FrameReader, ResizeRequest, ScrollbackEnd, SessionInfo, MAX_FRAME_PAYLOAD,
    PROTOCOL_VERSION,
};
pub use executor::PtyExecutor;
pub use offload::{
    truncate_utf8_safe, BashOffloadResult, BashOffloadSettings, BashOutputOffload, OffloadResult,
    OffloadState, OffloadWriteRequest, PtyOutputOffload,
};
pub use output_buffer::OutputBuffer;
pub use persistent::{is_interactive_command, pty_exec_active, shell_quote_escape, PersistentPty};
pub use readline_tab::{should_complete_path_locally, ReadlineTabResult};
pub use resource::{
    descendant_pids, kill_process_tree, sample_groups, sample_sessions_with_cpu, GroupResources,
    SessionResourceSample,
};
pub use scrollback::{ScrollbackBuffer, DEFAULT_SCROLLBACK_SIZE, SCROLLBACK_CHUNK_SIZE};
pub use session_interceptor::{
    pop_last_utf8_char, AiCallback, AiEvent, AiQuery, AiResponse, AskUserAnswer, AskUserChannel,
    AskUserOption, AskUserRequest, BashExecResult, FollowupCallback, InterceptorState,
    RemoteExecFn, SessionInterceptor, StatusCallback, StdinAction,
};
pub use types::CancelToken;
pub use types::{CommandSource, CommandSubmission, PtyCommandResult, StreamName};
