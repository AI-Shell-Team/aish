//! Wire types shared by the MCP client layers: JSON-RPC 2.0 frames, MCP
//! protocol payloads, transport failures and the status snapshot rendered by
//! `/mcp`.
//!
//! Protocol revision: [`MCP_PROTOCOL_VERSION`].

mod error;
mod frames;
mod result;
mod status;

#[cfg(test)]
mod tests;

pub use error::{McpError, McpFailureClass, McpFailureStage, TransportKind};
pub use frames::{
    classify_frames, IncomingFrame, InitializeResult, JsonRpcError, JsonRpcId, JsonRpcResponse,
    McpToolDefinition, ServerInfo, ToolAnnotations, ANY_TOOL, DEFAULT_MAX_OUTPUT_BYTES,
    DEFAULT_REQUEST_TIMEOUT_MS, MAX_TOOL_NAME_LEN, MCP_PROTOCOL_VERSION,
};
pub use result::{args_summary, render_tool_result, truncate_utf8, McpContent, ToolCallResult};
pub use status::{
    McpTransport, ServerSnapshot, ServerStatus, SideEffects, ToolSummary, TransportEvent,
    TrustLevel,
};
