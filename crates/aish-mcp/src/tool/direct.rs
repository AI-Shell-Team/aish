use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};

use aish_llm::{LlmSession, PreflightResult, Tool, ToolContext, ToolResult};

use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::manager::McpRuntime;
use crate::trust;
use crate::types::{McpToolDefinition, SideEffects};

use super::gateway::{cap_tool_name, sanitize_part};
use super::preflight::{call_memory_key, trust_preflight};
use super::render::{await_or_cancel, error_result, first_line, render_call_result};
use super::GATEWAY_TOOL_PREFIX;

/// Registry name of the tool that exposes `tool` of `server` directly.
///
/// Mirrors oh-my-pi's mint: sanitize both halves, drop a redundant
/// `"<server>_"` prefix from the tool name (`server`/`server_read_file` must
/// not become `mcp__server_server_read_file`), and cap the result at 64
/// characters with a deterministic hash suffix.
pub fn direct_tool_name(server: &str, tool: &str) -> String {
    let server_part = sanitize_part(server, "server");
    let tool_part = sanitize_part(tool, "tool");
    let redundant = format!("{server_part}_");
    let normalized = tool_part
        .strip_prefix(redundant.as_str())
        .unwrap_or(tool_part.as_str());
    cap_tool_name(format!("{GATEWAY_TOOL_PREFIX}{server_part}_{normalized}"))
}

/// The schema a provider should see for one remote tool.
///
/// Real servers omit `type` or send a draft URI in `$schema`; both upset strict
/// providers, so the shape is normalized instead of passed through verbatim.
fn normalized_schema(schema: Option<&Value>) -> Value {
    let mut value = schema.cloned().unwrap_or_else(|| json!({}));
    match value.as_object_mut() {
        Some(map) => {
            map.remove("$schema");
            map.entry("type").or_insert_with(|| json!("object"));
            value
        }
        None => json!({"type": "object"}),
    }
}

/// One tool per remote tool, for servers configured with `expose: tools`.
///
/// The catalogue must already be known (the shell waits for it, or calls this
/// again after `/mcp reload`); an unknown server yields no tools rather than a
/// placeholder the model cannot use.
pub fn direct_tools(
    runtime: Arc<dyn McpRuntime>,
    settings: &ServerSettings,
    tools: &[McpToolDefinition],
) -> Vec<Box<dyn aish_llm::Tool>> {
    tools
        .iter()
        .map(|definition| -> Box<dyn aish_llm::Tool> {
            Box::new(McpDirectTool::new(
                Arc::clone(&runtime),
                settings.clone(),
                definition.clone(),
            ))
        })
        .collect()
}

/// A remote MCP tool exposed directly, with its real schema in the request.
///
/// Used when the server opts into `expose: tools`: the model sees the tool's
/// parameters up front instead of going through the gateway's
/// `list`/`describe`/`call` discovery. Trust, approval binding, rendering and
/// failure classification are identical to the gateway path.
pub struct McpDirectTool {
    runtime: Arc<dyn McpRuntime>,
    settings: ServerSettings,
    definition: McpToolDefinition,
    name: String,
    description: String,
}

impl McpDirectTool {
    /// Build the direct tool of one remote tool; the name is
    /// `mcp__<server>_<tool>` and the description comes from the server's
    /// definition.
    pub fn new(
        runtime: Arc<dyn McpRuntime>,
        settings: ServerSettings,
        definition: McpToolDefinition,
    ) -> Self {
        let name = direct_tool_name(&settings.name, &definition.name);
        let description = match definition.description.as_deref().map(str::trim) {
            Some(description) if !description.is_empty() => format!(
                "{} (MCP server `{}`)",
                first_line(Some(description)),
                settings.name
            ),
            _ => format!(
                "MCP tool `{}` on server `{}`.",
                definition.name, settings.name
            ),
        };
        Self {
            runtime,
            settings,
            definition,
            name,
            description,
        }
    }

    /// Side effects the server currently reports for this tool.
    ///
    /// Policy never uses the registration snapshot: a server can change its
    /// annotations, and both a stale catalogue and a tool that is missing from
    /// the live catalogue (still reconnecting, or dropped by the server) are
    /// *unknown* evidence. Unknown side effects always ask.
    fn reported_side_effects(&self) -> Option<SideEffects> {
        let server = &self.settings.name;
        if self.runtime.tools_are_stale(server) {
            return Some(SideEffects::Unknown);
        }
        match self.runtime.cached_tools(server).and_then(|tools| {
            tools
                .into_iter()
                .find(|candidate| candidate.name == self.definition.name)
        }) {
            Some(live) => trust::reported_side_effects(&live.annotations),
            None => Some(SideEffects::Unknown),
        }
    }
}

impl Tool for McpDirectTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        normalized_schema(self.definition.input_schema.as_ref())
    }

    /// The schema travels with the tool spec, so the prompt appendix stays empty.
    fn prompt(&self) -> &str {
        ""
    }

    fn preflight_with_context(&self, args: &Value, ctx: &ToolContext<'_>) -> PreflightResult {
        trust_preflight(
            &self.name,
            &self.settings,
            &self.definition.name,
            self.reported_side_effects(),
            args,
            ctx,
        )
    }

    /// Bind an approval to one exact call: server, tool and argument digest.
    fn approval_memory_key(&self, args: &Value) -> Option<String> {
        // A direct tool receives the remote tool's arguments verbatim (the
        // gateway unwraps them from its `arguments` field instead).
        Some(call_memory_key(
            &self.settings.name,
            &self.definition.name,
            args,
        ))
    }

    fn execute(&self, _args: Value) -> ToolResult {
        ToolResult::error(aish_i18n::t("shell.mcp.needs_async"))
    }

    fn execute_async_in_session<'a>(
        &'a self,
        args: Value,
        session: &'a LlmSession,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>> {
        let runtime = Arc::clone(&self.runtime);
        let settings = self.settings.clone();
        let tool = self.definition.name.clone();
        let cancel = Some(CancelListener::new(session.cancellation_token_arc()));
        Box::pin(async move {
            match await_or_cancel(
                &cancel,
                runtime.call(&settings.name, &tool, &args, cancel.clone()),
                &settings.name,
                Some(&tool),
            )
            .await
            {
                Err(cancelled) => cancelled,
                Ok(Err(error)) => error_result(&settings.name, Some(&tool), error, "call"),
                Ok(Ok(result)) => render_call_result(&settings, &tool, &result),
            }
        })
    }
}
