pub use aish_core::{ApiProtocol, ReasoningEffort};

use regex::Regex;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Helper functions for serde defaults
// ---------------------------------------------------------------------------

fn default_theme() -> String {
    "dark".into()
}

pub(super) fn default_true() -> bool {
    true
}

pub(super) fn default_max_lines() -> usize {
    5
}

pub(super) fn default_max_chars() -> usize {
    100
}

pub(super) fn default_max_items() -> usize {
    10
}

fn default_max_llm_messages() -> usize {
    50
}

fn default_max_shell_messages() -> usize {
    20
}

fn default_history_size() -> usize {
    1000
}

fn default_terminal_resize_mode() -> String {
    "full".into()
}

fn default_resource_check_interval() -> u64 {
    30
}

fn default_resource_cpu_threshold() -> f64 {
    80.0
}

fn default_resource_rss_threshold() -> u64 {
    1024
}

pub(super) fn default_micro_keep_recent_messages() -> usize {
    6
}

pub(super) fn default_shell_keep_recent_commands() -> usize {
    8
}

pub(super) fn default_max_consecutive_compact_failures() -> usize {
    3
}

pub(super) fn default_summary_max_tokens() -> usize {
    4000
}

fn default_remote_danger_patterns() -> Vec<String> {
    vec![
        "^prod-".into(),
        "^prod\\.".into(),
        "^prd-".into(),
        "^prd\\.".into(),
        "-prod\\.".into(),
        "^production".into(),
        "^release-".into(),
        "^live-".into(),
    ]
}

// ---------------------------------------------------------------------------
// Sub-config modules
// ---------------------------------------------------------------------------

mod inline_completion;
mod mcp;
mod memory;
mod proactive;
mod skills;
mod supervisor;
mod ui;

pub use inline_completion::InlineCompletionConfig;
pub use mcp::{McpConfig, McpServerConfig};
pub use memory::MemoryConfig;
pub use proactive::{
    SupervisorProactiveCategories, SupervisorProactiveCategoryConfig, SupervisorProactiveConfig,
    SupervisorProactiveDepth, SupervisorProactiveMode, SupervisorQuietHours,
    SupervisorSlowJudgeConfig,
};
pub use skills::{ProjectInstructionsConfig, RegistrySource, SkillsConfig};
pub use supervisor::{
    SupervisorAutonomy, SupervisorConfig, SupervisorExploreConfig, SupervisorMode,
    SupervisorWatchConfig, SupervisorWatchItemConfig, DEFAULT_SUPERVISOR_MAX_TURNS,
};
pub use ui::{
    ContextAutoCompactConfig, OutputOffloadConfig, TerminalResizeMode, ToolArgPreviewConfig,
};

