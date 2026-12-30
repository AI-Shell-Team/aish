//! The `Tool` the LLM sees for each MCP server.
//!
//! One gateway tool per server exposes `list` / `describe` / `call` (see
//! [`crate::prompt`]) so the server's whole tool catalogue never lands in the
//! system prompt. The tool name encodes the server (`mcp__<server>`), which is
//! how the model routes a call back to the right server.
//!
//! Safety: every `call` goes through the normal aish approval path
//! ([`Tool::preflight_with_context`]). A call is auto-approved only when the
//! user declared the server read-only *and* trusted it, and the server's own
//! annotations do not widen that to a write or network scope; an approval is
//! bound to one exact argument set ([`McpGatewayTool::approval_memory_key`]),
//! so changing any argument forces a new approval.

mod direct;
mod gateway;
mod preflight;
mod render;

#[cfg(test)]
mod tests;

pub use direct::{direct_tool_name, direct_tools, McpDirectTool};
pub use gateway::{gateway_tool_name, gateway_tools, gateway_tools_with, McpGatewayTool};

/// Prefix every gateway tool name carries, so a name identifies its origin.
pub const GATEWAY_TOOL_PREFIX: &str = "mcp__";

/// Hex digits of the full-name hash kept when a minted name overflows.
const NAME_HASH_HEX_LEN: usize = 8;

/// Cap on tool lines returned by `list`.
const LIST_MAX_LINES: usize = 200;

/// Byte cap on the `describe` output (schema included).
const DESCRIBE_MAX_BYTES: usize = 8000;

/// Longest approval-detail summary shown for a `call`.
const CONFIRM_ARGS_SUMMARY_LEN: usize = 300;
