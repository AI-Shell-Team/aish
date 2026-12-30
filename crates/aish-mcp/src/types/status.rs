use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::cancel::CancelListener;

use super::{JsonRpcError, JsonRpcId, McpError, TransportKind};

// Side effects and trust
// ---------------------------------------------------------------------------

/// Side effect scope a call may have.
///
/// Ordering is severity order: `Read` is the only level that can ever be
/// auto-approved; `Unknown` (nothing declared) is treated as the most
/// dangerous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SideEffects {
    /// Read-only; the only level that can be auto-approved.
    Read,
    /// May reach the network.
    Network,
    /// May modify the system (files, processes, external services).
    Write,
    /// Nothing declared; treated as the most dangerous.
    Unknown,
}

impl SideEffects {
    /// Parse a config value (`read`, `network`, `write`, `unknown`, with the
    /// common aliases); `None` when unrecognized.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read" | "read_only" | "readonly" => Some(Self::Read),
            "network" => Some(Self::Network),
            "write" => Some(Self::Write),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Canonical string of the level, used in config files and status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Network => "network",
            Self::Write => "write",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for SideEffects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Trust state recorded per server and per tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustLevel {
    /// Ask before every call (default).
    Ask,
    /// Auto-approve calls that are read-only; everything else still asks.
    Allow,
    /// Refuse calls; the server stays connected for inspection.
    Block,
}

impl TrustLevel {
    /// Parse a config value (`ask`, `allow`, `block`, with the `trusted` and
    /// `deny` aliases); `None` when unrecognized.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "allow" | "trusted" => Some(Self::Allow),
            "block" | "deny" => Some(Self::Block),
            _ => None,
        }
    }

    /// Canonical string of the level, used in config files and status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Allow => "allow",
            Self::Block => "block",
        }
    }
}

impl std::fmt::Display for TrustLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Status snapshot
// ---------------------------------------------------------------------------

/// Connection state of one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStatus {
    /// `enabled: false` or MCP disabled.
    Disabled,
    /// Handshake or `tools/list` in flight.
    Connecting,
    /// Handshake completed.
    Connected {
        protocol_version: String,
        tool_count: usize,
    },
    /// The last attempt failed; `reason` is a redacted technical description.
    Failed { reason: String },
}

impl ServerStatus {
    /// Short display label (`disabled`, `connecting`, `connected`, `failed`).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Connected { .. } => "connected",
            Self::Failed { .. } => "failed",
        }
    }
}

/// One discovered tool, as shown by `/mcp tools <server>`.
#[derive(Debug, Clone)]
pub struct ToolSummary {
    /// Tool name.
    pub name: String,
    /// Description from the server, when it sent one.
    pub description: Option<String>,
    /// Side effects currently reported for the tool.
    pub side_effects: SideEffects,
    /// Parameter names the server marks as required in `inputSchema`.
    ///
    /// Carried so the gateway's system-prompt fragment can show them: a model
    /// that only sees tool names guesses the arguments, and servers with
    /// required parameters answer with a validation error instead of a result.
    pub required: Vec<String>,
}

impl ToolSummary {
    /// Required parameter names from a tool's `inputSchema`.
    pub fn required_from_schema(schema: Option<&serde_json::Value>) -> Vec<String> {
        schema
            .and_then(|schema| schema.get("required"))
            .and_then(|required| required.as_array())
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Everything `/mcp` and `/status` need about one server. Contains no
/// credentials: `endpoint` is redacted and env/header values are never stored.
#[derive(Debug, Clone)]
pub struct ServerSnapshot {
    /// Server name.
    pub name: String,
    /// Transport kind.
    pub transport: TransportKind,
    /// Redacted endpoint label; never a credential.
    pub endpoint: String,
    /// Current connection state.
    pub status: ServerStatus,
    /// Effective trust level.
    pub trust: TrustLevel,
    /// Side effects the user declared for the server.
    pub declared_side_effects: SideEffects,
    /// Discovered tools.
    pub tools: Vec<ToolSummary>,
    /// Whether the server sent `instructions` (the text itself is not shown).
    pub instructions: bool,
}

// ---------------------------------------------------------------------------
// Transport abstraction
// ---------------------------------------------------------------------------

/// Server-initiated traffic a transport surfaces to its owner.
#[derive(Debug)]
pub enum TransportEvent {
    /// Notification (no id).
    Notification {
        method: String,
        params: serde_json::Value,
    },
    /// Server-to-client request that MUST be answered with
    /// [`McpTransport::respond`].
    Request {
        id: JsonRpcId,
        method: String,
        params: serde_json::Value,
    },
    /// The transport is gone. Emitted at most once, after `is_connected()` has
    /// turned false.
    Closed { error: Option<McpError> },
}

/// Transport layer contract: framing, I/O, deadlines and teardown only.
///
/// Protocol concerns (method order, handshake, id correlation of server
/// requests) live in [`crate::client`]; transports forward every non-response
/// frame as a [`TransportEvent`] and never interpret MCP semantics.
pub trait McpTransport: Send + Sync {
    fn kind(&self) -> TransportKind;

    /// Redacted endpoint label for status output (never a credential).
    fn endpoint_label(&self) -> String;

    /// Send a request and await its response.
    ///
    /// The request is bounded by the transport's configured deadline; `cancel`
    /// aborts it early. Returns the JSON-RPC `result`.
    #[allow(clippy::type_complexity)]
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Option<serde_json::Value>,
        cancel: Option<Arc<CancelListener>>,
    ) -> futures::future::BoxFuture<'a, Result<serde_json::Value, McpError>>;

    /// Send a notification (no response expected).
    fn notify<'a>(
        &'a self,
        method: &'a str,
        params: Option<serde_json::Value>,
    ) -> futures::future::BoxFuture<'a, Result<(), McpError>>;

    /// Answer a server-to-client request.
    fn respond<'a>(
        &'a self,
        id: JsonRpcId,
        result: Result<serde_json::Value, JsonRpcError>,
    ) -> futures::future::BoxFuture<'a, Result<(), McpError>>;

    /// Record the negotiated protocol revision; transports that carry it on
    /// later requests (Streamable HTTP) use it, others ignore it.
    fn set_protocol_version(&self, version: String);

    fn is_connected(&self) -> bool;

    /// Close the transport and release its resources (bounded).
    fn close<'a>(&'a self) -> futures::future::BoxFuture<'a, ()>;
}
