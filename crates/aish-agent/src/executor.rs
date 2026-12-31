use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use aish_config::ConfigModel;
use aish_llm::{
    run_tool_loop_until_done, ChatMessage, ContentBlock, ImageUrlContent, LlmSession, LoopStatus,
    MessageContent, PromptContext, ToolLoopConfig,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::event_map::{approval_request_payload, MappedLlmEvent};
use crate::image::image_data_url;
use crate::protocol::{ApprovalDecision, SessionApprovalInfo, SessionApprovalKind, TurnUsage};

/// Shared per-session snapshot stores so `undo_edit` can see edits recorded by
/// an earlier turn in the same daemon-owned session.
type SessionSnapshots = aish_tools::fs::SharedSnapshotStore;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
static UNAME_INFO: LazyLock<String> = LazyLock::new(|| {
    std::process::Command::new("uname")
        .arg("-a")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
});
static BASIC_ENV_INFO: LazyLock<String> = LazyLock::new(|| {
    let mut parts = Vec::new();
    for (program, label) in [("apt", "APT"), ("dnf", "DNF"), ("pacman", "Pacman")] {
        if let Ok(output) = std::process::Command::new(program)
            .arg("--version")
            .output()
        {
            if output.status.success() {
                if let Some(line) = String::from_utf8_lossy(&output.stdout).lines().next() {
                    parts.push(format!("{label}: {line}"));
                }
            }
        }
    }
    parts.join("\n")
});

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
pub struct InteractionRequest {
    pub kind: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub text: String,
    pub messages: Vec<ChatMessage>,
    pub usage: TurnUsage,
}

#[derive(Debug, Clone)]
pub struct TurnFailure {
    pub message: String,
    pub cancelled: bool,
    pub messages: Vec<ChatMessage>,
    pub usage: TurnUsage,
}

impl TurnFailure {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
            messages: Vec::new(),
            usage: TurnUsage::default(),
        }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: true,
            messages: Vec::new(),
            usage: TurnUsage::default(),
        }
    }

    pub fn with_turn_data(mut self, messages: Vec<ChatMessage>, usage: TurnUsage) -> Self {
        self.messages = messages;
        self.usage = usage;
        self
    }
}

#[async_trait]
pub trait TurnSink: Send + Sync {
    async fn emit_mapped_event(&self, event: MappedLlmEvent);
    async fn request_approval(
        &self,
        request: ApprovalRequest,
    ) -> Result<ApprovalDecision, TurnFailure>;
    async fn request_interaction(&self, request: InteractionRequest) -> Result<Value, TurnFailure>;
}

pub struct TurnContext {
    pub session_id: String,
    pub turn_id: String,
    pub input_id: String,
    pub user_text: String,
    pub images: Vec<String>,
    pub cwd: PathBuf,
    pub model: String,
    pub api_base: Option<String>,
    pub history: Vec<ChatMessage>,
    pub sink: Arc<dyn TurnSink>,
    pub cancel: Arc<CancelFlag>,
}

#[async_trait]
pub trait TurnExecutor: Send + Sync {
    fn model_name(&self) -> String;
    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure>;

    /// Path to the user configuration file this executor reads, when it does
    /// not use the default location.
    fn config_path(&self) -> Option<PathBuf> {
        None
    }

    /// Remembered approvals for one daemon-owned session.
    fn session_approvals(&self, _session_id: &str) -> Vec<SessionApprovalInfo> {
        Vec::new()
    }

    /// Forget remembered approvals for one session; returns how many were
    /// cleared.
    fn clear_session_approvals(&self, _session_id: &str) -> usize {
        0
    }

    /// Drop executor-side per-session state when a session is deleted.
    fn cleanup_session(&self, _session_id: &str) {}
}

pub struct LlmExecutor {
    config_path: Option<PathBuf>,
    snapshots: Mutex<HashMap<String, SessionSnapshots>>,
    approval_memories: Mutex<HashMap<String, Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>>>>,
}

