pub mod client;
mod control;
pub mod daemon;
pub mod event_map;
pub mod executor;
mod image;
mod message;
pub mod protocol;
pub mod service;
pub mod store;

pub use client::AgentClient;
pub use daemon::{default_db_path, default_socket_path, start_daemon, DaemonHandle, DaemonOptions};
pub use event_map::{approval_request_payload, MappedLlmEvent};
pub use executor::{
    ApprovalRequest, CancelFlag, InteractionRequest, LlmExecutor, TurnContext, TurnExecutor,
    TurnFailure, TurnOutcome, TurnSink,
};
pub use protocol::*;
