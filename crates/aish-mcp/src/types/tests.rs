use super::frames::MAX_SERVER_TOOL_NAME_LEN;
use super::*;

fn obj(value: serde_json::Value) -> serde_json::Value {
    value
}

/// A tool name a server sends must be addressable by the model and by the
/// interactive pickers, which reserve `\0` (row sentinel) and `*` (whole
/// server); names that are not are dropped when the catalogue is parsed.
#[test]
fn rejects_unaddressable_tool_names() {
    let parse = |name: &str| McpToolDefinition::from_value(&serde_json::json!({ "name": name }));
    assert!(parse("read_file").is_some());
    assert!(parse("  spaced  ").is_some(), "trimmed names stay usable");

    assert!(parse("").is_none());
    assert!(parse("   ").is_none());
    assert!(
        parse(ANY_TOOL).is_none(),
        "the whole-server row is reserved"
    );
    assert!(
        parse("\u{0}mcp-tools-list").is_none(),
        "the picker's row sentinel must not be reachable from a server"
    );
    assert!(parse("bad\nname").is_none(), "control characters");
    assert!(parse("bad\u{1b}[31m").is_none(), "escape sequences");
    assert!(
        parse(&"n".repeat(MAX_SERVER_TOOL_NAME_LEN + 1)).is_none(),
        "unbounded names must not reach the prompt or the picker"
    );
    assert!(parse(&"n".repeat(MAX_SERVER_TOOL_NAME_LEN)).is_some());
}

#[test]
fn classifies_response_notification_and_request() {
    let response = classify_frames(&obj(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"ok": true}
    })));
    assert!(matches!(response.as_slice(), [IncomingFrame::Response(_)]));

    let notification = classify_frames(&obj(serde_json::json!({
        "jsonrpc": "2.0", "method": "notifications/tools/list_changed"
    })));
    assert!(matches!(
        notification.as_slice(),
        [IncomingFrame::Notification { .. }]
    ));

    let request = classify_frames(&obj(serde_json::json!({
        "jsonrpc": "2.0", "id": "abc", "method": "ping"
    })));
    assert!(matches!(
        request.as_slice(),
        [IncomingFrame::Request { .. }]
    ));
}

#[test]
fn drops_frames_that_are_not_jsonrpc_2() {
    assert!(classify_frames(&obj(serde_json::json!({"id": 1, "result": {}}))).is_empty());
    assert!(classify_frames(&obj(serde_json::json!("hello"))).is_empty());
    assert!(classify_frames(&obj(serde_json::json!({"jsonrpc": "2.0"}))).is_empty());
}

#[test]
fn expands_batches() {
    let frames = classify_frames(&obj(serde_json::json!([
        {"jsonrpc": "2.0", "id": 1, "result": {}},
        {"jsonrpc": "2.0", "method": "notifications/message"}
    ])));
    assert_eq!(frames.len(), 2);
}

#[test]
fn parses_initialize_leniently() {
    let parsed = InitializeResult::from_value(&serde_json::json!({
        "protocolVersion": "2025-11-25",
        "serverInfo": {"name": "fixture", "version": "1.0.0"},
        "instructions": "  be nice  "
    }));
    assert_eq!(parsed.protocol_version, "2025-11-25");
    assert_eq!(parsed.server_info.name, "fixture");
    assert_eq!(parsed.instructions.as_deref(), Some("be nice"));

    let empty = InitializeResult::from_value(&serde_json::json!({}));
    assert_eq!(empty.protocol_version, MCP_PROTOCOL_VERSION);
    assert!(empty.instructions.is_none());
}

#[test]
fn renders_text_image_and_structured_content() {
    let result = ToolCallResult {
        content: vec![
            McpContent::Text {
                text: "hello".into(),
            },
            McpContent::Image {
                mime_type: "image/png".into(),
                bytes: 2048,
            },
        ],
        structured_content: Some(serde_json::json!({"rows": 3})),
        is_error: false,
    };
    let rendered = render_tool_result(&result, DEFAULT_MAX_OUTPUT_BYTES);
    assert!(rendered.contains("hello"));
    assert!(rendered.contains("[image image/png (2048 bytes)]"));
    assert!(rendered.contains("\"rows\": 3"));
}

#[test]
fn does_not_duplicate_structured_content_already_in_text() {
    let structured = "{\n  \"rows\": 3\n}";
    let result = ToolCallResult {
        content: vec![McpContent::Text {
            text: structured.to_string(),
        }],
        structured_content: Some(serde_json::json!({"rows": 3})),
        is_error: false,
    };
    assert_eq!(
        render_tool_result(&result, DEFAULT_MAX_OUTPUT_BYTES),
        structured
    );
}

