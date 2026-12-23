use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aish_config::ConfigModel;
use aish_llm::{
    run_tool_loop_until_done, ChatMessage, LlmSession, LoopStatus, PromptContext, ToolLoopConfig,
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::protocol::ApprovalDecision;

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
    "You are the AI assistant for the aish shell. Answer the user's request directly and concisely.";

pub struct LlmExecutor {
    config_path: Option<PathBuf>,
}

impl LlmExecutor {
    /// Load config at daemon startup only to validate it; each turn reloads the
    /// effective config so a setup wizard or config edit takes effect without
    /// restarting the shared daemon.
    pub fn from_config_path(config_path: Option<PathBuf>) -> Self {
        Self { config_path }
    }

    fn load_config(&self) -> Result<ConfigModel, String> {
        aish_config::ConfigLoader::load(self.config_path.as_deref())
            .map_err(|error| format!("config load failed: {error}"))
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

        let mut session = LlmSession::new(
            &config.api_base,
            &config.api_key,
            &config.model,
            Some(config.temperature),
            config.max_tokens,
        );
        session.set_opencode_session_id(format!("ses_{}", ctx.session_id));

        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<(String, String)>();
        session.set_event_callback(Arc::new(move |event| {
            if event.event_type == aish_core::LlmEventType::ContentDelta {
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
                let _ = delta_tx.send((delta, accumulated));
            }
            None
        }));

        let sink = Arc::clone(&ctx.sink);
        let forwarder = tokio::spawn(async move {
            while let Some((delta, accumulated)) = delta_rx.recv().await {
                sink.emit_delta(&delta, &accumulated).await;
            }
        });

        let cancel = Arc::clone(&ctx.cancel);
        let token = session.cancellation_token_arc();
        let watcher = tokio::spawn(async move {
            cancel.cancelled().await;
            // Repeat the cancellation while the turn winds down: a start-time
            // reset or a late listener must never leave the session running.
            loop {
                token.cancel();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        let user_msg = ChatMessage::user(ctx.user_text.clone());
        let loop_config = ToolLoopConfig {
            max_turns: 2,
            system_message: Some(MVP_SYSTEM_PROMPT.to_string()),
            prompt_context: PromptContext::MainChat,
            stream: true,
            ..ToolLoopConfig::default()
        };
        let outcome =
            run_tool_loop_until_done(&session, &user_msg, &ctx.history, &loop_config).await;

        drop(session);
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
}
