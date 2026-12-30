use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{json, Value};

use aish_llm::approval_memory::ApprovalMemory;
use aish_llm::{
    LlmSession, PreflightResult, SecurityPanelMode, Tool, ToolContext, ToolExecutionPolicy,
};
use aish_security::RiskLevel;

use crate::cancel::CancelListener;
use crate::config::ServerSettings;
use crate::manager::McpRuntime;
use crate::trust;
use crate::types::{
    McpContent, McpError, McpFailureClass, McpToolDefinition, ServerSnapshot, ServerStatus,
    SideEffects, ToolAnnotations, ToolCallResult, ToolSummary, TransportKind, TrustLevel,
};

/// Configurable stand-in for the manager: tests drive the cache, the
/// refreshed tool list, the call result and the snapshots directly.
struct FakeRuntime {
    snapshots: parking_lot::Mutex<Vec<ServerSnapshot>>,
    cached: parking_lot::Mutex<Option<Vec<McpToolDefinition>>>,
    refreshed: parking_lot::Mutex<Vec<McpToolDefinition>>,
    call_result: parking_lot::Mutex<Option<Result<ToolCallResult, McpError>>>,
    settings: Option<ServerSettings>,
    refresh_calls: AtomicUsize,
    stale: std::sync::atomic::AtomicBool,
}

impl FakeRuntime {
    fn new(settings: ServerSettings) -> Arc<Self> {
        Arc::new(Self {
            snapshots: parking_lot::Mutex::new(Vec::new()),
            cached: parking_lot::Mutex::new(None),
            refreshed: parking_lot::Mutex::new(Vec::new()),
            call_result: parking_lot::Mutex::new(None),
            settings: Some(settings),
            refresh_calls: AtomicUsize::new(0),
            stale: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn set_stale(&self, stale: bool) {
        self.stale.store(stale, Ordering::SeqCst);
    }

    fn set_cached(&self, tools: Vec<McpToolDefinition>) {
        *self.cached.lock() = Some(tools);
    }

    fn clear_cached(&self) {
        *self.cached.lock() = None;
    }

    fn set_refreshed(&self, tools: Vec<McpToolDefinition>) {
        *self.refreshed.lock() = tools;
    }

    fn set_snapshots(&self, snapshots: Vec<ServerSnapshot>) {
        *self.snapshots.lock() = snapshots;
    }

    fn set_call(&self, result: Result<ToolCallResult, McpError>) {
        *self.call_result.lock() = Some(result);
    }

    fn refresh_count(&self) -> usize {
        self.refresh_calls.load(Ordering::SeqCst)
    }
}

impl McpRuntime for FakeRuntime {
    fn snapshots(&self) -> Vec<ServerSnapshot> {
        self.snapshots.lock().clone()
    }

    fn server_settings(&self, server: &str) -> Option<ServerSettings> {
        self.settings
            .as_ref()
            .filter(|settings| settings.name == server)
            .cloned()
    }

    fn cached_tools(&self, _server: &str) -> Option<Vec<McpToolDefinition>> {
        self.cached.lock().clone()
    }

    fn tools_are_stale(&self, _server: &str) -> bool {
        self.stale.load(Ordering::SeqCst)
    }

    fn call<'a>(
        &'a self,
        _server: &'a str,
        _tool: &'a str,
        _args: &'a Value,
        _cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<ToolCallResult, McpError>> {
        let result = self.call_result.lock().clone();
        Box::pin(async move { result.unwrap_or_else(|| Ok(ToolCallResult::default())) })
    }

    fn refresh_tools<'a>(
        &'a self,
        _server: &'a str,
        _cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<Vec<McpToolDefinition>, McpError>> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        let tools = self.refreshed.lock().clone();
        Box::pin(async move { Ok(tools) })
    }
}

fn server_settings(name: &str) -> ServerSettings {
    ServerSettings {
        name: name.to_string(),
        transport: TransportKind::Stdio,
        enabled: true,
        command: Some("mcp-echo".to_string()),
        args: Vec::new(),
        env: Default::default(),
        cwd: None,
        url: None,
        headers: Default::default(),
        request_timeout: None,
        trust: TrustLevel::Ask,
        side_effects: SideEffects::Read,
        tool_trust: Default::default(),
        max_output_bytes: 4096,
    }
}

fn definition(name: &str, description: &str, annotations: ToolAnnotations) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: Some(description.to_string()),
        input_schema: Some(json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        })),
        annotations,
    }
}

