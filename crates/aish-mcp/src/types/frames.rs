use serde::{Deserialize, Serialize};

/// Latest MCP protocol revision this client negotiates.
pub const MCP_PROTOCOL_VERSION: &str = "2025-11-25";

/// Default per-request deadline when the config does not set one.
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// Default cap on the bytes one MCP tool call may return before truncation.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Longest tool name strict providers accept (`^[a-zA-Z0-9_-]{1,64}$`).
pub const MAX_TOOL_NAME_LEN: usize = 64;

// ---------------------------------------------------------------------------
// JSON-RPC 2.0
// ---------------------------------------------------------------------------

/// JSON-RPC request id. Number ids are what this client sends; string ids are
/// accepted because some servers mint their own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    /// Integer id (`id: 1`), what this client sends.
    Number(i64),
    /// String id, accepted because some servers mint their own.
    String(String),
}

impl std::fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(value) => write!(f, "{value}"),
            Self::String(value) => write!(f, "{value}"),
        }
    }
}

/// JSON-RPC error object as carried by a response frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    /// JSON-RPC error code.
    pub code: i64,
    /// Error message from the server.
    pub message: String,
    /// Optional structured error data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// JSON-RPC response frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// Wire value of the `jsonrpc` field (`"2.0"`).
    #[serde(default)]
    pub jsonrpc: String,
    /// Request id this frame answers.
    pub id: JsonRpcId,
    /// Successful result, when the call did not fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    /// Error object, when the call failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// One classified inbound frame.
#[derive(Debug, Clone)]
pub enum IncomingFrame {
    /// Response to one of our requests (correlate by `id`).
    Response(JsonRpcResponse),
    /// Server-initiated notification (no id).
    Notification {
        method: String,
        params: serde_json::Value,
    },
    /// Server-to-client request, which MUST be answered.
    Request {
        id: JsonRpcId,
        method: String,
        params: serde_json::Value,
    },
}