// ---------------------------------------------------------------------------
// Top-level config model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigModel {
    pub model: String,
    pub api_base: String,
    pub api_key: String,
    /// Wire protocol for the configured endpoint. `auto` keeps the historical
    /// inference from the model name and endpoint host.
    #[serde(default, skip_serializing_if = "ApiProtocol::is_auto")]
    pub api: ApiProtocol,
    pub temperature: f64,
    /// Output-token cap. `None` means "no cap", with one provider exception:
    /// OpenAI-compatible endpoints omit the field so the model's own output
    /// limit applies, while the Anthropic Messages API requires it and gets a
    /// 64k fallback. Skipped when serializing so an unset budget never
    /// reappears in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// How much internal reasoning effort the model should spend before
    /// answering. This is the "make responses faster" knob: translating to
    /// `reasoning_effort` (OpenAI-compatible), `reasoning.effort`
    /// (Responses/Codex) and `thinking` / `output_config.effort` (Anthropic).
    ///
    /// `Auto` (the default) sends no provider field at all, so an untouched
    /// config keeps the model's own default behavior.
    #[serde(default, skip_serializing_if = "ReasoningEffort::is_auto")]
    pub reasoning_effort: ReasoningEffort,
    pub prompt_theme: String,

    // Per-tool argument preview settings
    #[serde(default)]
    pub tool_arg_preview: ToolArgPreviewConfig,
    pub tool_arg_preview_max_length: usize,

    pub bash_output_offload: Option<OutputOffloadConfig>,
    pub pty_output_keep_bytes: usize,
    pub memory: Option<MemoryConfig>,
    /// Interval between live-session resource checks in the REPL. 0 disables
    /// the background check entirely (the `/live_sessions` panel still shows
    /// resources when opened). Default: 30.
    #[serde(default = "default_resource_check_interval")]
    pub pty_resource_check_interval_secs: u64,
    /// CPU percent (whole process group, 100 = one core) above which other
    /// live sessions trigger a warning in the current session. 0 disables
    /// the CPU alert. Default: 80.
    #[serde(default = "default_resource_cpu_threshold")]
    pub pty_resource_cpu_percent: f64,
    /// Resident set size in MiB above which other live sessions trigger a
    /// warning. 0 disables the memory alert. Default: 1024.
    #[serde(default = "default_resource_rss_threshold")]
    pub pty_resource_rss_mb: u64,

    /// Inject git branch awareness into remote bash prompts during SSH/telnet
    /// sessions. When true, aish prepends a `|branch` marker (magenta, matching
    /// local prompt style) to the remote PS1 by installing a PROMPT_COMMAND
    /// hook. Default: true. Set false if you use starship/oh-my-posh on remote
    /// machines and want to avoid duplicate branch display.
    #[serde(default = "default_true")]
    pub enable_remote_git_prompt: bool,

    /// Master switch for environment-aware PS1 injection. When false, the
    /// legacy `[ssh:host]` literal is used with no probe, no jump chain,
    /// no container/kube segments. Default: true.
    #[serde(default = "default_true")]
    pub remote_rich_prompt: bool,

    pub session_db_path: Option<String>,

    /// Hostname regex patterns that escalate the PS1 marker to Danger
    /// color.
    ///
    /// - Missing key in YAML: built-in defaults are applied.
    /// - Empty list `[]`: NO danger patterns — every host renders with
    ///   non-danger color (explicit disable, no fallback to defaults).
    /// - Non-empty list: replaces defaults entirely.
    ///
    /// Built-in defaults: `^prod-`, `^prod\.`, `^prd-`, `^prd\.`, `-prod\.`,
    /// `^production`,
    /// `^release-`, `^live-`.
    #[serde(default = "default_remote_danger_patterns")]
    pub remote_danger_patterns: Vec<String>,

    /// Show venv/conda name segment in remote PS1. Default: true.
    #[serde(default = "default_true")]
    pub remote_show_venv: bool,

    /// Show container segment (`docker`/`podman`/etc) in remote PS1. Default: true.
    #[serde(default = "default_true")]
    pub remote_show_container: bool,

    /// Show kube context segment in remote PS1. Default: true.
    #[serde(default = "default_true")]
    pub remote_show_kube: bool,

    pub langfuse_public_key: Option<String>,
    pub langfuse_secret_key: Option<String>,
    pub langfuse_host: Option<String>,
    pub log_level: String,
    pub log_file: Option<String>,

    // --- New fields (Phase 5) ---
    /// Prompt style character (e.g. "🚀", "→", "$")
    #[serde(default)]
    pub prompt_style: Option<String>,

    /// UI theme: "dark" or "light"
    #[serde(default = "default_theme")]
    pub theme: String,

    /// Enable auto-suggest completions
    #[serde(default)]
    pub auto_suggest: bool,

    /// Auto-route natural-language input to AI without a leading `;`.
    /// Default: false (keep the explicit trigger and existing Y/n confirm).
    #[serde(default)]
    pub auto_detect_nl: bool,

    /// Preferred output language for AI responses
    #[serde(default)]
    pub output_language: Option<String>,

    /// Path to OpenAI Codex auth.json
    #[serde(default)]
    pub codex_auth_path: Option<String>,

    /// Whether the current configuration uses a free API key
    #[serde(default)]
    pub is_free_key: bool,

    /// Enable Langfuse integration for LLM observability
    #[serde(default)]
    pub enable_langfuse: bool,

    /// Pre-approved AI commands that skip confirmation
    #[serde(default)]
    pub approved_ai_commands: Vec<String>,

    /// Maximum number of LLM conversation messages to keep in context
    #[serde(default = "default_max_llm_messages")]
    pub max_llm_messages: usize,

    /// Maximum number of shell history entries to keep in context
    #[serde(default = "default_max_shell_messages")]
    pub max_shell_messages: usize,

    /// Optional token budget limit for context
    #[serde(default)]
    pub context_token_budget: Option<usize>,

    /// Enable tiktoken-based token estimation for context trimming
    #[serde(default = "default_true")]
    pub enable_token_estimation: bool,

    /// Automatic context pressure handling and compaction settings
    #[serde(default)]
    pub context_auto_compact: ContextAutoCompactConfig,

    /// Enable script system (hooks, hot-reload, custom prompts)
    #[serde(default = "default_true")]
    pub enable_scripts: bool,

    /// Maximum command history size
    #[serde(default = "default_history_size")]
    pub history_size: usize,

    /// Terminal resize handling mode: full, pty_only, or off
    #[serde(default = "default_terminal_resize_mode")]
    pub terminal_resize_mode: String,

    /// Inline AI completion (ghost-text suggestions in AI mode).
    #[serde(default)]
    pub inline_completion: InlineCompletionConfig,

    /// Enable PTY daemon session persistence (tmux-like).
    /// When true, aish runs inside a daemon-managed PTY that survives
    /// terminal disconnects. Sessions can be resumed with 'aish' or
    /// listed with 'aish sessions'. Default: true.
    /// When false, aish runs standalone (old behavior: exit = close).
    #[serde(default = "default_true")]
    pub pty_daemon_enabled: bool,
    /// How the supervisor runs: `auto` tries the resident daemon and falls
    /// back to in-process (the supervisor living inside this shell); `daemon`
    /// requires the daemon; `local` never spawns one. Default: `auto`.
    #[serde(default)]
    pub supervisor: SupervisorConfig,
    /// Skill marketplace: auto-search + registry sources.
    #[serde(default)]
    pub skills: SkillsConfig,
    /// MCP client: servers, timeouts and output caps.
    #[serde(default)]
    pub mcp: McpConfig,
    /// Additional API accounts for multi-key quota rotation under the same
    /// provider. The top-level `api_key` is always the primary (account #0);
    /// entries here are tried in order when the primary hits a rate/usage limit.
    #[serde(default)]
    pub api_accounts: Vec<ApiAccountConfig>,
    /// Ordered fallback model names tried when the primary model fails
    /// (rate-limit / usage-limit / exhausted 5xx). Each runs with the active account.
    #[serde(default)]
    pub fallback_models: Vec<String>,
    /// Models the user has switched to via /model, most-recent-first. Surfaced
    /// at the top of the picker so switching back is one keystroke.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_models: Vec<String>,
    /// Restore the primary model after its cooldown window expires following
    /// a fallback. Default: true.
    #[serde(default = "default_true")]
    pub fallback_revert_on_cooldown: bool,
    /// Check for a newer aish release on startup (omp-style async notice).
    /// Default: true.
    #[serde(default = "default_true")]
    pub check_update_on_startup: bool,
    /// Project-level `AGENTS.md` instruction loading (discovery limits and
    /// enable switch).
    #[serde(default)]
    pub project_instructions: ProjectInstructionsConfig,
    /// Runtime-only: the file this config was loaded from. Set by
    /// `ConfigLoader::load` and `apply_env_overrides` consumers; never
    /// serialized back to disk (a `--config` path must not leak into a
    /// different config file written by `/setting`).
    #[serde(skip)]
    pub source_path: Option<std::path::PathBuf>,
}