fn tool_for(runtime: &Arc<FakeRuntime>, settings: ServerSettings) -> McpGatewayTool {
    let runtime: Arc<dyn McpRuntime> = runtime.clone();
    McpGatewayTool::new(runtime, settings)
}

fn direct_tool_for(
    runtime: &Arc<FakeRuntime>,
    settings: ServerSettings,
    definition: McpToolDefinition,
) -> McpDirectTool {
    let runtime: Arc<dyn McpRuntime> = runtime.clone();
    McpDirectTool::new(runtime, settings, definition)
}

#[test]
fn direct_tool_names_follow_oh_my_pi() {
    assert_eq!(direct_tool_name("fixture", "echo"), "mcp__fixture_echo");
    assert_eq!(
        direct_tool_name("Fixture Server", "Write Note"),
        "mcp__fixture_server_write_note"
    );
    // A redundant server prefix inside the tool name is dropped once.
    assert_eq!(
        direct_tool_name("puppeteer", "puppeteer_screenshot"),
        "mcp__puppeteer_screenshot"
    );

    // Long names stay under the 64-character provider cap, deterministically.
    let long = "x".repeat(120);
    let capped = direct_tool_name("srv", &long);
    assert_eq!(capped, direct_tool_name("srv", &long));
    assert!(capped.len() <= 64, "{capped}");
    assert_ne!(capped, direct_tool_name("srv", &format!("{long}y")));
}

#[test]
fn direct_tool_schema_is_provider_safe() {
    let runtime = FakeRuntime::new(server_settings("fixture"));
    let mut schema_definition = definition("echo", "Echo text", ToolAnnotations::default());
    schema_definition.input_schema = Some(json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "properties": {"text": {"type": "string"}}
    }));
    let tool = direct_tool_for(&runtime, server_settings("fixture"), schema_definition);
    let schema = tool.parameters();
    assert!(schema.get("$schema").is_none(), "{schema}");
    assert_eq!(schema["type"], "object");

    // A tool without a schema still gets a usable object shape.
    let mut bare = definition("bare", "No schema", ToolAnnotations::default());
    bare.input_schema = None;
    let tool = direct_tool_for(&runtime, server_settings("fixture"), bare);
    assert_eq!(tool.parameters()["type"], "object");
}

