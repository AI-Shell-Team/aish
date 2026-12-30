use std::time::Duration;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

/// Which transport produced a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    /// Child process transport (JSONL over stdin/stdout).
    Stdio,
    /// Streamable HTTP transport.
    Http,
}

impl TransportKind {
    /// Canonical string of the kind (`stdio`/`http`), used in config files
    /// and status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

impl std::fmt::Display for TransportKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure classification, ported from oh-my-pi `mcp/errors.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailureClass {
    /// Transport could not be established.
    Connect,
    /// The request deadline expired.
    Timeout,
    /// The peer closed the stream/process.
    Eof,
    /// The connection was reset.
    Reset,
    /// A response could not be decoded into a valid envelope.
    MalformedResponse,
    /// The server returned a JSON-RPC error object.
    JsonRpc,
    /// Non-2xx HTTP status.
    HttpStatus,
    /// The transport was closed while in use.
    Closed,
    /// Protocol-level violation (unexpected handshake answer, bad version).
    Protocol,
    /// The caller cancelled the request.
    Cancelled,
    /// Anything else.
    Unknown,
}

impl McpFailureClass {
    /// Canonical snake_case string of the class, used in error descriptions.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Timeout => "timeout",
            Self::Eof => "eof",
            Self::Reset => "reset",
            Self::MalformedResponse => "malformed_response",
            Self::JsonRpc => "json_rpc",
            Self::HttpStatus => "http_status",
            Self::Closed => "closed",
            Self::Protocol => "protocol",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

/// Where in the request lifecycle a failure happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpFailureStage {
    /// Establishing the connection.
    Connect,
    /// Writing the request.
    Send,
    /// Reading the response.
    Receive,
    /// Decoding the response.
    Decode,
    /// Protocol-level violation.
    Protocol,
}

impl McpFailureStage {
    /// Canonical string of the stage, used in error descriptions.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Send => "send",
            Self::Receive => "receive",
            Self::Decode => "decode",
            Self::Protocol => "protocol",
        }
    }
}

/// One structured MCP failure.
///
/// Free-text fields are sanitized of credentials before they are stored, so a
/// `McpError` is always safe to display or audit.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct McpError {
    /// Name of the server that failed.
    pub server: String,
    /// Transport the failure happened on.
    pub transport: TransportKind,
    /// Where in the request lifecycle it happened.
    pub stage: McpFailureStage,
    /// Failure classification.
    pub failure: McpFailureClass,
    /// True when a retry may succeed.
    pub retryable: bool,
    /// Technical description, sanitized of credentials.
    pub message: String,
    /// JSON-RPC error code, when the server returned one.
    pub code: Option<i64>,
    /// Structured error data, sanitized of credentials.
    pub data: Option<serde_json::Value>,
}

impl McpError {
    /// Build an error without code or data; the message is sanitized of
    /// credentials.
    pub fn new(
        server: impl Into<String>,
        transport: TransportKind,
        stage: McpFailureStage,
        failure: McpFailureClass,
        retryable: bool,
        message: impl Into<String>,
    ) -> Self {
        Self {
            server: server.into(),
            transport,
            stage,
            failure,
            retryable,
            message: crate::redact::sanitize_diagnostic_text(&message.into()),
            code: None,
            data: None,
        }
    }

    /// Attach a JSON-RPC error code.
    pub fn with_code(mut self, code: i64) -> Self {
        self.code = Some(code);
        self
    }

    /// Attach structured data, sanitized of credentials.
    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(crate::redact::sanitize_data(&data));
        self
    }

    /// The server closed the connection or process unexpectedly.
    pub fn eof(server: &str, transport: TransportKind, message: impl Into<String>) -> Self {
        Self::new(
            server,
            transport,
            McpFailureStage::Receive,
            McpFailureClass::Eof,
            true,
            message,
        )
    }

    /// The request deadline expired.
    pub fn timeout(server: &str, transport: TransportKind, timeout: Duration) -> Self {
        Self::new(
            server,
            transport,
            McpFailureStage::Receive,
            McpFailureClass::Timeout,
            false,
            format!("request timeout after {}ms", timeout.as_millis()),
        )
    }

    /// The caller cancelled the request.
    pub fn cancelled(server: &str, transport: TransportKind) -> Self {
        Self::new(
            server,
            transport,
            McpFailureStage::Receive,
            McpFailureClass::Cancelled,
            false,
            "request cancelled by the caller",
        )
    }

    /// The transport was already closed when the request started.
    pub fn closed(server: &str, transport: TransportKind) -> Self {
        Self::new(
            server,
            transport,
            McpFailureStage::Send,
            McpFailureClass::Closed,
            false,
            "transport is closed",
        )
    }

    /// A JSON-RPC error object returned by the server.
    pub fn json_rpc(
        server: &str,
        transport: TransportKind,
        code: i64,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            server,
            transport,
            McpFailureStage::Protocol,
            McpFailureClass::JsonRpc,
            false,
            format!("MCP error {code}: {}", message.into()),
        )
        .with_code(code)
    }

    /// Wrap an `io`/`reqwest` style error into the taxonomy.
    pub fn transport_error(
        server: &str,
        transport: TransportKind,
        stage: McpFailureStage,
        error: &dyn std::error::Error,
    ) -> Self {
        let message = error.to_string();
        let lower = message.to_ascii_lowercase();
        let failure = if lower.contains("timeout") || lower.contains("timed out") {
            McpFailureClass::Timeout
        } else if lower.contains("connection refused")
            || lower.contains("connectionrefused")
            || lower.contains("dns")
            || lower.contains("failed to connect")
            || lower.contains("transport is closed")
        {
            McpFailureClass::Connect
        } else if lower.contains("connection reset") {
            McpFailureClass::Reset
        } else if lower.contains("broken pipe")
            || lower.contains("unexpected eof")
            || lower.contains("closed")
            || lower.contains("end of file")
        {
            McpFailureClass::Eof
        } else if lower.contains("http ") {
            McpFailureClass::HttpStatus
        } else {
            McpFailureClass::Unknown
        };
        let retryable = matches!(
            failure,
            McpFailureClass::Connect | McpFailureClass::Reset | McpFailureClass::Eof
        );
        Self::new(server, transport, stage, failure, retryable, message)
    }

    /// True when the failure means the connection itself is gone (the manager
    /// marks the server as failed once a call reports this).
    pub fn is_connection_loss(&self) -> bool {
        matches!(
            self.failure,
            McpFailureClass::Connect
                | McpFailureClass::Eof
                | McpFailureClass::Reset
                | McpFailureClass::Closed
        )
    }

    /// One-line technical description for status output and logs.
    pub fn describe(&self) -> String {
        let mut text = format!(
            "{} {}: {}",
            self.stage.as_str(),
            self.failure.as_str(),
            self.message
        );
        if let Some(code) = self.code {
            text.push_str(&format!(" (code {code})"));
        }
        text
    }
}