impl LlmExecutor {
    /// Load config at daemon startup only to validate it; each turn reloads the
    /// effective config so a setup wizard or config edit takes effect without
    /// restarting the shared daemon.
    pub fn from_config_path(config_path: Option<PathBuf>) -> Self {
        Self {
            config_path,
            snapshots: Mutex::new(HashMap::new()),
            approval_memories: Mutex::new(HashMap::new()),
        }
    }

    fn load_config(&self) -> Result<ConfigModel, String> {
        aish_config::ConfigLoader::load(self.config_path.as_deref())
            .map_err(|error| format!("config load failed: {error}"))
    }

    fn approval_memory(
        &self,
        session_id: &str,
    ) -> Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>> {
        let mut memories = self
            .approval_memories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            memories.entry(session_id.to_string()).or_insert_with(|| {
                Arc::new(parking_lot::Mutex::new(aish_llm::ApprovalMemory::new()))
            }),
        )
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

fn resolve_turn_config(
    mut config: ConfigModel,
    requested_model: &str,
    requested_api_base: Option<&str>,
) -> Result<ConfigModel, String> {
    let model = requested_model.trim();
    let model = if model.is_empty() {
        config.model.trim().to_string()
    } else {
        model.to_string()
    };
    if model.is_empty() {
        return Err("model is not configured".to_string());
    }
    let primary_base = config.api_base.trim().to_string();
    let requested_base = requested_api_base
        .map(str::trim)
        .filter(|base| !base.is_empty())
        .map(str::to_string);

    if model == config.model.trim()
        && requested_base
            .as_deref()
            .is_none_or(|base| base == primary_base.as_str())
    {
        return Ok(config);
    }

    if let Some(base) = requested_base.as_deref() {
        if base == primary_base.as_str() {
            config.model = model;
            return Ok(config);
        }
        let Some(account) = config.api_accounts.iter().find(|account| {
            !account.disabled
                && account
                    .api_base
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|candidate| candidate == base)
        }) else {
            return Err(format!(
                "no credentials configured for api_base {base} (model {model})"
            ));
        };
        config.model = account.model.clone().unwrap_or(model);
        config.api_base = base.to_string();
        config.api_key = account.api_key.clone();
        return Ok(config);
    }

    if let Some(account) = config.api_accounts.iter().find(|account| {
        !account.disabled
            && (account.model.as_deref() == Some(model.as_str()) || account.name == model)
    }) {
        config.model = account.model.clone().unwrap_or(model);
        if let Some(base) = &account.api_base {
            config.api_base = base.clone();
        }
        config.api_key = account.api_key.clone();
        return Ok(config);
    }

    // OpenAI-compatible endpoints let clients pick another model on the same
    // configured endpoint; keep the primary endpoint/key and override the name.
    config.model = model;
    Ok(config)
}

fn usage_delta(
    before: &aish_llm::usage::TokenStats,
    after: &aish_llm::usage::TokenStats,
) -> TurnUsage {
    TurnUsage {
        input_tokens: after.total_input.saturating_sub(before.total_input),
        output_tokens: after.total_output.saturating_sub(before.total_output),
        cached_tokens: after.cached_input.saturating_sub(before.cached_input),
        requests: after.request_count.saturating_sub(before.request_count),
    }
}

fn uname_info() -> String {
    UNAME_INFO.clone()
}

fn basic_env_info() -> String {
    BASIC_ENV_INFO.clone()
}

fn output_language(config: &ConfigModel) -> String {
    let code = config
        .output_language
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let locale = std::env::var("LANG").unwrap_or_else(|_| "en_US.UTF-8".to_string());
            locale.split('.').next().unwrap_or("en").to_string()
        });
    let primary = code.to_lowercase();
    let primary = primary.split(['_', '-']).next().unwrap_or("en");
    match primary {
        "zh" => "Chinese".to_string(),
        "ja" => "Japanese".to_string(),
        "ko" => "Korean".to_string(),
        "fr" => "French".to_string(),
        "de" => "German".to_string(),
        "es" => "Spanish".to_string(),
        "ru" => "Russian".to_string(),
        _ => code,
    }
}