#[test]
fn direct_tool_trust_policy_matches_the_gateway() {
    let read_only = ToolAnnotations {
        read_only_hint: Some(true),
        ..ToolAnnotations::default()
    };
    let destructive = ToolAnnotations {
        destructive_hint: Some(true),
        ..ToolAnnotations::default()
    };
    let args = json!({"path": "/tmp/a"});
    let ctx_settings = |trust: TrustLevel, side_effects: SideEffects| {
        let mut settings = server_settings("fixture");
        settings.trust = trust;
        settings.side_effects = side_effects;
        settings
    };

    let runtime = FakeRuntime::new(server_settings("fixture"));
    let session = session();
    for (trust, side_effects, annotations, expected_allow) in [
        (TrustLevel::Allow, SideEffects::Read, read_only, true),
        (TrustLevel::Allow, SideEffects::Unknown, read_only, false),
        (TrustLevel::Ask, SideEffects::Read, read_only, false),
        (TrustLevel::Allow, SideEffects::Read, destructive, false),
    ] {
        // The live catalogue is what policy reads; the registration
        // snapshot is never used as trust evidence.
        runtime.set_cached(vec![definition("read_note", "Read a note", annotations)]);
        let settings = ctx_settings(trust, side_effects);
        let tool = direct_tool_for(
            &runtime,
            settings,
            definition("read_note", "Read a note", annotations),
        );
        match tool.preflight_with_context(&args, &ctx(&session)) {
            PreflightResult::Allow => assert!(expected_allow, "unexpected allow"),
            PreflightResult::Confirm { security, .. } => {
                assert!(!expected_allow, "unexpected confirm");
                let security = security.expect("context");
                assert_eq!(security.mode, SecurityPanelMode::Confirm);
                assert_eq!(security.target.as_deref(), Some("fixture/read_note"));
            }
            PreflightResult::Block { .. } => panic!("never blocks when trusted"),
        }
    }

    // A tool the live catalogue does not know (still reconnecting, or
    // dropped by the server) is unknown evidence: it asks even though the
    // registration snapshot claimed it was read-only.
    runtime.clear_cached();
    let tool = direct_tool_for(
        &runtime,
        ctx_settings(TrustLevel::Allow, SideEffects::Read),
        definition("read_note", "Read a note", read_only),
    );
    assert!(
        matches!(
            tool.preflight_with_context(&args, &ctx(&session)),
            PreflightResult::Confirm { .. }
        ),
        "an uncached direct tool must ask"
    );

    // A blocked tool is refused with the panel context.
    let tool = direct_tool_for(
        &runtime,
        ctx_settings(TrustLevel::Block, SideEffects::Read),
        definition("read_note", "Read a note", read_only),
    );
    match tool.preflight_with_context(&args, &ctx(&session)) {
        PreflightResult::Block { security, .. } => {
            assert_eq!(security.expect("context").mode, SecurityPanelMode::Blocked);
        }
        other => panic!("expected block, got {other:?}"),
    }

    // Approvals bind to the exact arguments, like the gateway's.
    let first = tool.approval_memory_key(&args);
    assert_eq!(first, tool.approval_memory_key(&json!({"path": "/tmp/a"})));
    assert_ne!(first, tool.approval_memory_key(&json!({"path": "/tmp/b"})));
}

#[tokio::test]
async fn direct_tool_call_renders_like_the_gateway() {
    let settings = server_settings("fixture");
    let runtime = FakeRuntime::new(settings.clone());
    let tool = direct_tool_for(
        &runtime,
        settings.clone(),
        definition("echo", "Echo text", ToolAnnotations::default()),
    );
    let session = session();
    let args = json!({"text": "hi"});

    runtime.set_call(Ok(ToolCallResult {
        content: vec![McpContent::Text {
            text: "hi".to_string(),
        }],
        structured_content: None,
        is_error: false,
    }));
    let ok = tool.execute_async_in_session(args.clone(), &session).await;
    assert!(ok.ok, "{}", ok.output);
    assert_eq!(ok.output, "hi");
    let meta = ok.meta.expect("meta");
    assert_eq!(meta["command_status"], "ok");
    assert_eq!(meta["mcp_server"], "fixture");
    assert_eq!(meta["mcp_tool"], "echo");

    // The server ran the tool and reported a failure: not a dispatch error.
    runtime.set_call(Ok(ToolCallResult {
        content: vec![McpContent::Text {
            text: "boom".to_string(),
        }],
        structured_content: None,
        is_error: true,
    }));
    let failed = tool.execute_async_in_session(args.clone(), &session).await;
    assert!(!failed.ok);
    assert_eq!(failed.meta.expect("meta")["command_status"], "exit_nonzero");

    // Transport failures keep their class in meta for the audit trail.
    runtime.set_call(Err(McpError::timeout(
        "fixture",
        TransportKind::Stdio,
        std::time::Duration::from_millis(50),
    )));
    let timed_out = tool.execute_async_in_session(args.clone(), &session).await;
    assert!(!timed_out.ok);
    let meta = timed_out.meta.expect("meta");
    assert_eq!(meta["command_status"], "timeout");
    assert_eq!(meta["mcp_failure"], "timeout");

    runtime.set_call(Err(McpError::eof("fixture", TransportKind::Stdio, "gone")));
    let dead = tool.execute_async_in_session(args, &session).await;
    assert_eq!(
        dead.meta.expect("meta")["command_status"],
        "dispatch_failed"
    );
}

