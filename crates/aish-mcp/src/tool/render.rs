use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use serde_json::{json, Value};

use aish_llm::ToolResult;

use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::manager::McpRuntime;
use crate::trust;
use crate::types::{
    render_tool_result, truncate_utf8, McpError, McpFailureClass, McpToolDefinition, ToolCallResult,
};

use super::{DESCRIBE_MAX_BYTES, LIST_MAX_LINES};

/// `list`: refresh and render the server's tool catalogue, one line per tool.
pub(super) async fn run_list(
    runtime: &dyn McpRuntime,
    settings: &ServerSettings,
    cancel: Option<Arc<CancelListener>>,
) -> ToolResult {
    let tools = match await_or_cancel(
        &cancel,
        runtime.refresh_tools(&settings.name, cancel.clone()),
        &settings.name,
        None,
    )
    .await
    {
        Ok(Ok(tools)) => tools,
        Ok(Err(error)) => return error_result(&settings.name, None, error, "list"),
        Err(cancelled) => return cancelled,
    };

    if tools.is_empty() {
        return ToolResult {
            ok: true,
            output: "No tools are available from this MCP server.".to_string(),
            meta: Some(json!({"command_status": "ok", "mcp_server": settings.name})),
        };
    }

    let mut lines: Vec<String> = Vec::new();
    for tool in tools.iter().take(LIST_MAX_LINES) {
        let side_effects = trust::combine_side_effects(
            settings.side_effects,
            trust::reported_side_effects(&tool.annotations),
        );
        lines.push(format!(
            "- {}: {} ({})",
            tool.name,
            first_line(tool.description.as_deref()),
            side_effects.as_str()
        ));
    }
    if tools.len() > LIST_MAX_LINES {
        lines.push(format!(
            "...and {} more tools",
            tools.len() - LIST_MAX_LINES
        ));
    }

    ToolResult {
        ok: true,
        output: lines.join("\n"),
        meta: Some(json!({"command_status": "ok", "mcp_server": settings.name})),
    }
}

/// `describe`: refresh and render one tool's name, scope, description and input
/// schema.
pub(super) async fn run_describe(
    runtime: &dyn McpRuntime,
    settings: &ServerSettings,
    args: &Value,
    cancel: Option<Arc<CancelListener>>,
) -> ToolResult {
    let Some(tool) = args
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tool| !tool.is_empty())
    else {
        return ToolResult::error(aish_i18n::t("shell.mcp.tool_required"));
    };
    let tool = tool.to_string();

    let tools = match await_or_cancel(
        &cancel,
        runtime.refresh_tools(&settings.name, cancel.clone()),
        &settings.name,
        Some(&tool),
    )
    .await
    {
        Ok(Ok(tools)) => tools,
        Ok(Err(error)) => return error_result(&settings.name, Some(&tool), error, "describe"),
        Err(cancelled) => return cancelled,
    };

    let Some(definition) = tools.iter().find(|candidate| candidate.name == tool) else {
        return ToolResult::error(format!(
            "MCP tool \"{tool}\" was not found on server \"{}\". Available tools: {}",
            settings.name,
            tool_names(&tools)
        ));
    };

    let side_effects = trust::combine_side_effects(
        settings.side_effects,
        trust::reported_side_effects(&definition.annotations),
    );
    let schema = definition
        .input_schema
        .as_ref()
        .map(|schema| serde_json::to_string_pretty(schema).unwrap_or_else(|_| "{}".to_string()))
        .unwrap_or_else(|| "{}".to_string());
    let body = format!(
        "Tool: {}\nDescription: {}\nSide effects: {}\nInput schema:\n{}",
        definition.name,
        definition.description.as_deref().unwrap_or("(none)"),
        side_effects.as_str(),
        schema
    );
    let (mut output, truncated) = truncate_utf8(&body, DESCRIBE_MAX_BYTES);
    if truncated {
        output.push_str("\n...(truncated)");
    }

    ToolResult {
        ok: true,
        output,
        meta: Some(json!({
            "command_status": "ok",
            "mcp_server": settings.name,
            "mcp_tool": tool,
        })),
    }
}