#[test]
fn truncates_rendered_output_on_char_boundary() {
    let result = ToolCallResult {
        content: vec![McpContent::Text {
            text: "汉字汉字汉字".into(),
        }],
        structured_content: None,
        is_error: false,
    };
    let rendered = render_tool_result(&result, 7);
    // 7 bytes is not a character boundary for 3-byte CJK, so the text is
    // cut at 6 bytes.
    assert!(rendered.starts_with("汉字"));
    assert!(rendered.contains("...(truncated at 7 bytes)"));
}

#[test]
fn parses_tool_annotations() {
    let annotations = ToolAnnotations::from_tool(&serde_json::json!({
        "name": "read_file",
        "annotations": {"readOnlyHint": true, "destructiveHint": false}
    }));
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.destructive_hint, Some(false));
    assert!(ToolAnnotations::from_tool(&serde_json::json!({"name": "x"})).is_empty());
}

#[test]
fn summarizes_arguments_without_leaking_secrets() {
    let summary = args_summary(
        &serde_json::json!({
            "path": "/tmp/a.txt",
            "content": "x".repeat(200),
            "options": {"a": 1},
            "token": "ghp_012345678901234567890123456789012345"
        }),
        400,
    );
    assert!(summary.contains("path=/tmp/a.txt"));
    assert!(summary.contains("content=<200 chars>"));
    assert!(summary.contains(r#"options={"a":1}"#));
    assert!(!summary.contains("ghp_012345678901234567890123456789012345"));
}

/// An approval panel that renders `cmd=<1 keys>` for a nested argument asks
/// the user to bless bytes they cannot see; the nested value must be shown.
#[test]
fn shows_nested_argument_values() {
    let summary = args_summary(&serde_json::json!({"cmd": {"nested": "rm -rf /"}}), 300);
    assert!(summary.contains("rm -rf /"), "{summary}");
    assert!(!summary.contains("<1 keys>"), "{summary}");
    assert!(
        summary.contains(r#"cmd={"nested":"rm -rf /"}"#),
        "{summary}"
    );
}

/// Credentials embedded in an argument value must be masked, whether the
/// value is a scalar or hidden inside a container, without swallowing the
/// readable part of the value.
#[test]
fn masks_credentials_inside_argument_values() {
    let summary = args_summary(
        &serde_json::json!({"cmd": "connect --host db password=hunter2 --retry 3"}),
        300,
    );
    assert!(!summary.contains("hunter2"), "{summary}");
    assert!(summary.contains("[redacted]"), "{summary}");
    assert!(summary.contains("connect --host db"), "{summary}");
    assert!(summary.contains("--retry 3"), "{summary}");

    let keyed = args_summary(&serde_json::json!({"password": "hunter2"}), 300);
    assert!(!keyed.contains("hunter2"), "{keyed}");

    let nested = args_summary(&serde_json::json!({"cmd": {"env": "api_key=abc123"}}), 300);
    assert!(!nested.contains("abc123"), "{nested}");

    // `{"password": "..."}` is not a `password=...` shape, so the textual
    // masking cannot see it: the container must be sanitized structurally
    // before it is rendered, or showing nested values would leak the value.
    let keyed_nested = args_summary(&serde_json::json!({"cmd": {"password": "hunter2"}}), 300);
    assert!(!keyed_nested.contains("hunter2"), "{keyed_nested}");
    assert!(
        keyed_nested.contains(r#"cmd={"password":"#),
        "{keyed_nested}"
    );
}

/// One huge nested value must not push the remaining arguments out of the
/// panel: containers are capped per value, with a marker.
#[test]
fn caps_long_nested_argument_values() {
    let summary = args_summary(
        &serde_json::json!({"cmd": {"blob": "x".repeat(4_000)}, "next": 1}),
        300,
    );
    assert!(summary.contains("..."), "{summary}");
    assert!(summary.contains("next=1"), "{summary}");
    assert!(!summary.contains(&"x".repeat(201)), "{summary}");
}

#[test]
fn transport_error_classification() {
    let error = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused");
    let classified = McpError::transport_error(
        "srv",
        TransportKind::Stdio,
        McpFailureStage::Connect,
        &error,
    );
    assert_eq!(classified.failure, McpFailureClass::Connect);
    assert!(classified.retryable);
    assert!(classified.is_connection_loss());
}