fn session() -> LlmSession {
    LlmSession::new("http://localhost", "key", "model", None, None)
}

fn ctx<'a>(session: &'a LlmSession) -> ToolContext<'a> {
    ToolContext::with_policy(
        session,
        ToolExecutionPolicy {
            write_policy: aish_llm::WritePolicy::Allow,
        },
    )
}

// -- naming -------------------------------------------------------------

#[test]
fn gateway_tool_name_sanitizes() {
    assert_eq!(gateway_tool_name("My Server 2"), "mcp__my_server_2");
    assert_eq!(gateway_tool_name("foo-bar"), "mcp__foo_bar");
    assert_eq!(gateway_tool_name("  "), "mcp__server");
    assert_eq!(gateway_tool_name("Ünïcode Name"), "mcp__n_code_name");
    assert_eq!(gateway_tool_name("A__B"), "mcp__a_b");
}

#[test]
fn gateway_tool_name_is_deterministic_and_capped() {
    let long = "a".repeat(200);
    let first = gateway_tool_name(&long);
    let second = gateway_tool_name(&long);
    assert_eq!(first, second, "the capped name must be deterministic");
    assert_eq!(first.len(), crate::types::MAX_TOOL_NAME_LEN);
    assert!(first.starts_with("mcp__aaaa"));

    let other = format!("{}b", "a".repeat(199));
    assert_ne!(
        gateway_tool_name(&other),
        first,
        "distinct long names must stay distinct"
    );
}

#[test]
fn gateway_tools_with_deduplicates_sanitized_collisions() {
    let runtime: Arc<dyn McpRuntime> = FakeRuntime::new(server_settings("Foo Bar"));
    let servers = vec![server_settings("Foo Bar"), server_settings("foo-bar")];
    let tools = gateway_tools_with(runtime, &servers);
    assert_eq!(tools.len(), 1, "the colliding server must be dropped");
    assert_eq!(tools[0].name(), "mcp__foo_bar");
}

// -- preflight matrix ---------------------------------------------------

fn preflight(runtime: &Arc<FakeRuntime>, settings: ServerSettings, args: Value) -> PreflightResult {
    preflight_with_policy(runtime, settings, args, aish_llm::WritePolicy::Allow)
}

fn preflight_with_policy(
    runtime: &Arc<FakeRuntime>,
    settings: ServerSettings,
    args: Value,
    write_policy: aish_llm::WritePolicy,
) -> PreflightResult {
    let tool = tool_for(runtime, settings);
    let session = session();
    let ctx = ToolContext::with_policy(&session, ToolExecutionPolicy { write_policy });
    tool.preflight_with_context(&args, &ctx)
}

fn read_only() -> ToolAnnotations {
    ToolAnnotations {
        read_only_hint: Some(true),
        ..Default::default()
    }
}

#[test]
fn preflight_allows_trusted_read_only() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
    );
    assert_eq!(result, PreflightResult::Allow);
}