/// `call`: make sure the tool exists, invoke it and render the server's result.
pub(super) async fn run_call(
    runtime: &dyn McpRuntime,
    settings: &ServerSettings,
    args: &Value,
    cancel: Option<Arc<CancelListener>>,
) -> ToolResult {
    let Some(tool) = args
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tool| !tool.is_empty())
    else {
        return ToolResult::error(aish_i18n::t("shell.mcp.tool_required"));
    };
    let tool = tool.to_string();
    let arguments = match args.get("arguments") {
        Some(value) if !value.is_null() => value.clone(),
        _ => json!({}),
    };

    // The cache is authoritative; a miss triggers one refresh so a tool that
    // appeared after connect is still callable, and a genuine miss is refused
    // with the names the server does expose.
    let cached = runtime
        .cached_tools(&settings.name)
        .is_some_and(|tools| tools.iter().any(|candidate| candidate.name == tool));
    if !cached {
        let tools = match await_or_cancel(
            &cancel,
            runtime.refresh_tools(&settings.name, cancel.clone()),
            &settings.name,
            Some(&tool),
        )
        .await
        {
            Ok(Ok(tools)) => tools,
            Ok(Err(error)) => return error_result(&settings.name, Some(&tool), error, "call"),
            Err(cancelled) => return cancelled,
        };
        if !tools.iter().any(|candidate| candidate.name == tool) {
            return ToolResult::error(format!(
                "MCP tool \"{tool}\" was not found on server \"{}\". Available tools: {}",
                settings.name,
                tool_names(&tools)
            ));
        }
    }

    let result = match await_or_cancel(
        &cancel,
        runtime.call(&settings.name, &tool, &arguments, cancel.clone()),
        &settings.name,
        Some(&tool),
    )
    .await
    {
        Ok(result) => result,
        Err(cancelled) => return cancelled,
    };

    match result {
        Err(error) => error_result(&settings.name, Some(&tool), error, "call"),
        Ok(result) => render_call_result(settings, &tool, &result),
    }
}

/// Render a `tools/call` result: success text, or the server's own error text
/// prefixed so the model can tell a tool-level failure from a transport one.
pub(super) fn render_call_result(
    settings: &ServerSettings,
    tool: &str,
    result: &ToolCallResult,
) -> ToolResult {
    let rendered = render_tool_result(result, settings.max_output_bytes);
    let meta = |status: &str| {
        Some(json!({
            "command_status": status,
            "mcp_server": settings.name,
            "mcp_tool": tool,
        }))
    };
    if result.is_error {
        ToolResult {
            ok: false,
            output: format!("MCP tool reported an error:\n{rendered}"),
            // The tool ran and the operation failed; that must not trip the
            // tool loop's consecutive-failure fuse.
            meta: meta("exit_nonzero"),
        }
    } else {
        ToolResult {
            ok: true,
            output: rendered,
            meta: meta("ok"),
        }
    }
}

/// Await an MCP operation but let the session's cancellation win. Returns
/// `Err(result)` with the canned cancelled result when cancellation fires first.
pub(super) async fn await_or_cancel<T>(
    cancel: &Option<Arc<CancelListener>>,
    operation: impl Future<Output = T>,
    server: &str,
    tool: Option<&str>,
) -> Result<T, ToolResult> {
    match cancel {
        Some(listener) => tokio::select! {
            biased;
            _ = listener.cancelled() => Err(cancelled_result(server, tool)),
            value = operation => Ok(value),
        },
        None => Ok(operation.await),
    }
}

pub(super) fn cancelled_result(server: &str, tool: Option<&str>) -> ToolResult {
    let mut meta = json!({"command_status": "cancelled", "mcp_server": server});
    if let Some(tool) = tool {
        meta["mcp_tool"] = json!(tool);
    }
    let output = match tool {
        Some(tool) => aish_i18n::t_with_args(
            "shell.mcp.call_failed",
            &strings(&[
                ("server", server),
                ("tool", tool),
                ("detail", "cancelled by user"),
            ]),
        ),
        None => format!("MCP request cancelled (server \"{server}\")."),
    };
    ToolResult {
        ok: false,
        output,
        meta: Some(meta),
    }
}

/// Map an [`McpError`] onto a tool result, preserving the failure class in
/// `meta` for the audit trail.
pub(super) fn error_result(
    server: &str,
    tool: Option<&str>,
    error: McpError,
    action: &str,
) -> ToolResult {
    let status = match error.failure {
        McpFailureClass::Timeout => "timeout",
        McpFailureClass::Cancelled => "cancelled",
        _ => "dispatch_failed",
    };
    let mut meta = json!({
        "command_status": status,
        "mcp_server": server,
        "mcp_failure": error.failure.as_str(),
    });
    if let Some(tool) = tool {
        meta["mcp_tool"] = json!(tool);
    }
    let output = match tool {
        Some(tool) => format!(
            "{}\n{}",
            aish_i18n::t_with_args(
                "shell.mcp.call_failed",
                &strings(&[
                    ("server", server),
                    ("tool", tool),
                    ("detail", error.message.as_str()),
                ]),
            ),
            error.describe()
        ),
        None => format!(
            "MCP {action} failed on server \"{server}\": {}",
            error.describe()
        ),
    };
    ToolResult {
        ok: false,
        output,
        meta: Some(meta),
    }
}

pub(super) fn first_line(description: Option<&str>) -> String {
    description
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(no description)")
        .to_string()
}

/// Comma-separated tool names, or `(none)` when the server exposes nothing.
pub(super) fn tool_names(tools: &[McpToolDefinition]) -> String {
    if tools.is_empty() {
        return "(none)".to_string();
    }
    tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build the placeholder map for `t_with_args` without repeating boilerplate.
pub(super) fn strings(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}
