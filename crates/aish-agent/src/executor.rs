use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aish_config::ConfigModel;
use aish_core::LlmEventType;
use aish_llm::{
    run_tool_loop_until_done, ChatMessage, ContentBlock, LlmSession, LoopStatus, MessageContent,
    PromptContext, ToolLoopConfig,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::protocol::ApprovalDecision;

/// Shared per-session snapshot stores so `undo_edit` can see edits recorded by
/// an earlier turn in the same daemon-owned session.
type SessionSnapshots = aish_tools::fs::SharedSnapshotStore;

#[derive(Debug, Clone)]
pub struct CancelFlag {
    tx: watch::Sender<bool>,
}

impl CancelFlag {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self { tx }
    }

    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub kind: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct TurnFailure {
    pub message: String,
    pub cancelled: bool,
}

impl TurnFailure {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
        }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: true,
        }
    }
}

#[async_trait]
pub trait TurnSink: Send + Sync {
    async fn emit_delta(&self, delta: &str, accumulated: &str);
    async fn emit_tool_started(&self, _tool: &str, _args_preview: &str) {}
    async fn emit_tool_completed(&self, _tool: &str, _ok: bool, _output_preview: &str) {}
    async fn request_approval(
        &self,
        request: ApprovalRequest,
    ) -> Result<ApprovalDecision, TurnFailure>;
    fn is_cancelled(&self) -> bool;
}

pub struct TurnContext {
    pub session_id: String,
    pub turn_id: String,
    pub input_id: String,
    pub user_text: String,
    pub cwd: PathBuf,
    pub history: Vec<ChatMessage>,
    pub sink: Arc<dyn TurnSink>,
    pub cancel: Arc<CancelFlag>,
}

#[async_trait]
pub trait TurnExecutor: Send + Sync {
    fn model_name(&self) -> String;
    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure>;
}

const MVP_SYSTEM_PROMPT: &str =
    "You are the AI assistant for the aish shell. Answer the user's request directly and concisely. Use the provided tools when the task requires inspecting or changing the workspace.";

pub struct LlmExecutor {
    config_path: Option<PathBuf>,
    snapshots: Mutex<HashMap<String, SessionSnapshots>>,
}

impl LlmExecutor {
    /// Load config at daemon startup only to validate it; each turn reloads the
    /// effective config so a setup wizard or config edit takes effect without
    /// restarting the shared daemon.
    pub fn from_config_path(config_path: Option<PathBuf>) -> Self {
        Self {
            config_path,
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    fn load_config(&self) -> Result<ConfigModel, String> {
        aish_config::ConfigLoader::load(self.config_path.as_deref())
            .map_err(|error| format!("config load failed: {error}"))
    }

    fn snapshot_store(&self, session_id: &str) -> SessionSnapshots {
        let mut stores = self
            .snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            stores
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(aish_tools::fs::SnapshotStore::new()))),
        )
    }
}

enum TurnEvent {
    Delta {
        delta: String,
        accumulated: String,
    },
    ToolStarted {
        tool: String,
        args_preview: String,
    },
    ToolCompleted {
        tool: String,
        ok: bool,
        output_preview: String,
    },
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...(truncated)");
    out
}

fn user_turn_message(user_text: &str, cwd: &std::path::Path) -> ChatMessage {
    let parts = vec![
        ContentBlock::Text {
            text: format!(
                "<environment>\nworking directory: {}\n</environment>",
                cwd.display()
            ),
        },
        ContentBlock::Text {
            text: format!("<task>\n{user_text}\n</task>"),
        },
    ];
    ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(parts)),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    }
}

#[async_trait]
impl TurnExecutor for LlmExecutor {
    fn model_name(&self) -> String {
        self.load_config()
            .map(|config| config.model)
            .unwrap_or_else(|_| "unconfigured".into())
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        let config = self.load_config().map_err(TurnFailure::failed)?;
        if config.model.trim().is_empty() {
            return Err(TurnFailure::failed("model is not configured"));
        }
        if config.api_key.trim().is_empty() {
            return Err(TurnFailure::failed("api_key is not configured"));
        }
        let daemon_handle = tokio::runtime::Handle::try_current()
            .map_err(|_| TurnFailure::failed("daemon turn must run inside the tokio runtime"))?;
        let snapshots = self.snapshot_store(&ctx.session_id);
        // The tool loop and its synchronous confirmation callback must not
        // block the daemon's async runtime (which serves approval replies).
        tokio::task::spawn_blocking(move || {
            run_blocking_turn(config, ctx, snapshots, daemon_handle)
        })
        .await
        .map_err(|error| TurnFailure::failed(format!("turn task failed: {error}")))?
    }
}

fn run_blocking_turn(
    config: ConfigModel,
    ctx: TurnContext,
    snapshots: SessionSnapshots,
    daemon_handle: tokio::runtime::Handle,
) -> Result<TurnOutcome, TurnFailure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| TurnFailure::failed(format!("turn runtime: {error}")))?;
    runtime.block_on(run_turn(config, ctx, snapshots, daemon_handle))
}