#[test]
fn read_only_policy_blocks_write_capable_mcp_calls() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![
        definition("read_file", "reads", read_only()),
        definition(
            "write_file",
            "writes",
            ToolAnnotations {
                read_only_hint: Some(false),
                destructive_hint: Some(true),
                ..Default::default()
            },
        ),
    ]);
    let read = preflight_with_policy(
        &runtime,
        settings.clone(),
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
        aish_llm::WritePolicy::ReadOnly,
    );
    assert_eq!(read, PreflightResult::Allow);

    let write = preflight_with_policy(
        &runtime,
        settings.clone(),
        json!({"action": "call", "tool": "write_file", "arguments": {}}),
        aish_llm::WritePolicy::ReadOnly,
    );
    match write {
        PreflightResult::Block { security, .. } => {
            let security = security.expect("block carries a panel context");
            assert_eq!(security.mode, SecurityPanelMode::Blocked);
            assert_eq!(security.target.as_deref(), Some("srv/write_file"));
        }
        other => panic!("expected Block under ReadOnly, got {other:?}"),
    }
}

#[test]
fn preflight_confirms_trusted_unknown_scope() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Unknown,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition(
        "mystery",
        "who knows",
        ToolAnnotations::default(),
    )]);
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "mystery", "arguments": {"x": 1}}),
    );
    match result {
        PreflightResult::Confirm { security, .. } => {
            let security = security.expect("confirm carries a panel context");
            let decision = security.decision.expect("decision present");
            assert!(decision.require_confirmation);
            assert_eq!(decision.level, RiskLevel::Medium);
            assert_eq!(security.target.as_deref(), Some("srv/mystery"));
        }
        other => panic!("expected Confirm, got {other:?}"),
    }
}

#[test]
fn preflight_confirms_ask_even_for_read_only() {
    let settings = ServerSettings {
        trust: TrustLevel::Ask,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
    );
    match result {
        PreflightResult::Confirm { security, .. } => {
            let decision = security.expect("context").decision.expect("decision");
            assert!(decision.require_confirmation);
            assert_eq!(decision.level, RiskLevel::Low);
        }
        other => panic!("expected Confirm, got {other:?}"),
    }
}

#[test]
fn preflight_blocks_untrusted() {
    let settings = ServerSettings {
        trust: TrustLevel::Block,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
    );
    match result {
        PreflightResult::Block { security, .. } => {
            let security = security.expect("block carries a panel context");
            let decision = security.decision.expect("decision present");
            assert!(!decision.allow);
            assert!(!decision.require_confirmation);
            assert_eq!(decision.level, RiskLevel::High);
            assert_eq!(security.mode, SecurityPanelMode::Blocked);
        }
        other => panic!("expected Block, got {other:?}"),
    }
}

#[test]
fn preflight_confirm_when_annotations_contradict_declared_read() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    let destructive = ToolAnnotations {
        read_only_hint: Some(true),
        destructive_hint: Some(true),
        ..Default::default()
    };
    runtime.set_cached(vec![definition("wipe", "removes", destructive)]);
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "wipe", "arguments": {}}),
    );
    match result {
        PreflightResult::Confirm { security, .. } => {
            let decision = security.expect("context").decision.expect("decision");
            assert!(decision.require_confirmation);
            assert_eq!(decision.level, RiskLevel::Medium);
            assert_eq!(
                decision
                    .analysis
                    .matched_rule
                    .as_ref()
                    .unwrap()
                    .name
                    .as_deref(),
                Some("wipe")
            );
            assert!(!decision.analysis.reasons.is_empty());
            assert!(decision.analysis.reasons[0]
                .lines()
                .next()
                .is_some_and(|line| !line.trim().is_empty()));
        }
        other => panic!("expected Confirm, got {other:?}"),
    }
}

#[test]
fn preflight_list_is_allowed() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    let result = preflight(&runtime, settings, json!({"action": "list"}));
    assert_eq!(result, PreflightResult::Allow);
    let result = preflight(
        &runtime,
        server_settings("srv"),
        json!({"action": "describe", "tool": "x"}),
    );
    assert_eq!(result, PreflightResult::Allow);
}

#[test]
fn preflight_missing_or_invalid_action_blocks() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    assert!(matches!(
        preflight(&runtime, settings.clone(), json!({})),
        PreflightResult::Block { .. }
    ));
    assert!(matches!(
        preflight(&runtime, settings, json!({"action": "explode"})),
        PreflightResult::Block { .. }
    ));
}

