use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};

use aish_llm::{LlmSession, PreflightResult, Tool, ToolContext, ToolResult};

use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::manager::{McpManager, McpRuntime};
use crate::prompt;
use crate::trust;
use crate::types::{ServerSnapshot, SideEffects};

use super::preflight::{call_arguments, call_memory_key, trust_preflight};
use super::render::{run_call, run_describe, run_list};
use super::{GATEWAY_TOOL_PREFIX, NAME_HASH_HEX_LEN};

/// Deterministic gateway tool name for a server: `mcp__` + the sanitized server
/// name, capped at the provider limit.
pub fn gateway_tool_name(server: &str) -> String {
    let sanitized = sanitize_part(server, "server");
    cap_tool_name(format!("{GATEWAY_TOOL_PREFIX}{sanitized}"))
}

/// Lower-case, replace every run of characters outside `[a-z0-9_]` with a
/// single `_`, trim leading/trailing `_`, and fall back when nothing remains.
pub(super) fn sanitize_part(value: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Cap a minted name at the provider limit: keep a readable prefix and append a
/// deterministic hash of the full name so distinct long names stay distinct and
/// the same name is stable across processes.
pub(super) fn cap_tool_name(name: String) -> String {
    let max = crate::types::MAX_TOOL_NAME_LEN;
    if name.len() <= max {
        return name;
    }
    let hash = sha256_hex(name.as_bytes());
    let keep = max - NAME_HASH_HEX_LEN - 1;
    format!("{}_{}", &name[..keep], &hash[..NAME_HASH_HEX_LEN])
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Gateway tools for every enabled server of a running manager.
pub fn gateway_tools(manager: &Arc<McpManager>) -> Vec<Box<dyn aish_llm::Tool>> {
    let runtime: Arc<dyn McpRuntime> = manager.clone();
    let servers: Vec<ServerSettings> = manager.settings().enabled_servers().cloned().collect();
    gateway_tools_with(runtime, &servers)
}

/// Gateway tools for an explicit runtime and set of servers, in the given
/// order.
///
/// Two servers may sanitize to the same tool name; the first one keeps the
/// name and every later collision is dropped with a warning, because the model
/// can only call the name one server can own.
pub fn gateway_tools_with(
    runtime: Arc<dyn McpRuntime>,
    servers: &[ServerSettings],
) -> Vec<Box<dyn aish_llm::Tool>> {
    let mut tools: Vec<Box<dyn aish_llm::Tool>> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for settings in servers.iter().filter(|settings| settings.enabled) {
        let name = gateway_tool_name(&settings.name);
        if !claimed.insert(name.clone()) {
            tracing::warn!(
                server = %settings.name,
                tool = %name,
                "MCP gateway tool name collision; keeping the first server"
            );
            continue;
        }
        tools.push(Box::new(McpGatewayTool::new(
            runtime.clone(),
            settings.clone(),
        )));
    }
    tools
}

/// The gateway `Tool` bound to one MCP server.
pub struct McpGatewayTool {
    runtime: Arc<dyn McpRuntime>,
    settings: ServerSettings,
    name: String,
    description: String,
    /// Append-only cache of rendered prompt texts (see [`Tool::prompt`]).
    prompt_cache: parking_lot::Mutex<PromptCache>,
}

/// Every prompt text this tool has rendered.
///
/// Entries are only ever appended: an existing version is never removed or
/// rewritten, so a `&str` handed out by [`Tool::prompt`] stays valid for the
/// life of the tool no matter how many times the tool list changes. Identical
/// renders are interned once, so only *distinct* texts accumulate, and each
/// render is size-capped by [`prompt::tool_list_prompt`].
#[derive(Default)]
struct PromptCache {
    versions: Vec<Box<str>>,
    /// Index of every interned text, so a catalogue that flips back and forth
    /// does not append a new copy.
    indexes: std::collections::HashMap<String, usize>,
}

impl PromptCache {
    /// Index of the version equal to `text`, appending it when it is new.
    fn intern(&mut self, text: &str) -> usize {
        if let Some(index) = self.indexes.get(text) {
            return *index;
        }
        self.versions.push(text.into());
        let index = self.versions.len() - 1;
        self.indexes.insert(text.to_string(), index);
        index
    }
}

impl McpGatewayTool {
    /// Build the gateway tool of one server; the tool name
    /// (`mcp__<server>`) and description are derived from the settings.
    pub fn new(runtime: Arc<dyn McpRuntime>, settings: ServerSettings) -> Self {
        let name = gateway_tool_name(&settings.name);
        let description = prompt::DESCRIPTION
            .replace("{server}", &settings.name)
            .replace("{transport}", settings.transport.as_str());
        Self {
            runtime,
            settings,
            name,
            description,
            prompt_cache: parking_lot::Mutex::new(PromptCache::default()),
        }
    }

    /// Current snapshot of this tool's server, when the manager knows it.
    fn snapshot(&self) -> Option<ServerSnapshot> {
        self.runtime
            .snapshots()
            .into_iter()
            .find(|snapshot| snapshot.name == self.settings.name)
    }
}

impl Tool for McpGatewayTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        prompt::gateway_parameters()
    }

    /// The system-prompt fragment for this gateway: the server's current status
    /// and tool catalogue.
    ///
    /// The trait returns a reference borrowed from `&self`, but the text
    /// changes whenever the server's tool list changes. Rendered versions are
    /// therefore interned in an append-only cache: a version is written once
    /// and never removed, so the returned reference stays valid however many
    /// times the catalogue changes, without leaking anything for the life of
    /// the process.
    fn prompt(&self) -> &str {
        let (status_label, tools) = match self.snapshot() {
            Some(snapshot) => (snapshot.status.label().to_string(), snapshot.tools),
            None => ("not configured".to_string(), Vec::new()),
        };
        // `ServerSnapshot` reports only whether the server sent instructions,
        // not their text, so the prompt cannot embed them.
        let text = prompt::tool_list_prompt(&self.settings.name, &status_label, &tools, None);

        let mut cache = self.prompt_cache.lock();
        let current = cache.intern(&text);
        let pointer: *const str = &*cache.versions[current];
        drop(cache);
        // SAFETY: the cache only ever appends. An interned `Box<str>` keeps its
        // heap buffer when `versions` reallocates, and no entry is removed or
        // rewritten, so the buffer lives until the tool is dropped; the
        // reference borrows `&self`, which cannot outlive the tool.
        unsafe { &*pointer }
    }

    fn preflight_with_context(&self, args: &Value, ctx: &ToolContext<'_>) -> PreflightResult {
        let server = self.settings.name.clone();

        // `list`/`describe` are read-only protocol operations; only `call`
        // executes anything. A missing or unknown action is refused.
        match args.get("action").and_then(Value::as_str) {
            Some("list") | Some("describe") => return PreflightResult::Allow,
            Some("call") => {}
            _ => {
                return PreflightResult::Block {
                    message: aish_i18n::t("shell.mcp.invalid_action"),
                    security: None,
                }
            }
        }

        let Some(tool) = args
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
        else {
            return PreflightResult::Block {
                message: aish_i18n::t("shell.mcp.tool_required"),
                security: None,
            };
        };
        let tool = tool.to_string();

        // Annotations come from the tool cache, which the manager may keep
        // after a `notifications/tools/list_changed` (it only flags it). Both a
        // missing entry and a stale catalogue are *unknown* evidence, not
        // absent evidence: trusting them would fall back to the user's
        // `side_effects: read` declaration and auto-approve a tool whose
        // annotations the server has since widened. Unknown side effects always
        // ask.
        let reported = if self.runtime.tools_are_stale(&server) {
            Some(SideEffects::Unknown)
        } else {
            match self
                .runtime
                .cached_tools(&server)
                .and_then(|tools| tools.into_iter().find(|candidate| candidate.name == tool))
            {
                Some(definition) => trust::reported_side_effects(&definition.annotations),
                None => Some(SideEffects::Unknown),
            }
        };
        trust_preflight(
            &self.name,
            &self.settings,
            &tool,
            reported,
            &call_arguments(args),
            ctx,
        )
    }

    /// Bind an approval to one exact call: server, tool and argument digest.
    fn approval_memory_key(&self, args: &Value) -> Option<String> {
        if args.get("action").and_then(Value::as_str) != Some("call") {
            return None;
        }
        let tool = args
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tool| !tool.is_empty())?;
        Some(call_memory_key(
            &self.settings.name,
            tool,
            &call_arguments(args),
        ))
    }

    /// The synchronous path cannot reach the MCP transports; the tool must be
    /// executed through [`Tool::execute_async_in_session`].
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
        let cancel = Some(CancelListener::new(session.cancellation_token_arc()));
        Box::pin(async move {
            match args.get("action").and_then(Value::as_str) {
                Some("list") => run_list(runtime.as_ref(), &settings, cancel).await,
                Some("describe") => run_describe(runtime.as_ref(), &settings, &args, cancel).await,
                Some("call") => run_call(runtime.as_ref(), &settings, &args, cancel).await,
                _ => ToolResult::error(aish_i18n::t("shell.mcp.invalid_action")),
            }
        })
    }
}