fn temporal_context() -> aish_prompts::TemporalContext {
    let now = chrono::Local::now();
    aish_prompts::TemporalContext {
        local_date: now.format("%Y-%m-%d").to_string(),
        local_time: now.format("%H:%M").to_string(),
        tz_name: None,
        utc_offset: format!("UTC{}", now.format("%:z")),
        utc_time: now
            .with_timezone(&chrono::Utc)
            .format("%Y-%m-%dT%H:%MZ")
            .to_string(),
    }
}

fn system_prompt(config: &ConfigModel, cwd: &str) -> (String, String) {
    let prompts_dir = aish_config::ConfigLoader::config_dir().join("prompts");
    let mut manager = aish_prompts::PromptManager::new(prompts_dir);
    manager.load_all();
    let whoami = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string());
    let os_info = format!(
        "{} {} ({})",
        std::env::consts::OS,
        std::env::consts::FAMILY,
        std::env::consts::ARCH
    );
    let core = manager.render_static_core(
        &uname_info(),
        &whoami,
        &os_info,
        &basic_env_info(),
        &output_language(config),
    );
    let env = manager.render_env_block(cwd, Some(&temporal_context()));
    (core, env)
}

fn user_turn_message(
    text: &str,
    images: &[String],
    env_block: &str,
    turn_blocks: &[String],
) -> Result<ChatMessage, String> {
    let mut blocks = vec![ContentBlock::Text {
        text: format!("<environment>\n{}\n</environment>", env_block.trim()),
    }];
    for block in turn_blocks {
        blocks.push(ContentBlock::Text {
            text: block.clone(),
        });
    }
    blocks.push(ContentBlock::Text {
        text: format!("<task>\n{text}\n</task>"),
    });
    for path in images {
        blocks.push(ContentBlock::ImageUrl {
            image_url: ImageUrlContent {
                url: image_data_url(path)?,
            },
        });
    }
    Ok(ChatMessage {
        role: "user".into(),
        content: Some(MessageContent::Blocks(blocks)),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
        cache_control: None,
    })
}

fn parse_ask_user_response(value: &Value) -> aish_tools::ask_user::AskUserResponse {
    use aish_tools::ask_user::AskUserResponse;
    if value
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return AskUserResponse::Cancelled;
    }
    if let Some(text) = value
        .get("text")
        .or_else(|| value.get("answer"))
        .and_then(Value::as_str)
    {
        return AskUserResponse::Text(text.to_string());
    }
    let selected = value.get("selected").unwrap_or(value);
    let selected_value = selected
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if selected_value.is_empty() {
        AskUserResponse::Cancelled
    } else {
        AskUserResponse::Selected {
            value: selected_value.to_string(),
            label: selected
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or(selected_value)
                .to_string(),
            description: selected
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string),
        }
    }
}

fn ask_user_payload(request: &aish_tools::ask_user::AskUserRequest) -> Value {
    json!({
        "request_id": Value::Null,
        "kind": "ask_user",
        "title": request.title,
        "prompt": request.prompt,
        "options": request
            .options
            .iter()
            .map(|option| json!({
                "value": option.value,
                "label": option.label,
                "description": option.description,
                "recommended": option.recommended,
            }))
            .collect::<Vec<_>>(),
        "default": request.default,
        "placeholder": request.placeholder,
        "allow_freeform_input": request.allow_freeform_input,
        "required": request.required,
        "allow_cancel": request.allow_cancel,
        "min_length": request.min_length,
    })
}

#[async_trait]
impl TurnExecutor for LlmExecutor {
    fn model_name(&self) -> String {
        self.load_config()
            .map(|config| config.model)
            .unwrap_or_else(|_| "unconfigured".into())
    }