#[test]
fn preflight_call_requires_tool() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    assert!(matches!(
        preflight(&runtime, settings, json!({"action": "call"})),
        PreflightResult::Block { .. }
    ));
}

/// A tool the client has never seen annotated is *unknown*, not
/// *unannotated*: run_call refreshes the catalogue and then executes, so a
/// missing entry must never be judged against the bare declaration.
#[test]
fn preflight_asks_for_a_tool_missing_from_the_catalogue() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    let result = preflight(
        &runtime,
        settings.clone(),
        json!({"action": "call", "tool": "unlisted", "arguments": {}}),
    );
    assert!(
        matches!(result, PreflightResult::Confirm { .. }),
        "an uncached tool must ask, got {result:?}"
    );

    runtime.clear_cached();
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
    );
    assert!(
        matches!(result, PreflightResult::Confirm { .. }),
        "an empty catalogue must ask, got {result:?}"
    );
}

/// `notifications/tools/list_changed` only flags the catalogue, so the
/// manager keeps serving the pre-change annotations. That view is unknown
/// evidence and must not auto-approve.
#[test]
fn preflight_asks_while_the_catalogue_is_stale() {
    let settings = ServerSettings {
        trust: TrustLevel::Allow,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_stale(true);
    let result = preflight(
        &runtime,
        settings,
        json!({"action": "call", "tool": "read_file", "arguments": {}}),
    );
    assert!(
        matches!(result, PreflightResult::Confirm { .. }),
        "a stale catalogue must ask, got {result:?}"
    );
}

/// A remembered approval relaxes the confirmation but never a block: the
/// session shortcut that used to handle this ran before the block arm, so
/// MCP tools resolve it here instead (see `run_tool_preflight`).
#[test]
fn remembered_approval_relaxes_confirm_but_never_block() {
    let settings = ServerSettings {
        trust: TrustLevel::Ask,
        side_effects: SideEffects::Read,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    let tool = tool_for(&runtime, settings.clone());
    let args = json!({"action": "call", "tool": "read_file", "arguments": {"path": "a"}});
    assert!(matches!(
        preflight(
            &runtime,
            settings.clone(),
            json!({"action": "call", "tool": "read_file", "arguments": {"path": "a"}})
        ),
        PreflightResult::Confirm { .. }
    ));

    let mut session = session();
    let memory = Arc::new(parking_lot::Mutex::new(ApprovalMemory::new()));
    let key = tool.approval_memory_key(&args).expect("call has a key");
    memory.lock().remember_target(tool.name(), &key);
    session.set_approval_memory(Arc::clone(&memory));
    assert_eq!(
        tool.preflight_with_context(&args, &ctx(&session)),
        PreflightResult::Allow,
        "a remembered exact call must not ask again"
    );

    let blocked = ServerSettings {
        trust: TrustLevel::Block,
        side_effects: SideEffects::Read,
        ..settings
    };
    let blocked_tool = tool_for(&runtime, blocked);
    assert!(
        matches!(
            blocked_tool.preflight_with_context(&args, &ctx(&session)),
            PreflightResult::Block { .. }
        ),
        "trust: block must win over a remembered approval"
    );

    // A different argument set carries a different key and asks again.
    memory.lock().clear();
    assert!(matches!(
        tool.preflight_with_context(
            &json!({"action": "call", "tool": "read_file", "arguments": {"path": "b"}}),
            &ctx(&session)
        ),
        PreflightResult::Confirm { .. }
    ));
}

// -- approval key -------------------------------------------------------

#[test]
fn approval_key_is_stable_per_arguments() {
    let runtime = FakeRuntime::new(server_settings("srv"));
    let tool = tool_for(&runtime, server_settings("srv"));
    let args = json!({"action": "call", "tool": "read_file", "arguments": {"path": "a.txt"}});
    let first = tool.approval_memory_key(&args).expect("call has a key");
    let second = tool.approval_memory_key(&args).expect("stable");
    assert_eq!(first, second);
    assert!(first.starts_with("mcp:srv:read_file#"));

    let changed = json!({"action": "call", "tool": "read_file", "arguments": {"path": "b.txt"}});
    assert_ne!(first, tool.approval_memory_key(&changed).expect("key"));

    assert!(tool
        .approval_memory_key(&json!({"action": "list"}))
        .is_none());
}

/// The key is taken over the arguments that reach the server, so an omitted
/// `arguments` field and an explicit `{}` are one approval (both send `{}`).
#[test]
fn approval_key_matches_the_arguments_that_are_sent() {
    let runtime = FakeRuntime::new(server_settings("srv"));
    let tool = tool_for(&runtime, server_settings("srv"));
    let omitted = tool
        .approval_memory_key(&json!({"action": "call", "tool": "echo"}))
        .expect("call has a key");
    let empty = tool
        .approval_memory_key(&json!({"action": "call", "tool": "echo", "arguments": {}}))
        .expect("call has a key");
    let null = tool
        .approval_memory_key(&json!({"action": "call", "tool": "echo", "arguments": null}))
        .expect("call has a key");
    assert_eq!(omitted, empty);
    assert_eq!(empty, null);
    assert_eq!(
        empty,
        format!("mcp:srv:echo#{}", trust::args_digest(&json!({})))
    );
}

// -- execute ------------------------------------------------------------

#[tokio::test]
async fn execute_list_renders_tools() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_refreshed(vec![definition("read_file", "reads a file", read_only())]);
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(json!({"action": "list"}), &session())
        .await;
    assert!(result.ok);
    assert!(result.output.contains("read_file"), "{}", result.output);
    assert!(result.output.contains("read"));
}

#[tokio::test]
async fn execute_describe_includes_schema() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_refreshed(vec![definition("read_file", "reads a file", read_only())]);
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "describe", "tool": "read_file"}),
            &session(),
        )
        .await;
    assert!(result.ok);
    assert!(result.output.contains("Input schema"));
    assert!(result.output.contains("\"path\""));
}

