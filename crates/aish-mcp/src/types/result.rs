/// One block of a `tools/call` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpContent {
    /// A `text` block; its text is fed to the model as-is.
    Text { text: String },
    /// An `image` block: only the mime type and an estimated byte size
    /// survive, since aish tool results are text.
    Image { mime_type: String, bytes: usize },
    /// A `resource` block: its URI and, when sent, its mime type.
    Resource {
        uri: String,
        mime_type: Option<String>,
    },
    /// Any block type this client does not model; only its `type` string is
    /// kept.
    Other { kind: String },
}

/// Parsed `tools/call` result.
#[derive(Debug, Clone, Default)]
pub struct ToolCallResult {
    /// Content blocks, in the order the server sent them.
    pub content: Vec<McpContent>,
    /// `structuredContent`, when the server sent it.
    pub structured_content: Option<serde_json::Value>,
    /// The server reported a tool-level error (`isError: true`).
    pub is_error: bool,
}

impl ToolCallResult {
    /// Parse a `tools/call` result leniently: missing fields become defaults
    /// (no content, not an error).
    pub fn from_value(value: &serde_json::Value) -> Self {
        let content = value
            .get("content")
            .and_then(|v| v.as_array())
            .map(|items| items.iter().filter_map(parse_content_block).collect())
            .unwrap_or_default();
        Self {
            content,
            structured_content: value.get("structuredContent").cloned(),
            is_error: value
                .get("isError")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }
    }
}

fn parse_content_block(value: &serde_json::Value) -> Option<McpContent> {
    let kind = value
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("other");
    match kind {
        "text" => Some(McpContent::Text {
            text: value
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        }),
        "image" => Some(McpContent::Image {
            mime_type: value
                .get("mimeType")
                .and_then(|v| v.as_str())
                .unwrap_or("application/octet-stream")
                .to_string(),
            bytes: value
                .get("data")
                .and_then(|v| v.as_str())
                .map(|data| data.len() * 3 / 4)
                .unwrap_or(0),
        }),
        "resource" => {
            let resource = value.get("resource").unwrap_or(value);
            Some(McpContent::Resource {
                uri: resource
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                mime_type: resource
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .map(|v| v.to_string()),
            })
        }
        other => Some(McpContent::Other {
            kind: other.to_string(),
        }),
    }
}

/// Flatten a `tools/call` result into the text aish feeds to the model.
///
/// Binary and non-text blocks become short placeholders (aish tool results are
/// text); `structuredContent` is appended unless a text block already carries
/// it. The rendering is capped at `max_bytes` on a UTF-8 boundary.
pub fn render_tool_result(result: &ToolCallResult, max_bytes: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut text_seen = String::new();
    for block in &result.content {
        match block {
            McpContent::Text { text } => {
                text_seen.push_str(text);
                parts.push(text.clone());
            }
            McpContent::Image { mime_type, bytes } => {
                parts.push(format!("[image {} ({} bytes)]", mime_type, bytes))
            }
            McpContent::Resource { uri, mime_type } => match mime_type {
                Some(mime) => parts.push(format!("[resource {} ({})]", uri, mime)),
                None => parts.push(format!("[resource {}]", uri)),
            },
            McpContent::Other { kind } => parts.push(format!("[{}]", kind)),
        }
    }
    if let Some(structured) = &result.structured_content {
        let rendered = serde_json::to_string_pretty(structured).unwrap_or_default();
        let trimmed = rendered.trim();
        // Do not duplicate structured content a text block already carries.
        if !trimmed.is_empty() && !text_seen.contains(trimmed) {
            parts.push(trimmed.to_string());
        }
    }
    let joined = parts.join("\n");
    let (mut text, truncated) = truncate_utf8(&joined, max_bytes);
    if truncated {
        text.push_str(&format!("\n...(truncated at {} bytes)", max_bytes));
    }
    text
}

/// Truncate `input` to at most `max_bytes` on a UTF-8 character boundary.
///
/// Returns the truncated text and whether anything was dropped.
pub fn truncate_utf8(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_string(), true)
}

/// Human-readable argument summary for the approval panel.
///
/// Scalars are shown inline when short, nested containers as bounded compact
/// JSON so the user can see the nested values they are approving, and every
/// rendered value is masked for credentials before it can reach a terminal, an
/// audit record or a log.
pub fn args_summary(args: &serde_json::Value, max_len: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let serde_json::Value::Object(map) = args {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for key in keys.iter().take(ARG_SUMMARY_MAX_KEYS) {
            let value = &map[key.as_str()];
            parts.push(format!("{}={}", key, summarize_value(value)));
        }
        if keys.len() > ARG_SUMMARY_MAX_KEYS {
            parts.push(format!("(+{} more)", keys.len() - ARG_SUMMARY_MAX_KEYS));
        }
    } else if !args.is_null() {
        parts.push(summarize_value(args));
    }
    let joined = parts.join(", ");
    // Mask once per value (above) and once on the joined text, where an
    // assignment shape such as `password=hunter2` is recognizable.
    let redacted = crate::redact::sanitize_argument_text(&joined);
    let (text, truncated) = truncate_utf8(&redacted, max_len);
    if truncated {
        format!("{text}...")
    } else {
        text
    }
}

/// Longest scalar string rendered inline; longer ones are shown as a shape.
const ARG_SUMMARY_INLINE_CHARS: usize = 48;

/// Cap on one rendered container value in the approval panel.
///
/// Nested arguments are rendered as compact JSON so their content is visible;
/// this keeps a single large value from pushing the remaining arguments out of
/// the panel.
const ARG_SUMMARY_VALUE_CHARS: usize = 200;

/// Marker appended to a container value cut at [`ARG_SUMMARY_VALUE_CHARS`].
const ARG_SUMMARY_TRUNCATION: &str = "...";

/// Number of arguments rendered before the panel summarizes the rest.
const ARG_SUMMARY_MAX_KEYS: usize = 8;

fn summarize_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => {
            if text.chars().count() <= ARG_SUMMARY_INLINE_CHARS {
                crate::redact::sanitize_argument_text(text)
            } else {
                format!("<{} chars>", text.chars().count())
            }
        }
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => summarize_container(value),
    }
}

/// Render a nested container as compact JSON so the approval panel shows what
/// the model is actually asking to run, bounded and masked for credentials.
///
/// Containers go through [`crate::redact::sanitize_data`] first: it masks
/// values held under secret-looking keys — `{"password": "..."}` is invisible
/// to the textual masking below, which only recognizes `password=...` shapes —
/// and bounds depth, item count and string length. The serialized text then
/// passes the same argument masking as every other rendered value.
fn summarize_container(value: &serde_json::Value) -> String {
    let sanitized = crate::redact::sanitize_data(value);
    // A `Value` always serializes; the fallback only keeps the panel readable.
    let rendered =
        serde_json::to_string(&sanitized).unwrap_or_else(|_| "<unrenderable>".to_string());
    let masked = crate::redact::sanitize_argument_text(&rendered);
    match masked.char_indices().nth(ARG_SUMMARY_VALUE_CHARS) {
        Some((end, _)) => format!("{}{}", &masked[..end], ARG_SUMMARY_TRUNCATION),
        None => masked,
    }
}
