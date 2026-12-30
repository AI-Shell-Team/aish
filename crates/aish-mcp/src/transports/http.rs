//! MCP Streamable HTTP transport.
//!
//! One JSON-RPC frame per HTTP request: every call is an independent `POST` to
//! the configured endpoint (no long-lived connection is held), the response is
//! either a JSON body or a `text/event-stream` body parsed with
//! [`crate::sse::SseDecoder`], and server-initiated traffic observed on either
//! body is forwarded as a [`TransportEvent`]. Header handling follows the
//! reference implementation
//! (oh-my-pi `packages/coding-agent/src/mcp/transports/http.ts` +
//! `transports/header-policy.ts`):
//!
//! - client-generated headers (`Content-Type`, `Accept`, `Mcp-Session-Id`,
//!   `MCP-Protocol-Version`) win case-insensitively over configured ones;
//! - `MCP-Protocol-Version` is transport-owned: configured copies are stripped
//!   and the header only appears once `initialize` negotiated a revision (the
//!   `initialize` request itself must not carry it);
//! - an `Mcp-Session-Id` seen on any response is echoed on later requests and
//!   on the best-effort session `DELETE` issued by `close()`.
//!
//! Deliberate simplification: this transport does NOT open the optional
//! background `GET` SSE listener of the Streamable HTTP spec. Server-initiated
//! notifications and requests are therefore only observed while a POST
//! response body is being drained (a request's SSE stream, or the reply to a
//! notification); a server that speaks exclusively over the standalone GET
//! stream looks silent to this client.

use std::time::Duration;

mod transport;
mod wire;

#[cfg(test)]
mod tests;

pub use transport::create_http_transport;

/// Redirect hops followed for the endpoint.
const MAX_REDIRECTS: usize = 5;
/// Cap on the best-effort session `DELETE` issued by `close()` when the server
/// sets no client-side deadline.
const CLOSE_DELETE_TIMEOUT: Duration = Duration::from_secs(2);
/// Cap on one response body. A JSON body is buffered whole and an SSE body is
/// read until it carries the answer, so a server that streams forever must fail
/// the request instead of growing the buffer until memory runs out.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Cap on the best-effort `notifications/cancelled` POST: it must never delay
/// the cancellation the caller is waiting for.
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);
const SESSION_ID_HEADER: &str = "Mcp-Session-Id";
const PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