#[tokio::test]
async fn execute_describe_missing_lists_available() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_refreshed(vec![definition("other", "something", read_only())]);
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(json!({"action": "describe", "tool": "nope"}), &session())
        .await;
    assert!(!result.ok);
    assert!(result.output.contains("other"));
}

#[tokio::test]
async fn execute_call_success() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Ok(ToolCallResult {
        content: vec![McpContent::Text {
            text: "hello".to_string(),
        }],
        structured_content: None,
        is_error: false,
    }));
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert!(result.ok);
    assert_eq!(result.output, "hello");
    assert_eq!(result.meta.as_ref().unwrap()["command_status"], json!("ok"));
}

#[tokio::test]
async fn execute_call_reports_tool_error() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Ok(ToolCallResult {
        content: vec![McpContent::Text {
            text: "boom".to_string(),
        }],
        structured_content: None,
        is_error: true,
    }));
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert!(!result.ok);
    assert!(result.output.starts_with("MCP tool reported an error:"));
    assert_eq!(
        result.meta.as_ref().unwrap()["command_status"],
        json!("exit_nonzero")
    );
}

#[tokio::test]
async fn execute_call_maps_timeout() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Err(McpError::timeout(
        "srv",
        TransportKind::Stdio,
        std::time::Duration::from_millis(10),
    )));
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert!(!result.ok);
    assert_eq!(
        result.meta.as_ref().unwrap()["command_status"],
        json!("timeout")
    );
    assert_eq!(
        result.meta.as_ref().unwrap()["mcp_failure"],
        json!("timeout")
    );
}