    fn config_path(&self) -> Option<PathBuf> {
        self.config_path.clone()
    }

    fn session_approvals(&self, session_id: &str) -> Vec<SessionApprovalInfo> {
        let memory = self
            .approval_memories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned();
        let Some(memory) = memory else {
            return Vec::new();
        };
        let memory = memory.lock();
        let mut approvals: Vec<SessionApprovalInfo> = memory
            .command_entries()
            .into_iter()
            .map(|(host, command)| SessionApprovalInfo {
                kind: SessionApprovalKind::Command,
                tool: None,
                host: Some(host),
                target: command,
            })
            .collect();
        approvals.extend(memory.target_entries().into_iter().map(|(tool, target)| {
            SessionApprovalInfo {
                kind: SessionApprovalKind::Target,
                tool: Some(tool),
                host: None,
                target,
            }
        }));
        approvals
    }

    fn clear_session_approvals(&self, session_id: &str) -> usize {
        let memory = self
            .approval_memories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned();
        let Some(memory) = memory else {
            return 0;
        };
        let mut memory = memory.lock();
        let cleared = memory.len();
        memory.clear();
        cleared
    }

    fn cleanup_session(&self, session_id: &str) {
        self.approval_memories
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        self.snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    async fn run(&self, ctx: TurnContext) -> Result<TurnOutcome, TurnFailure> {
        let config = self.load_config().map_err(TurnFailure::failed)?;
        let config = resolve_turn_config(config, &ctx.model, ctx.api_base.as_deref())
            .map_err(TurnFailure::failed)?;
        if config.api_key.trim().is_empty() {
            return Err(TurnFailure::failed("api_key is not configured"));
        }
        let daemon_handle = tokio::runtime::Handle::try_current()
            .map_err(|_| TurnFailure::failed("daemon turn must run inside the tokio runtime"))?;
        let snapshots = self.snapshot_store(&ctx.session_id);
        let approval_memory = self.approval_memory(&ctx.session_id);
        tokio::task::spawn_blocking(move || {
            run_blocking_turn(config, ctx, snapshots, approval_memory, daemon_handle)
        })
        .await
        .map_err(|error| TurnFailure::failed(format!("turn task failed: {error}")))?
    }
}

fn run_blocking_turn(
    config: ConfigModel,
    ctx: TurnContext,
    snapshots: SessionSnapshots,
    approval_memory: Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>>,
    daemon_handle: tokio::runtime::Handle,
) -> Result<TurnOutcome, TurnFailure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| TurnFailure::failed(format!("turn runtime: {error}")))?;
    runtime.block_on(run_turn(
        config,
        ctx,
        snapshots,
        approval_memory,
        daemon_handle,
    ))
}

