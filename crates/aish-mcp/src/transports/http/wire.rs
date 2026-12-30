use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::cancel::CancelListener;
use crate::types::{JsonRpcError, JsonRpcId, JsonRpcResponse, McpError, TransportKind};

// ---------------------------------------------------------------------------
// Payload and header helpers
// ---------------------------------------------------------------------------

pub(super) fn request_payload(id: u64, method: &str, params: Option<Value>) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params.unwrap_or_else(|| json!({})),
    })
    .to_string()
}

pub(super) fn notification_payload(method: &str, params: Option<Value>) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params.unwrap_or_else(|| json!({})),
    })
    .to_string()
}

pub(super) fn response_payload(id: &JsonRpcId, result: Result<Value, JsonRpcError>) -> String {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string(),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }).to_string(),
    }
}

/// `notifications/cancelled` body for a request the client gave up on.
pub(super) fn cancelled_payload(id: JsonRpcId, reason: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": id, "reason": reason },
    })
    .to_string()
}

/// Error handed back by the redirect policy when the hop cap is reached.
#[derive(Debug)]
pub(super) struct TooManyRedirects;

impl std::fmt::Display for TooManyRedirects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many redirects")
    }
}

impl std::error::Error for TooManyRedirects {}

/// True when two URLs share scheme, host and effective port.
///
/// The port comparison uses the scheme default when the URL carries none, so
/// `http://host` and `http://host:80` are one origin.
pub(super) fn same_origin(left: &reqwest::Url, right: &reqwest::Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

/// True when a response frame answers request `expected`.
///
/// This transport only mints numeric ids; a string id can only belong to a
/// response nobody here is waiting for.
pub(super) fn answers(id: &JsonRpcId, expected: u64) -> bool {
    match id {
        JsonRpcId::Number(id) => u64::try_from(*id) == Ok(expected),
        JsonRpcId::String(_) => false,
    }
}

/// Unwrap a response frame into its result, or the JSON-RPC error it carries.
pub(super) fn response_result(server: &str, response: JsonRpcResponse) -> Result<Value, McpError> {
    if let Some(error) = response.error {
        let failure = McpError::json_rpc(server, TransportKind::Http, error.code, error.message);
        return Err(match error.data {
            Some(data) => failure.with_data(data),
            None => failure,
        });
    }
    Ok(response.result.unwrap_or(Value::Null))
}

/// Set one header, replacing any configured entry with the same
/// case-insensitive name. Invalid names/values are dropped rather than
/// poisoning every request they appear in.
pub(super) fn insert_header(headers: &mut reqwest::header::HeaderMap, name: &str, value: &str) {
    let (Ok(name), Ok(value)) = (
        reqwest::header::HeaderName::from_bytes(name.as_bytes()),
        reqwest::header::HeaderValue::from_str(value),
    ) else {
        tracing::debug!(header = name, "ignoring invalid MCP HTTP header");
        return;
    };
    headers.insert(name, value);
}

pub(super) fn is_event_stream(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false)
}

/// A transport failure whose message carries the whole cause chain.
///
/// `reqwest::Error`'s `Display` stops at the request level ("error sending
/// request for url (...)"), while the reason the failure taxonomy keys on
/// ("connection refused", "timed out", "connection reset") only appears in the
/// causes. Flattening the chain keeps that reason classifiable and visible.
#[derive(Debug)]
pub(super) struct ChainedError(String);

impl ChainedError {
    pub(super) fn new(error: &dyn std::error::Error) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        Self(message)
    }
}

impl std::fmt::Display for ChainedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChainedError {}

/// Resolve with the configured deadline once it elapses; never resolves when
/// the server disabled client-side deadlines (`timeout: 0`).
pub(super) async fn wait_for_deadline(deadline: Option<Duration>) -> Duration {
    match deadline {
        Some(limit) => {
            tokio::time::sleep(limit).await;
            limit
        }
        None => std::future::pending().await,
    }
}

/// Resolve as soon as the caller cancels; never resolves without a listener.
pub(super) async fn wait_for_cancel(cancel: Option<Arc<CancelListener>>) {
    match cancel {
        Some(listener) => listener.cancelled().await,
        None => std::future::pending().await,
    }
}