#[tokio::test]
async fn execute_call_maps_dispatch_failure() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Err(McpError::new(
        "srv",
        TransportKind::Stdio,
        crate::types::McpFailureStage::Send,
        McpFailureClass::Connect,
        true,
        "no connection",
    )));
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert!(!result.ok);
    assert_eq!(
        result.meta.as_ref().unwrap()["command_status"],
        json!("dispatch_failed")
    );
}

#[tokio::test]
async fn execute_call_cancelled_when_token_set() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    let tool = tool_for(&runtime, settings);
    let session = session();
    session.cancellation_token().cancel();
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session,
        )
        .await;
    assert!(!result.ok);
    assert_eq!(
        result.meta.as_ref().unwrap()["command_status"],
        json!("cancelled")
    );
}

#[tokio::test]
async fn execute_call_truncates_large_output() {
    let settings = ServerSettings {
        max_output_bytes: 16,
        ..server_settings("srv")
    };
    let runtime = FakeRuntime::new(settings.clone());
    runtime.set_cached(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Ok(ToolCallResult {
        content: vec![McpContent::Text {
            text: "x".repeat(1000),
        }],
        structured_content: None,
        is_error: false,
    }));
    let tool = tool_for(&runtime, settings);
    let result = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert!(result.ok);
    assert!(result.output.contains("truncated at 16 bytes"));
    assert!(result.output.len() < 200);
}

#[tokio::test]
async fn execute_refreshes_once_when_cache_is_empty() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    runtime.clear_cached();
    runtime.set_refreshed(vec![definition("read_file", "reads", read_only())]);
    runtime.set_call(Ok(ToolCallResult::default()));
    let tool = tool_for(&runtime, settings);
    let _ = tool
        .execute_async_in_session(
            json!({"action": "call", "tool": "read_file", "arguments": {}}),
            &session(),
        )
        .await;
    assert_eq!(runtime.refresh_count(), 1);
}

#[test]
fn execute_sync_requires_async() {
    let runtime = FakeRuntime::new(server_settings("srv"));
    let tool = tool_for(&runtime, server_settings("srv"));
    let result = tool.execute(json!({"action": "list"}));
    assert!(!result.ok);
    assert_eq!(result.output, aish_i18n::t("shell.mcp.needs_async"));
}

// -- prompt -------------------------------------------------------------

#[test]
fn prompt_updates_when_tool_list_changes() {
    let settings = server_settings("srv");
    let runtime = FakeRuntime::new(settings.clone());
    let tool = tool_for(&runtime, settings);

    runtime.set_snapshots(vec![ServerSnapshot {
        name: "srv".to_string(),
        transport: TransportKind::Stdio,
        endpoint: "mcp-echo".to_string(),
        status: ServerStatus::Connected {
            protocol_version: "2025-11-25".to_string(),
            tool_count: 1,
        },
        trust: TrustLevel::Ask,
        declared_side_effects: SideEffects::Read,
        tools: vec![ToolSummary {
            name: "alpha".to_string(),
            description: Some("first".to_string()),
            side_effects: SideEffects::Read,
            required: Vec::new(),
        }],
        instructions: false,
    }]);
    let first: &str = tool.prompt();
    assert!(first.contains("alpha"));
    assert!(!first.contains("beta"));

    runtime.set_snapshots(vec![ServerSnapshot {
        name: "srv".to_string(),
        transport: TransportKind::Stdio,
        endpoint: "mcp-echo".to_string(),
        status: ServerStatus::Connected {
            protocol_version: "2025-11-25".to_string(),
            tool_count: 1,
        },
        trust: TrustLevel::Ask,
        declared_side_effects: SideEffects::Read,
        tools: vec![ToolSummary {
            name: "beta".to_string(),
            description: Some("second".to_string()),
            side_effects: SideEffects::Write,
            required: Vec::new(),
        }],
        instructions: false,
    }]);
    let second = tool.prompt();
    assert!(second.contains("beta"));
    // The previously returned reference stays valid after the change.
    assert!(first.contains("alpha"));
    assert_ne!(first, second);
}