impl ConfigModel {
    /// Single decision point for "is the supervisor feature on?".
    ///
    /// Every caller — daemon spawn gate, dispatch gates, board entry,
    /// scheduled timers and the daemon itself — must read the switch through
    /// this method so there is exactly one place that interprets
    /// `supervisor.enabled`.
    pub fn supervisor_enabled(&self) -> bool {
        self.supervisor.enabled
    }
}

impl Default for ConfigModel {
    fn default() -> Self {
        Self {
            model: String::new(),
            api_base: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            api: ApiProtocol::Auto,
            temperature: 0.3,
            max_tokens: None,
            reasoning_effort: ReasoningEffort::Auto,
            prompt_theme: "default".to_string(),
            tool_arg_preview: ToolArgPreviewConfig::default(),
            tool_arg_preview_max_length: 200,
            bash_output_offload: None,
            pty_output_keep_bytes: 4096,
            pty_resource_check_interval_secs: default_resource_check_interval(),
            pty_resource_cpu_percent: default_resource_cpu_threshold(),
            pty_resource_rss_mb: default_resource_rss_threshold(),
            memory: None,
            session_db_path: None,
            enable_remote_git_prompt: true,
            remote_rich_prompt: default_true(),
            remote_danger_patterns: default_remote_danger_patterns(),
            remote_show_venv: default_true(),
            remote_show_container: default_true(),
            remote_show_kube: default_true(),
            langfuse_public_key: None,
            langfuse_secret_key: None,
            langfuse_host: None,
            log_level: "warn".to_string(),
            log_file: None,
            prompt_style: None,
            theme: default_theme(),
            auto_suggest: false,
            auto_detect_nl: false,
            output_language: None,
            codex_auth_path: None,
            is_free_key: false,
            enable_langfuse: false,
            approved_ai_commands: vec![],
            max_llm_messages: default_max_llm_messages(),
            max_shell_messages: default_max_shell_messages(),
            context_token_budget: None,
            enable_token_estimation: default_true(),
            context_auto_compact: ContextAutoCompactConfig::default(),
            enable_scripts: default_true(),
            history_size: default_history_size(),
            terminal_resize_mode: default_terminal_resize_mode(),
            inline_completion: InlineCompletionConfig::default(),
            pty_daemon_enabled: default_true(),
            supervisor: SupervisorConfig::default(),
            skills: SkillsConfig::default(),
            mcp: McpConfig::default(),
            api_accounts: vec![],
            fallback_models: vec![],
            recent_models: vec![],
            fallback_revert_on_cooldown: default_true(),
            check_update_on_startup: default_true(),
            project_instructions: ProjectInstructionsConfig::default(),
            source_path: None,
        }
    }
}