/// Classify one decoded JSON value into zero or more inbound frames.
///
/// JSON-RPC batches (arrays) are expanded member by member; frames that do not
/// match any JSON-RPC 2.0 shape are dropped, so one malformed message cannot
/// kill an otherwise healthy connection.
pub fn classify_frames(value: &serde_json::Value) -> Vec<IncomingFrame> {
    match value {
        serde_json::Value::Array(items) => items.iter().flat_map(classify_frames).collect(),
        serde_json::Value::Object(map) => {
            if map.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
                return Vec::new();
            }
            let method = map.get("method").and_then(|v| v.as_str());
            let id = map.get("id").and_then(parse_id);
            match (method, id) {
                (Some(method), Some(id)) => vec![IncomingFrame::Request {
                    id,
                    method: method.to_string(),
                    params: map
                        .get("params")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                }],
                (Some(method), None) => vec![IncomingFrame::Notification {
                    method: method.to_string(),
                    params: map
                        .get("params")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                }],
                (None, Some(id)) => {
                    let response = JsonRpcResponse {
                        jsonrpc: "2.0".to_string(),
                        id,
                        result: map.get("result").cloned(),
                        error: map.get("error").and_then(parse_error),
                    };
                    vec![IncomingFrame::Response(response)]
                }
                (None, None) => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

fn parse_id(value: &serde_json::Value) -> Option<JsonRpcId> {
    match value {
        serde_json::Value::Number(number) => number.as_i64().map(JsonRpcId::Number),
        serde_json::Value::String(text) => Some(JsonRpcId::String(text.clone())),
        _ => None,
    }
}

fn parse_error(value: &serde_json::Value) -> Option<JsonRpcError> {
    serde_json::from_value(value.clone()).ok()
}

// ---------------------------------------------------------------------------
// MCP protocol payloads
// ---------------------------------------------------------------------------

/// `serverInfo` from the `initialize` result.
#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    /// Server name.
    pub name: String,
    /// Server version.
    pub version: String,
}

/// Parsed `initialize` result.
#[derive(Debug, Clone)]
pub struct InitializeResult {
    /// Protocol revision the server negotiated.
    pub protocol_version: String,
    /// Raw `capabilities` object of the server.
    pub capabilities: serde_json::Value,
    /// `serverInfo` as reported by the server.
    pub server_info: ServerInfo,
    /// Server instructions, when it sent any.
    pub instructions: Option<String>,
}

impl InitializeResult {
    /// Parse leniently: a server that omits optional fields is still usable.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let server_info = value.get("serverInfo");
        Self {
            protocol_version: value
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(MCP_PROTOCOL_VERSION)
                .to_string(),
            capabilities: value
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
            server_info: ServerInfo {
                name: server_info
                    .and_then(|v| v.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                version: server_info
                    .and_then(|v| v.get("version"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            instructions: value
                .get("instructions")
                .and_then(|v| v.as_str())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
        }
    }
}

/// Tool behavior hints reported by the server (MCP `annotations`).
///
/// Every hint is optional: most real servers send none, in which case the
/// caller falls back to the side effects the user declared in the config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolAnnotations {
    /// `readOnlyHint`: the tool only reads.
    pub read_only_hint: Option<bool>,
    /// `destructiveHint`: the tool can destroy data.
    pub destructive_hint: Option<bool>,
    /// `idempotentHint`: repeating the call has the same effect.
    pub idempotent_hint: Option<bool>,
    /// `openWorldHint`: the tool can affect the outside world.
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    /// Parse the `annotations` object of a `tools/list` entry.
    pub fn from_tool(value: &serde_json::Value) -> Self {
        let annotations = value.get("annotations");
        let hint = |key: &str| {
            annotations
                .and_then(|v| v.get(key))
                .and_then(|v| v.as_bool())
        };
        Self {
            read_only_hint: hint("readOnlyHint"),
            destructive_hint: hint("destructiveHint"),
            idempotent_hint: hint("idempotentHint"),
            open_world_hint: hint("openWorldHint"),
        }
    }

    /// True when the server sent no hint at all.
    pub fn is_empty(&self) -> bool {
        self.read_only_hint.is_none()
            && self.destructive_hint.is_none()
            && self.idempotent_hint.is_none()
            && self.open_world_hint.is_none()
    }
}

/// One `tools/list` entry.
#[derive(Debug, Clone)]
pub struct McpToolDefinition {
    /// Tool name, kept only when it can be used as an identifier.
    pub name: String,
    /// Description from the server, trimmed; `None` when it sent none.
    pub description: Option<String>,
    /// Raw `inputSchema` of the tool.
    pub input_schema: Option<serde_json::Value>,
    /// Behavior hints the server reported.
    pub annotations: ToolAnnotations,
}

impl McpToolDefinition {
    /// Parse one `tools/list` entry; `None` when the name is missing or
    /// cannot be used as an identifier.
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        let name = value.get("name").and_then(|v| v.as_str())?.to_string();
        if !is_usable_tool_name(&name) {
            return None;
        }
        Some(Self {
            name,
            description: value
                .get("description")
                .and_then(|v| v.as_str())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            input_schema: value.get("inputSchema").cloned(),
            annotations: ToolAnnotations::from_tool(value),
        })
    }
}

/// Tool name that means "the whole server" in the trust picker and in
/// `/mcp trust <server> * <level>`.
///
/// Exported so the shell and the config layer share one spelling, and rejected
/// as a real tool name when a catalogue is parsed, so a server cannot collide
/// with it.
pub const ANY_TOOL: &str = "*";

/// Longest tool name accepted from a server.
///
/// Much larger than [`MAX_TOOL_NAME_LEN`] (which caps the names aish mints) so
/// a long-but-legitimate name still works, while a megabyte-long one cannot
/// bloat the prompt or the picker.
pub(super) const MAX_SERVER_TOOL_NAME_LEN: usize = 128;

/// True when a server-supplied tool name can be used as an identifier.
///
/// Rejected names are dropped when the catalogue is parsed: a name carrying
/// control characters (including the picker's own `\0` row sentinel) or equal
/// to the picker's `*` row would be ambiguous in the interactive menu, and the
/// model could not address it reliably either.
fn is_usable_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == ANY_TOOL {
        return false;
    }
    if trimmed.chars().count() > MAX_SERVER_TOOL_NAME_LEN {
        return false;
    }
    !trimmed.chars().any(char::is_control)
}