async fn run_turn(
    config: ConfigModel,
    ctx: TurnContext,
    snapshots: SessionSnapshots,
    approval_memory: Arc<parking_lot::Mutex<aish_llm::ApprovalMemory>>,
    daemon_handle: tokio::runtime::Handle,
) -> Result<TurnOutcome, TurnFailure> {
    let mut session = LlmSession::new(
        &config.api_base,
        &config.api_key,
        &config.model,
        Some(config.temperature),
        config.max_tokens,
    );
    session.set_context_budget_policy(aish_llm::context_budget_policy_from_config(&config));
    session.set_opencode_session_id(format!("ses_{}", ctx.session_id));
    session.set_approval_memory(approval_memory);

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<MappedLlmEvent>();
    let event_tx_cb = event_tx.clone();
    session.set_event_callback(Arc::new(move |event| {
        if let Some(mapped) = MappedLlmEvent::from_llm_event(&event) {
            let _ = event_tx_cb.send(mapped);
        }
        None
    }));

    let sink = Arc::clone(&ctx.sink);
    let forwarder = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            sink.emit_mapped_event(event).await;
        }
    });

    let cancel = Arc::clone(&ctx.cancel);
    let token = session.cancellation_token_arc();
    let cancel_token = Arc::clone(&token);
    let watcher = tokio::spawn(async move {
        cancel.cancelled().await;
        loop {
            cancel_token.cancel();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    let policy = aish_security::load_policy(None);
    let scanner = aish_security::SecurityManager::new(policy.clone())
        .secret_scanner()
        .clone();
    session.set_tool_output_scanner(scanner.clone());
    let audit_db_path = config.session_db_path.as_deref().map(PathBuf::from);
    if let Ok(audit) = aish_session::AuditStore::open(audit_db_path.as_deref()) {
        let audit_scanner = scanner.clone();
        let redactor: Arc<dyn Fn(&str) -> String + Send + Sync> =
            Arc::new(move |text: &str| aish_security::secret::redact_secrets(text, &audit_scanner));
        let host = std::env::var("HOSTNAME").ok();
        session.set_audit_context(
            Arc::new(audit) as Arc<dyn aish_core::AuditSink>,
            Some(redactor),
            ctx.session_id.clone(),
            std::env::var("USER").ok(),
            Some(Arc::new(Mutex::new(host))),
        );
    }
    let memory: aish_memory::SharedMemoryManager = Arc::new(Mutex::new(
        aish_memory::MemoryManager::new(aish_memory::MemoryManager::default_path()).ok(),
    ));
    let memory_wiring = aish_tools::MemoryWiring {
        mm: Arc::clone(&memory),
        session_uuid: Some(ctx.session_id.clone()),
        audit_host: std::env::var("HOSTNAME").ok(),
        scanner: Some(scanner.clone()),
    };

    // ask_user is a synchronous tool callback; bridge it to the async daemon
    // interaction service with a bounded wait.
    let ask_sink = Arc::clone(&ctx.sink);
    let ask_handle = daemon_handle.clone();
    let ask_runtime: aish_tools::ask_user::AskUserRuntime =
        Arc::new(move |request: &aish_tools::ask_user::AskUserRequest| -> io::Result<aish_tools::ask_user::AskUserResponse> {
            let payload = ask_user_payload(request);
            let interaction = InteractionRequest {
                kind: "ask_user".to_string(),
                payload,
            };
            let sink = Arc::clone(&ask_sink);
            let (tx, rx) = std::sync::mpsc::channel();
            ask_handle.spawn(async move {
                let _ = tx.send(sink.request_interaction(interaction).await);
            });
            match rx.recv_timeout(APPROVAL_TIMEOUT) {
                Ok(Ok(value)) => Ok(parse_ask_user_response(&value)),
                Ok(Err(error)) => Err(io::Error::other(error.message)),
                Err(_) => Ok(aish_tools::ask_user::AskUserResponse::Cancelled),
            }
        });

    let policy_slot: aish_tools::bash::PolicySlot = Arc::new(Mutex::new(Some(policy.clone())));
    let slots = aish_tools::build::ToolSlots {
        pty: None,
        policy: Some(policy_slot),
        vault: None,
        snapshots: Some(Arc::clone(&snapshots)),
        ask_user: Some(ask_runtime),
        cancel: Some(Arc::clone(&token)),
        memory: Some(memory_wiring.clone()),
        working_dir: Some(ctx.cwd.clone()),
    };

    let cwd_string = ctx.cwd.to_string_lossy().into_owned();
    let cwd_for_approval = ctx.cwd.clone();
    for tool in
        aish_tools::build::build_tools(&config, &slots, aish_tools::build::ToolProfile::Worker)
    {
        session.register_tool(tool);
    }

    // Skills: load once per turn and expose the live catalog to both the model
    // context and the SkillTool.
    let mut skill_manager = aish_skills::SkillManager::new();
    let _ = skill_manager.load_all_skills();
    let skill_descriptions: Vec<String> = skill_manager
        .list_skills()
        .iter()
        .filter(|skill| !skill.quarantined)
        .map(|skill| {
            format!(
                "## {}\n{}\nPath: {}",
                skill.metadata.name, skill.metadata.description, skill.file_path
            )
        })
        .collect();
    let skill_manager = Arc::new(Mutex::new(skill_manager));
    let lookup_manager = Arc::clone(&skill_manager);
    let lookup = Box::new(move |name: &str| {
        let manager = lookup_manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .get_skill(name)
            .filter(|skill| !skill.quarantined)
            .map(|skill| aish_tools::SkillInfo {
                name: skill.metadata.name.clone(),
                content: skill.content.clone(),
                description: skill.metadata.description.clone(),
                base_dir: skill.base_dir.clone(),
                context: skill.metadata.context,
                agent: skill.metadata.agent.clone(),
                allowed_tools: skill.metadata.allowed_tools.clone(),
                quarantined: skill.quarantined,
            })
    });
    let list_manager = Arc::clone(&skill_manager);
    let list = Box::new(move || {
        let manager = list_manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .list_skills()
            .iter()
            .filter(|skill| !skill.quarantined)
            .map(|skill| skill.metadata.name.clone())
            .collect()
    });
    session.register_tool(Box::new(aish_tools::SkillTool::new(lookup, list)));
    session.register_tool(Box::new(aish_tools::AgentTool::new()));
    let registry_configs: Vec<aish_skills::registry::RegistryConfig> = config
        .skills
        .registries
        .iter()
        .map(|registry| aish_skills::registry::RegistryConfig {
            name: registry.name.clone(),
            registry_type: registry.registry_type.clone(),
            enabled: registry.enabled,
            url: registry.url.clone(),
        })
        .collect();
    session.register_tool(Box::new(aish_tools::SkillSearchTool::new(
        registry_configs.clone(),
    )));
    session.register_tool(Box::new(aish_tools::SkillInstallTool::new(
        registry_configs,
    )));
    session.register_tool(Box::new(aish_tools::SkillTrustTool));

    let (mcp_settings, _warnings) = aish_mcp::resolve_settings(&config.mcp);
    let mcp_manager = if mcp_settings.is_inactive() {
        None
    } else {
        let manager = aish_mcp::McpManager::new(mcp_settings);
        for tool in aish_mcp::gateway_tools(&manager) {
            session.register_tool(tool);
        }
        Some(manager)
    };

    let approval_sink = Arc::clone(&ctx.sink);
    let approval_handle = daemon_handle.clone();
    session.set_confirmation_callback(Arc::new(move |preflight| {
        let request = ApprovalRequest {
            kind: "tool".to_string(),
            payload: approval_request_payload(preflight, Some(&cwd_for_approval)),
        };
        let sink = Arc::clone(&approval_sink);
        let (tx, rx) = std::sync::mpsc::channel();
        approval_handle.spawn(async move {
            let decision = sink.request_approval(request).await;
            let _ = tx.send(decision);
        });
        match rx.recv_timeout(APPROVAL_TIMEOUT) {
            Ok(Ok(decision)) => map_daemon_approval_decision(decision, preflight.rememberable),
            _ => aish_llm::ApprovalChoice::Deny,
        }
    }));

    // Prompt assembly: static system core + persisted history + current user
    // tail carrying the observation and turn-local context blocks. Dynamic
    // blocks must never be inserted into the middle of history.
    let (system_message, env_block) = system_prompt(&config, &cwd_string);
    let context_messages = ctx.history;
    let mut turn_blocks: Vec<String> = Vec::new();
    let instruction_limits = aish_prompts::project_instructions::ProjectInstructionsLimits {
        enabled: config.project_instructions.enabled,
        max_file_bytes: config.project_instructions.max_file_bytes,
        max_total_bytes: config.project_instructions.max_total_bytes,
    };
    let instructions = aish_prompts::project_instructions::discover(&ctx.cwd, &instruction_limits);
    let rendered_instructions = instructions.rendered();
    if !rendered_instructions.trim().is_empty() {
        turn_blocks.push(format!(
            "<project-instructions>\n{}\n</project-instructions>",
            rendered_instructions
        ));
    }
    if !skill_descriptions.is_empty() {
        turn_blocks.push(format!(
            "<available-skills>\n{}\n</available-skills>",
            skill_descriptions.join("\n\n")
        ));
    }
    if config.skills.auto_search {
        turn_blocks.push(
            "<skill-marketplace>\nUse skill_search only when the user explicitly asks for an aish skill or the task genuinely needs a declarable skill; install is quarantined until reviewed, then trust after review via a skill-vetter sub-agent.\n</skill-marketplace>".to_string(),
        );
    }
    let memory_config = config.memory.clone().unwrap_or_default();
    if memory_config.auto_recall {
        let recalled: Vec<String> = {
            let mut guard = memory.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut() {
                Some(manager) => manager
                    .recall(&ctx.user_text, memory_config.recall_limit)
                    .into_iter()
                    .map(|entry| format!("- [{:?}] {}", entry.category, entry.content))
                    .collect(),
                None => Vec::new(),
            }
        };
        if !recalled.is_empty() {
            let budget = memory_config.recall_token_budget.max(1) * 4;
            let mut text = recalled.join("\n");
            if text.len() > budget {
                let mut end = budget;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            turn_blocks.push(format!(
                "<long-term-memory source=\"recall\">\n{}\n</long-term-memory>",
                text
            ));
        }
    }

    let user_msg = match user_turn_message(&ctx.user_text, &ctx.images, &env_block, &turn_blocks) {
        Ok(message) => message,
        Err(error) => {
            return Err(TurnFailure::failed(error));
        }
    };
    let max_turns = match config.supervisor.max_turns {
        0 => aish_config::DEFAULT_SUPERVISOR_MAX_TURNS,
        turns => turns.max(2),
    };
    let loop_config = ToolLoopConfig {
        max_turns,
        system_message: Some(system_message),
        prompt_context: PromptContext::MainChat,
        stream: true,
        ..ToolLoopConfig::default()
    };

    let stats_before = session.token_stats();
    let outcome =
        run_tool_loop_until_done(&session, &user_msg, &context_messages, &loop_config).await;
    let stats_after = session.token_stats();
    let usage = usage_delta(&stats_before, &stats_after);

    drop(session);
    drop(event_tx);
    watcher.abort();
    let _ = forwarder.await;
    if let Some(manager) = mcp_manager {
        let _ = manager.shutdown().await;
    }

    if ctx.cancel.is_cancelled() {
        return Err(TurnFailure::cancelled("cancelled").with_turn_data(outcome.new_messages, usage));
    }
    match outcome.status {
        LoopStatus::Complete => Ok(TurnOutcome {
            text: outcome.text,
            messages: outcome.new_messages,
            usage,
        }),
        LoopStatus::Incomplete => Err(TurnFailure::failed(aish_llm::incomplete_summary(
            loop_config.max_turns,
            &outcome.text,
        ))
        .with_turn_data(outcome.new_messages, usage)),
        LoopStatus::Cancelled => {
            Err(TurnFailure::cancelled("cancelled").with_turn_data(outcome.new_messages, usage))
        }
        LoopStatus::Fatal => Err(TurnFailure::failed(
            outcome
                .error
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "daemon turn failed".to_string()),
        )
        .with_turn_data(outcome.new_messages, usage)),
    }
}

/// Map an external approval decision. `RememberSession` is only honored when
/// the preflight confirmation is rememberable; plain shell confirmations fall
/// back to a one-shot allow.
fn map_daemon_approval_decision(
    decision: ApprovalDecision,
    rememberable: bool,
) -> aish_llm::ApprovalChoice {
    use aish_llm::ApprovalChoice;
    match decision {
        ApprovalDecision::Approve => ApprovalChoice::Once,
        ApprovalDecision::RememberSession if rememberable => ApprovalChoice::RememberSession,
        ApprovalDecision::RememberSession => ApprovalChoice::Once,
        ApprovalDecision::ReplyToAi => ApprovalChoice::ReplyToAi,
        _ => ApprovalChoice::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_remember_session_is_downgraded_for_non_rememberable_confirmations() {
        use aish_llm::ApprovalChoice;
        assert_eq!(
            map_daemon_approval_decision(ApprovalDecision::RememberSession, true),
            ApprovalChoice::RememberSession
        );
        assert_eq!(
            map_daemon_approval_decision(ApprovalDecision::RememberSession, false),
            ApprovalChoice::Once
        );
        assert_eq!(
            map_daemon_approval_decision(ApprovalDecision::Approve, false),
            ApprovalChoice::Once
        );
        assert_eq!(
            map_daemon_approval_decision(ApprovalDecision::ReplyToAi, false),
            ApprovalChoice::ReplyToAi
        );
        assert_eq!(
            map_daemon_approval_decision(ApprovalDecision::Deny, true),
            ApprovalChoice::Deny
        );
    }

    fn test_config() -> ConfigModel {
        ConfigModel {
            model: "primary-model".into(),
            api_base: "https://primary.example/v1".into(),
            api_key: "primary-key".into(),
            api_accounts: vec![aish_config::ApiAccountConfig {
                name: "Alt".into(),
                api_key: "alt-key".into(),
                api_base: Some("https://alt.example/v1".into()),
                model: Some("alt-model".into()),
                weight: 1,
                disabled: false,
            }],
            ..ConfigModel::default()
        }
    }

    #[test]
    fn turn_config_resolves_primary_and_account_models() {
        let primary = resolve_turn_config(test_config(), "", None).unwrap();
        assert_eq!(primary.model, "primary-model");
        let same_endpoint = resolve_turn_config(test_config(), "other-model", None).unwrap();
        assert_eq!(same_endpoint.model, "other-model");
        assert_eq!(same_endpoint.api_key, "primary-key");
        let account = resolve_turn_config(test_config(), "alt-model", None).unwrap();
        assert_eq!(account.api_key, "alt-key");
        assert_eq!(account.api_base, "https://alt.example/v1");
        let by_base = resolve_turn_config(
            test_config(),
            "override-model",
            Some("https://alt.example/v1"),
        )
        .unwrap();
        assert_eq!(by_base.api_key, "alt-key");
        assert!(
            resolve_turn_config(test_config(), "x", Some("https://unknown.example/v1")).is_err()
        );
    }

    #[test]
    fn user_turn_message_keeps_dynamic_context_before_task() {
        let message = user_turn_message(
            "fix it",
            &[],
            "cwd: /work",
            &["<project-instructions>\nrule\n</project-instructions>".to_string()],
        )
        .unwrap();
        let MessageContent::Blocks(blocks) = message.content.unwrap() else {
            panic!("expected text blocks");
        };
        let texts: Vec<String> = blocks
            .into_iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 3);
        assert!(texts[0].starts_with("<environment>"));
        assert!(texts[1].starts_with("<project-instructions>"));
        assert!(texts[2].starts_with("<task>"));
        assert!(texts[2].contains("fix it"));
    }

    #[test]
    fn ask_user_response_parses_gui_shapes() {
        use aish_tools::ask_user::AskUserResponse;
        assert_eq!(
            parse_ask_user_response(&json!({"cancelled": true})),
            AskUserResponse::Cancelled
        );
        assert_eq!(
            parse_ask_user_response(&json!({"text": "hello"})),
            AskUserResponse::Text("hello".into())
        );
        assert_eq!(
            parse_ask_user_response(&json!({"selected": {"value": "a", "label": "A"}})),
            AskUserResponse::Selected {
                value: "a".into(),
                label: "A".into(),
                description: None,
            }
        );
    }
}