/// One additional API credential for multi-key quota rotation.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ApiAccountConfig {
    /// Human-readable label shown in the rotation UI.
    pub name: String,
    pub api_key: String,
    /// Optional override of the provider base URL for this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Optional per-account model override. When set, this account uses its
    /// own model regardless of the global `model` / fallback chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Relative selection weight (advisory; higher = preferred).
    #[serde(default = "default_one")]
    pub weight: u32,
    /// Skip this account entirely when true.
    #[serde(default)]
    pub disabled: bool,
}

fn default_one() -> u32 {
    1
}

/// Compile the `remote_danger_patterns` into `Regex` objects, logging each
/// invalid pattern at warn level and skipping it. Patterns come from config
/// and don't change during a session, so callers should compile once and
/// cache the result rather than recompiling on every prompt injection.
///
/// `tracing::warn!` makes typo'd patterns visible to users (previously they
/// were silently ignored by `Regex::new(...).ok()`).
pub fn compile_remote_danger_patterns(patterns: &[String]) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|p| {
            if p.is_empty() {
                return None;
            }
            match Regex::new(p) {
                Ok(re) => Some(re),
                Err(e) => {
                    tracing::warn!(
                        pattern = p.as_str(),
                        error = %e,
                        "skipping invalid remote_danger_patterns regex"
                    );
                    None
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