async fn run_turn(
    config: ConfigModel,
    ctx: TurnContext,
    snapshots: SessionSnapshots,
    daemon_handle: tokio::runtime::Handle,
) -> Result<TurnOutcome, TurnFailure> {
    let mut session = LlmSession::new(
        &config.api_base,
        &config.api_key,
        &config.model,
        Some(config.temperature),
        config.max_tokens,
    );
    session.set_opencode_session_id(format!("ses_{}", ctx.session_id));

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<TurnEvent>();
    let event_tx_cb = event_tx.clone();
    session.set_event_callback(Arc::new(move |event| {
        match event.event_type {
            LlmEventType::ContentDelta => {
                let delta = event
                    .data
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let accumulated = event
                    .data
                    .get("accumulated")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let _ = event_tx_cb.send(TurnEvent::Delta { delta, accumulated });
            }
            LlmEventType::ToolExecutionStart => {
                let tool = event
                    .data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let args_preview = event
                    .data
                    .get("tool_args")
                    .map(|args| truncate_preview(&args.to_string(), 512))
                    .unwrap_or_default();
                let _ = event_tx_cb.send(TurnEvent::ToolStarted { tool, args_preview });
            }
            LlmEventType::ToolExecutionEnd => {
                let tool = event
                    .data
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let ok = event
                    .data
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let output_preview = event
                    .data
                    .get("output_preview")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let _ = event_tx_cb.send(TurnEvent::ToolCompleted {
                    tool,
                    ok,
                    output_preview: truncate_preview(&output_preview, 1024),
                });
            }
            _ => {}
        }
        None
    }));

    let sink = Arc::clone(&ctx.sink);
    let forwarder = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            match event {
                TurnEvent::Delta { delta, accumulated } => {
                    sink.emit_delta(&delta, &accumulated).await
                }
                TurnEvent::ToolStarted { tool, args_preview } => {
                    sink.emit_tool_started(&tool, &args_preview).await
                }
                TurnEvent::ToolCompleted {
                    tool,
                    ok,
                    output_preview,
                } => sink.emit_tool_completed(&tool, ok, &output_preview).await,
            }
        }
    });

    let cancel = Arc::clone(&ctx.cancel);
    let token = session.cancellation_token_arc();
    let watcher = tokio::spawn(async move {
        cancel.cancelled().await;
        loop {
            token.cancel();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    // Give the tool loop a real session working directory. The tools share
    // the daemon process, so their relative-path resolution is bound to each
    // ToolSlots::working_dir instead of changing the process cwd.
    let policy = aish_security::load_policy(None);
    let scanner = aish_security::SecurityManager::new(policy.clone())
        .secret_scanner()
        .clone();
    let memory: aish_memory::SharedMemoryManager = Arc::new(Mutex::new(
        aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path()).ok(),
    ));
    let slots = aish_tools::build::ToolSlots {
        policy: Some(Arc::new(Mutex::new(Some(policy)))),
        snapshots: Some(Arc::clone(&snapshots)),
        memory: Some(aish_tools::MemoryWiring {
            mm: memory,
            session_uuid: Some(ctx.session_id.clone()),
            audit_host: None,
            scanner: Some(scanner),
        }),
        working_dir: Some(ctx.cwd.clone()),
        ..aish_tools::build::ToolSlots::default()
    };
    for tool in
        aish_tools::build::build_tools(&config, &slots, aish_tools::build::ToolProfile::Worker)
    {
        session.register_tool(tool);
    }

    let approval_sink = Arc::clone(&ctx.sink);
    let approval_handle = daemon_handle.clone();
    session.set_confirmation_callback(Arc::new(move |preflight| {
        use aish_llm::ApprovalChoice;
        let request = ApprovalRequest {
            kind: "approval".to_string(),
            payload: json!({
                "tool": preflight.tool_name,
                "target": preflight.target,
                "message": preflight.message,
                "mode": format!("{:?}", preflight.mode),
            }),
        };
        let sink = Arc::clone(&approval_sink);
        let (tx, rx) = std::sync::mpsc::channel();
        approval_handle.spawn(async move {
            let decision = sink.request_approval(request).await;
            let _ = tx.send(decision);
        });
        match rx.recv() {
            Ok(Ok(ApprovalDecision::Approve)) => ApprovalChoice::Once,
            _ => ApprovalChoice::Deny,
        }
    }));

    let user_msg = user_turn_message(&ctx.user_text, &ctx.cwd);
    let max_turns = match config.supervisor.max_turns {
        0 => aish_config::DEFAULT_SUPERVISOR_MAX_TURNS,
        turns => turns.max(2),
    };
    let loop_config = ToolLoopConfig {
        max_turns,
        system_message: Some(MVP_SYSTEM_PROMPT.to_string()),
        prompt_context: PromptContext::MainChat,
        stream: true,
        ..ToolLoopConfig::default()
    };
    let outcome = run_tool_loop_until_done(&session, &user_msg, &ctx.history, &loop_config).await;

    drop(session);
    drop(event_tx);
    watcher.abort();
    let _ = forwarder.await;

    if ctx.cancel.is_cancelled() || outcome.status == LoopStatus::Cancelled {
        return Err(TurnFailure::cancelled("cancelled"));
    }
    match outcome.status {
        LoopStatus::Complete => Ok(TurnOutcome { text: outcome.text }),
        LoopStatus::Incomplete => Err(TurnFailure::failed(aish_llm::incomplete_summary(
            loop_config.max_turns,
            &outcome.text,
        ))),
        LoopStatus::Cancelled => Err(TurnFailure::cancelled("cancelled")),
        LoopStatus::Fatal => Err(TurnFailure::failed(
            outcome
                .error
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "daemon turn failed".to_string()),
        )),
    }
}
