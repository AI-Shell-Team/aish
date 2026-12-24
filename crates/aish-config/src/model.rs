use std::collections::{BTreeMap, HashMap};

pub use aish_core::{ApiProtocol, ReasoningEffort};

use regex::Regex;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Helper functions for serde defaults
// ---------------------------------------------------------------------------

fn default_recall_token_budget() -> usize {
    512
}

fn default_theme() -> String {
    "dark".into()
}

fn default_true() -> bool {
    true
}

fn default_max_lines() -> usize {
    5
}

fn default_max_chars() -> usize {
    100
}

fn default_max_items() -> usize {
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

fn default_micro_keep_recent_messages() -> usize {
    6
}

fn default_shell_keep_recent_commands() -> usize {
    8
}

fn default_max_consecutive_compact_failures() -> usize {
    3
}

fn default_summary_max_tokens() -> usize {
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
// Memory sub-config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub auto_recall: bool,
    pub auto_retain: bool,
    pub recall_limit: usize,
    #[serde(default = "default_recall_token_budget")]
    pub recall_token_budget: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            auto_recall: true,
            auto_retain: true,
            recall_limit: 5,
            recall_token_budget: default_recall_token_budget(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tool argument preview sub-config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolArgPreviewConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_max_lines")]
    pub max_lines: usize,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default = "default_max_items")]
    pub max_items: usize,
}

impl Default for ToolArgPreviewConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            max_lines: default_max_lines(),
            max_chars: default_max_chars(),
            max_items: default_max_items(),
        }
    }
}

// ---------------------------------------------------------------------------
// Output offload sub-config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputOffloadConfig {
    pub base_dir: Option<String>,
}

// ---------------------------------------------------------------------------
// Context auto-compact sub-config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextAutoCompactConfig {
    pub enabled: bool,
    pub full_compact_enabled: bool,
    pub context_window_tokens: Option<usize>,
    pub model_context_windows: HashMap<String, usize>,
    pub reserved_output_tokens: Option<usize>,
    pub auto_compact_buffer_tokens: Option<usize>,
    pub warning_buffer_tokens: Option<usize>,
    pub blocking_buffer_tokens: Option<usize>,
    #[serde(default = "default_micro_keep_recent_messages")]
    pub micro_keep_recent_messages: usize,
    #[serde(default = "default_shell_keep_recent_commands")]
    pub shell_keep_recent_commands: usize,
    #[serde(default = "default_max_consecutive_compact_failures")]
    pub max_consecutive_failures: usize,
    #[serde(default = "default_summary_max_tokens")]
    pub summary_max_tokens: usize,
}

impl Default for ContextAutoCompactConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            full_compact_enabled: true,
            context_window_tokens: None,
            model_context_windows: HashMap::new(),
            reserved_output_tokens: None,
            auto_compact_buffer_tokens: None,
            warning_buffer_tokens: None,
            blocking_buffer_tokens: None,
            micro_keep_recent_messages: default_micro_keep_recent_messages(),
            shell_keep_recent_commands: default_shell_keep_recent_commands(),
            max_consecutive_failures: default_max_consecutive_compact_failures(),
            summary_max_tokens: default_summary_max_tokens(),
        }
    }
}

// ---------------------------------------------------------------------------
// Inline AI completion sub-config
// ---------------------------------------------------------------------------

/// Configuration for inline AI completion (the gray ghost-text suggestions
/// shown when the user types a `;`/`;`-prefixed AI prompt).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InlineCompletionConfig {
    /// Master toggle. When false, no InlineCompleter is constructed.
    pub enabled: bool,

    /// How long after the user stops typing before we fire a request.
    pub debounce_ms: u64,

    /// Number of recent shell-history lines to include as context.
    pub context_lines: usize,

    /// Hard cap on tokens for the suggested suffix.
    pub max_tokens: u32,

    /// Minimum non-prefix character count required to trigger.
    pub min_input_chars: usize,

    /// When true, send a bundle of "skip reasoning" flags in the request
    /// body: `thinking: {type: disabled}` (Anthropic), `enable_thinking:
    /// false` (Qwen/DeepSeek custom), `chat_template_kwargs: {enable_thinking:
    /// false}` (vLLM), `reasoning_effort: low` (OpenAI o1-style).
    /// Default is **false**: many gateways either ignore these fields
    /// (DeepSeek still generates reasoning) or process them slowly
    /// (moonshot response time doubles). Enable only if your model is a
    /// Qwen3/vLLM deployment that genuinely honors `enable_thinking`.
    pub disable_thinking: bool,

    /// When true, send `{"response_format": {"type": "json_object"}}` to
    /// force OpenAI-compatible JSON-mode output. Some gateways reject this
    /// field with HTTP 400, so default is false — the system prompt alone
    /// asks the model for JSON. Enable if your provider supports JSON mode
    /// and you want stricter output enforcement.
    pub enforce_json: bool,

    /// Hard cap (seconds) on a single inline-completion LLM call. If the
    /// model doesn't respond within this window, the request is abandoned
    /// silently. The underlying `LlmClient` has its own 120s timeout —
    /// this overrides that for inline completion because waiting two
    /// minutes for a hint is unacceptable. Bump this if your gateway is
    /// consistently slow.
    pub timeout_secs: u64,
}

impl Default for InlineCompletionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            debounce_ms: 400,
            context_lines: 5,
            // Reasoning models (DeepSeek-R1, Qwen3, GLM, etc.) spend a lot
            // of tokens on chain-of-thought before emitting visible content.
            // `enable_thinking: false` is sent but many gateways (notably
            // DeepSeek) ignore it and still produce 1000-2000 chars of
            // reasoning_content. We need a budget large enough for the
            // full reasoning + the JSON answer: 512 covers the ~480-token
            // reasoning we've observed in the wild. cap_suffix_width()
            // keeps the ghost text short regardless of token consumption.
            max_tokens: 512,
            min_input_chars: 3,
            // Default OFF: many gateways either ignore these flags (DeepSeek
            // still generates reasoning) or process them slowly (moonshot
            // response time doubles). See the field doc above for details.
            disable_thinking: false,
            enforce_json: false,
            timeout_secs: 30,
        }
    }
}

// ---------------------------------------------------------------------------
// Skill registry sub-config
// ---------------------------------------------------------------------------

/// A single skill registry source entry.
///
/// Users can configure multiple registries; each maps to an adapter type
/// that knows how to search and install skills from that source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RegistrySource {
    /// Human-readable name used in UI and as reference key
    /// (e.g. "skills_sh", "skillhub_cn", "uniontech").
    pub name: String,

    /// Adapter type: "skills_sh", "skillhub", or "clawhub".
    /// Determines which search API format and install mechanism is used.
    #[serde(rename = "type")]
    pub registry_type: String,

    /// Whether this registry is queried during search.
    pub enabled: bool,

    /// Base URL of the registry API.
    /// skills.sh: "https://skills.sh"
    /// skillhub:  "https://api.skillhub.cn"
    /// clawhub:   "https://clawhub.ai"
    pub url: String,
}

impl Default for RegistrySource {
    fn default() -> Self {
        Self {
            name: String::new(),
            registry_type: String::new(),
            enabled: true,
            url: String::new(),
        }
    }
}

/// Skill marketplace configuration.
///
/// Controls auto-search behavior and the list of registry sources.
/// Pre-configured with skills.sh and skillhub.cn as defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// When true, the AI automatically searches registries if no loaded
    /// skill matches the user's request.
    pub auto_search: bool,

    /// Name of the default registry (must match an entry in `registries`).
    /// Used as the primary source for CLI and AI-driven searches.
    pub default_registry: String,

    /// Ordered list of registry sources. Higher entries take priority.
    pub registries: Vec<RegistrySource>,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            auto_search: true,
            default_registry: "skills_sh".into(),
            registries: vec![
                RegistrySource {
                    name: "skills_sh".into(),
                    registry_type: "skills_sh".into(),
                    enabled: true,
                    url: "https://skills.sh".into(),
                },
                RegistrySource {
                    name: "skillhub_cn".into(),
                    registry_type: "skillhub".into(),
                    enabled: true,
                    url: "https://api.skillhub.cn".into(),
                },
            ],
        }
    }
}
/// Project-level `AGENTS.md` instruction loading configuration.
///
/// Controls automatic discovery of layered project instruction files
/// (standalone `AGENTS.md` between the repository root and the cwd, plus a
/// user-level default in the aish config dir).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProjectInstructionsConfig {
    /// Enable automatic loading of project instruction files. Default: true.
    pub enabled: bool,
    /// Per-file size cap in bytes. Larger files are truncated, never fatal.
    /// Default: 65536 (64 KiB).
    pub max_file_bytes: usize,
    /// Total size cap across all loaded files in bytes. Files beyond the
    /// budget are skipped. Default: 196608 (192 KiB).
    pub max_total_bytes: usize,
}
impl Default for ProjectInstructionsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // Keep in sync with aish_prompts::DEFAULT_MAX_FILE_BYTES / DEFAULT_MAX_TOTAL_BYTES.
            max_file_bytes: 64 * 1024,
            max_total_bytes: 192 * 1024,
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal resize mode
// ---------------------------------------------------------------------------

/// How the shell follows terminal window resizes.
///
/// See `CONFIGURATION.md` (`terminal_resize_mode`) for the user-facing contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalResizeMode {
    /// Follow resizes for PTY commands and built-in UI (default).
    #[default]
    Full,
    /// Follow resizes for PTY commands only.
    PtyOnly,
    /// Never follow resizes (escape hatch for debugging).
    Off,
}

impl TerminalResizeMode {
    /// Parse the config string; unknown values fall back to [`Self::Full`].
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pty_only" => Self::PtyOnly,
            "off" => Self::Off,
            _ => Self::Full,
        }
    }

    /// Whether a running PTY command should be resized when the window changes.
    ///
    /// A TUI that keeps drawing for a stale geometry wraps its own output on the
    /// real terminal, so `off` is the only mode that skips this.
    pub fn follows_pty_commands(self) -> bool {
        !matches!(self, Self::Off)
    }
}

// ---------------------------------------------------------------------------
// MCP client sub-config
// ---------------------------------------------------------------------------

/// One MCP server entry under `mcp.servers`.
///
/// Field names and defaults must stay in sync with `crates/aish-mcp`, whose
/// `config` module resolves these raw values into runtime settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Unique server name; also the `mcp__<name>__<tool>` tool prefix.
    pub name: String,
    /// Transport: `"stdio"` or `"http"`. An empty value is treated as
    /// `"stdio"` by the resolver.
    pub transport: String,
    /// Whether this server is started at all. Default: true.
    pub enabled: bool,
    /// Executable to spawn for the `stdio` transport.
    pub command: Option<String>,
    /// Arguments passed to `command`.
    pub args: Vec<String>,
    /// Extra environment variables for `stdio` children. Values may reference
    /// `${VAR}`; the resolver expands them at startup.
    pub env: BTreeMap<String, String>,
    /// Working directory for `stdio` children.
    pub cwd: Option<String>,
    /// Endpoint URL for the `http` transport.
    pub url: Option<String>,
    /// Extra HTTP headers. Values may reference `${VAR}` like `env`.
    pub headers: BTreeMap<String, String>,
    /// Per-request deadline in milliseconds. `None` inherits
    /// `mcp.request_timeout_ms`; `Some(0)` disables the client timeout.
    pub request_timeout_ms: Option<u64>,
    /// Default trust level: `"ask"`, `"allow"` or `"block"`. An empty value is
    /// treated as `"ask"`.
    pub trust: String,
    /// Declared side effects: `"read"`, `"network"`, `"write"` or
    /// `"unknown"`. An empty value is treated as `"unknown"`.
    pub side_effects: String,
    /// Per-tool trust overrides, keyed by tool name.
    pub tools: BTreeMap<String, String>,
    /// Per-server cap on the bytes one tool call may return before
    /// truncation. `None` inherits `mcp.max_output_bytes`.
    pub max_output_bytes: Option<usize>,
    /// How this server's tools reach the model: `"gateway"` (default) registers
    /// a single `mcp__<server>` tool that discovers tools on demand, `"tools"`
    /// additionally registers one tool per remote tool
    /// (`mcp__<server>_<tool>`) with its real schema once the catalogue is
    /// known. An empty value is treated as `"gateway"`.
    pub expose: String,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            // Empty transport is normalized to `stdio` by the `aish-mcp`
            // resolver; keeping it empty lets YAML omit the field entirely.
            transport: String::new(),
            enabled: true,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            request_timeout_ms: None,
            trust: String::new(),
            side_effects: String::new(),
            tools: BTreeMap::new(),
            max_output_bytes: None,
            expose: String::new(),
        }
    }
}

/// How the supervisor process is hosted (the `supervisor:` section).
///
/// Every field carries a serde default, so a config written by an older binary
/// (only `mode`) still loads: the watchdog knobs are additive.
// No `Eq`: `explore.margin_percent` is an `f64`. No `Copy`: the watch
// section carries a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorConfig {
    /// Master switch for the whole supervisor feature. Default: `true`.
    ///
    /// `false` turns everything off in one place: no daemon is spawned, no
    /// ticket is dispatched, the board refuses to open with a hint, and
    /// scheduled timers never fire. PTY, REPL and every other feature are
    /// untouched. Read through [`crate::model::ConfigModel::supervisor_enabled`]
    /// so every caller agrees on one decision point.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `auto` (default): try the resident daemon, fall back to in-process.
    /// `daemon`: require the daemon; fail closed with a warning.
    /// `local`: never spawn one; the supervisor lives in this shell.
    pub mode: SupervisorMode,
    /// Seconds a working ticket may go without progress before the watchdog
    /// stops its worker and re-dispatches the ticket. `0` disables the check.
    /// Default: 300.
    #[serde(default = "default_stall_timeout_secs")]
    pub stall_timeout_secs: u64,
    /// How many stalls a ticket survives before it is failed and handed to a
    /// person. Default: 2.
    ///
    /// One budget for both re-dispatch paths: the watchdog's stall retry and
    /// the automatic retry of a reviewed failure.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u8,
    /// Seconds to wait after a failed attempt before it is re-dispatched; each
    /// further attempt doubles it, up to 300 s. `0` re-dispatches immediately.
    /// Default: 5.
    #[serde(default = "default_retry_backoff_secs")]
    pub retry_backoff_secs: u64,
    /// Model turns one worker turn may spend before it is reported as
    /// incomplete. Default: [`DEFAULT_SUPERVISOR_MAX_TURNS`] (60).
    ///
    /// A worker runs unattended, so this is the only thing between a task and
    /// an unbounded token bill. It is the stopping point for a *runaway* loop,
    /// not a target: the watchdog, the wall-clock turn budget and cancellation
    /// are what bound a genuinely stuck turn.
    ///
    /// One number for every worker rung — the `aish --exec` child, the
    /// in-process loop and the CLI's `--exec` default — so a ticket gets the
    /// same budget whichever rung runs it. `0` is treated as the default: a
    /// zero-turn worker could never run, which is not a policy anyone means.
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    /// The autonomous exploration plugin: whether the daemon may suggest an
    /// extra monitor on its own, and how often it may ask.
    ///
    /// The shipped signals in `supervisor_watch::default_specs` are unaffected:
    /// they are seeded by the sampler whether this plugin is on or off.
    #[serde(default)]
    pub explore: SupervisorExploreConfig,
    /// Who approves a worker's risky tool calls. HIGH is always a person's.
    #[serde(default)]
    pub autonomy: SupervisorAutonomy,
    /// Whether an external coding agent may run its own executable tools
    /// (`task`, `bash`, `eval`). Default: true.
    ///
    /// These processes have no channel back to the approval gate, so their
    /// authority is decided in argv before they start. `true` launches them
    /// with the same toolset a person gets by opening the agent themselves
    /// (omp: `--approval-mode yolo`, claude: bypass, codex: full access);
    /// `false` keeps them to read/write and refuses commands. Only
    /// `supervisor.autonomy: auto` consults this key.
    #[serde(default = "default_true")]
    pub worker_exec: bool,
    /// Edits to the monitors the daemon samples (the `supervisor.watch`
    /// section). Empty keeps the shipped signals exactly as they are.
    ///
    /// Skipped when empty so the migration does not write an empty section into
    /// every existing config: the shipped set is the default, and a file that
    /// never mentioned monitors should keep not mentioning them.
    #[serde(default, skip_serializing_if = "SupervisorWatchConfig::is_default")]
    pub watch: SupervisorWatchConfig,
    /// Whether the resident daemon runs the autonomous review round itself.
    /// Default: true.
    ///
    /// Reviewing finished cards was the panel's job, which meant a ready ticket
    /// sat on `person/review` forever whenever nobody had the board open. The
    /// daemon is the process that owns the tickets, so it is the one that has to
    /// read the card and end or hand back the work. `false` restores the old
    /// behaviour: finished cards wait for a person.
    ///
    /// `supervisor.autonomy: off` disables the round too — that setting already
    /// means "nothing acts without a person", and a review is an act.
    #[serde(default = "default_true")]
    pub auto_review: bool,
    /// Proactive supervisor behavior: off, shadow, or active with per-category
    /// caps. Default: active, with watch monitoring and its slow judge enabled.
    #[serde(default)]
    pub proactive: SupervisorProactiveConfig,
}

/// The exploration plugin (`supervisor.explore`).
///
/// Off by one key: `enabled: false` stops new suggestions immediately and
/// changes nothing else — no monitor is removed and no reading stops. Every
/// field is a plain number so a hand-written config is a one-liner.
// No `Eq`: `margin_percent` is an `f64`, like every threshold in this file.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorExploreConfig {
    /// Whether the plugin may raise new proposal cards. Default: true.
    ///
    /// A proposal is a card and nothing more: the monitor it describes is
    /// installed only when a person approves it.
    pub enabled: bool,
    /// Minimum seconds between two proposals, so a daemon cannot fill the
    /// conversation with suggestions. Default: 600.
    pub interval_secs: u64,
    /// How many proposal cards may be open at once. Default: 1.
    pub max_pending: usize,
    /// Consecutive samples that must sit close to a line before it counts as a
    /// trend rather than a blip. Default: 3.
    pub recurrences: usize,
    /// How close to a line counts as "approaching", in whole percent of the
    /// reading's own scale (a disk line at 90 counts readings from 80 up with a
    /// margin of 10). Default: 10, capped at 50.
    pub margin_percent: u8,
    /// A refusal blocks re-proposing the same or a looser line. A line the
    /// person asked to be told about again is asked again, so this is the only
    /// permanent memory the plugin keeps. Default: true.
    pub remember_refusals: bool,
}

impl Default for SupervisorExploreConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 600,
            max_pending: 1,
            recurrences: 3,
            margin_percent: 10,
            remember_refusals: true,
        }
    }
}

impl SupervisorExploreConfig {
    /// The plugin's master switch in the off position.
    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Edits to the monitors the daemon samples (the `supervisor.watch` section).
///
/// The shipped signals are the default and stay on: this section is how a
/// person changes their thresholds, adds a monitor of their own, or switches a
/// shipped one off. An empty section keeps the shipped set exactly as it is.
///
/// The built-in readings stay a closed set, but an entry may add a
/// `kind: command` probe for anything else (an HTTP status code, a service's
/// own health number). A command monitor is explicit config, bounded in length
/// and cadence, and bounded per sample by a timeout; the supervisor can propose
/// one only as an approval card.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorWatchConfig {
    /// Per-monitor edits, applied after the shipped set.
    pub items: Vec<SupervisorWatchItemConfig>,
}

impl SupervisorWatchConfig {
    /// Whether this section changes anything.
    ///
    /// Used to keep the section out of a migrated file: an empty edit list is
    /// the shipped board, and writing `watch: {items: []}` into every config
    /// would suggest there is something to configure.
    pub fn is_default(&self) -> bool {
        self.items.is_empty()
    }
}

/// One entry in `supervisor.watch.items`.
///
/// Every field but `id` is optional, so a one-line edit of a shipped signal is
/// just its threshold (`- { id: disk, limit: 95 }`): what the entry omits is
/// taken from the shipped signal with the same id. An entry whose id is not
/// shipped must name a `kind` and a `limit`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorWatchItemConfig {
    /// Stable id; also the key the board and the store use.
    pub id: String,
    /// Whether the monitor is sampled. Default: true.
    ///
    /// `false` switches the monitor off. For a shipped signal that is how a
    /// person deletes it for good: the daemon removes the row on every start
    /// instead of reseeding it, and dropping this entry brings it back.
    pub enabled: bool,
    /// Short name, as the panel shows it. Default: the shipped name, else the
    /// id.
    pub name: Option<String>,
    /// What it measures: `disk`, `load`, `memory`, `failed_units`,
    /// `command_failures`, `work_disk` or `command`. Default: the shipped kind.
    pub kind: Option<String>,
    /// The threshold, in the reading's own unit. Default: the shipped limit.
    pub limit: Option<f64>,
    /// Unit suffix for a custom signal (for example `%`, `MB`, `ms`, `s`).
    /// Default: the kind's own unit.
    pub unit: Option<String>,
    /// Whether crossing upward is the problem; false means lower is worse.
    /// Default: the shipped or kind's own direction.
    pub above_is_bad: Option<bool>,
    /// Shell command for `kind: command`; stdout's first whitespace token must
    /// be a finite number.
    pub command: Option<String>,
    /// Seconds between samples for `kind: command` (5..=86400, default 30).
    pub interval_secs: Option<u64>,
    /// Panel ordering weight: higher appears first (-100..=100).
    pub priority: Option<i32>,
}

impl Default for SupervisorWatchItemConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            name: None,
            kind: None,
            limit: None,
            unit: None,
            above_is_bad: None,
            command: None,
            interval_secs: None,
            priority: None,
        }
    }
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: SupervisorMode::default(),
            stall_timeout_secs: default_stall_timeout_secs(),
            max_attempts: default_max_attempts(),
            retry_backoff_secs: default_retry_backoff_secs(),
            max_turns: default_max_turns(),
            explore: SupervisorExploreConfig::default(),
            autonomy: SupervisorAutonomy::default(),
            worker_exec: true,
            watch: SupervisorWatchConfig::default(),
            auto_review: true,
            proactive: SupervisorProactiveConfig::default(),
        }
    }
}

impl SupervisorConfig {
    /// The default: `auto`.
    pub fn mode(&self) -> SupervisorMode {
        self.mode
    }

    /// Whether the supervisor feature runs at all. The single decision point:
    /// daemon spawn paths, the board and the shell all read this instead of
    /// re-reading the field, so a future policy change lands in one place.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The stall timeout as a duration. `0` means "never reap".
    pub fn stall_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.stall_timeout_secs)
    }
}

/// Who approves a worker's risky tool calls (the `supervisor.autonomy` key).
///
/// The three settings differ only in what happens to the middle of the risk
/// ladder; HIGH is always a person's, because no configuration may turn
/// "destructive" into an automatic approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorAutonomy {
    /// LOW/MEDIUM auto-approved (the supervisor is trusted to act), HIGH asks.
    /// Default: this is what "supervisor 自主执行" means.
    #[default]
    Auto,
    /// Every tier becomes a card. For a person who wants to see the supervisor
    /// think before it acts.
    Ask,
    /// LOW/MEDIUM are refused outright (not asked), HIGH asks. For an
    /// unattended machine where nothing may run without a person, but where a
    /// forgotten card must not leave a worker blocked for the whole timeout.
    Off,
}

impl SupervisorAutonomy {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorAutonomy::Auto => "auto",
            SupervisorAutonomy::Ask => "ask",
            SupervisorAutonomy::Off => "off",
        }
    }
}

impl std::str::FromStr for SupervisorAutonomy {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(SupervisorAutonomy::Auto),
            "ask" => Ok(SupervisorAutonomy::Ask),
            "off" => Ok(SupervisorAutonomy::Off),
            other => Err(format!(
                "unknown supervisor autonomy: {other} (auto|ask|off)"
            )),
        }
    }
}

/// Whether proactive supervisor behavior is off, simulated, or live
/// (`supervisor.proactive.mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorProactiveMode {
    /// Only the existing reactive behavior.
    Legacy,
    /// Evaluate proactively but never raise user-visible actions.
    Shadow,
    /// Evaluate proactively and act within the configured depth limits.
    #[default]
    Active,
}

impl SupervisorProactiveMode {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorProactiveMode::Legacy => "legacy",
            SupervisorProactiveMode::Shadow => "shadow",
            SupervisorProactiveMode::Active => "active",
        }
    }
}

impl std::str::FromStr for SupervisorProactiveMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "legacy" => Ok(SupervisorProactiveMode::Legacy),
            "shadow" => Ok(SupervisorProactiveMode::Shadow),
            "active" => Ok(SupervisorProactiveMode::Active),
            other => Err(format!(
                "unknown supervisor proactive mode: {other} (legacy|shadow|active)"
            )),
        }
    }
}

/// How far a proactive category may escalate (`supervisor.proactive.categories.*.max_depth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorProactiveDepth {
    /// Record observations only. Default.
    #[default]
    Observe,
    /// Send notifications.
    Notify,
    /// Ask a person before acting.
    Ask,
    /// Act automatically within the configured limits.
    Act,
}

impl SupervisorProactiveDepth {
    /// The wire/config name.
    pub fn as_str(self) -> &'static str {
        match self {
            SupervisorProactiveDepth::Observe => "observe",
            SupervisorProactiveDepth::Notify => "notify",
            SupervisorProactiveDepth::Ask => "ask",
            SupervisorProactiveDepth::Act => "act",
        }
    }
}

impl std::str::FromStr for SupervisorProactiveDepth {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "observe" => Ok(SupervisorProactiveDepth::Observe),
            "notify" => Ok(SupervisorProactiveDepth::Notify),
            "ask" => Ok(SupervisorProactiveDepth::Ask),
            "act" => Ok(SupervisorProactiveDepth::Act),
            other => Err(format!(
                "unknown supervisor proactive depth: {other} (observe|notify|ask|act)"
            )),
        }
    }
}

/// Limits for one proactive category (`supervisor.proactive.categories.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorProactiveCategoryConfig {
    /// Whether this category is evaluated at all. Default: false.
    pub enabled: bool,
    /// Maximum escalation depth for this category.
    pub max_depth: SupervisorProactiveDepth,
    /// Minimum seconds between two actions in this category.
    pub cooldown_secs: u64,
    /// Maximum actions per hour.
    pub hourly_cap: u32,
    /// Maximum actions per day.
    pub daily_cap: u32,
    /// Whether this category may open tickets on its own.
    pub allow_auto_ticket: bool,
}

impl Default for SupervisorProactiveCategoryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_depth: SupervisorProactiveDepth::Notify,
            cooldown_secs: 300,
            hourly_cap: 4,
            daily_cap: 20,
            allow_auto_ticket: false,
        }
    }
}

/// Per-category proactive configuration (`supervisor.proactive.categories`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SupervisorProactiveCategories {
    /// Watching signals for anomalies.
    pub watch: SupervisorProactiveCategoryConfig,
    /// Exploring the workspace for opportunities.
    pub explore: SupervisorProactiveCategoryConfig,
    /// Scheduled/timer-triggered work.
    pub timer: SupervisorProactiveCategoryConfig,
    /// Reviewing completed or stalled work.
    pub review: SupervisorProactiveCategoryConfig,
}

impl<'de> Deserialize<'de> for SupervisorProactiveCategories {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// Partial category map: absent fields inherit the category's own defaults.
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct CategoryPatch {
            enabled: Option<bool>,
            max_depth: Option<SupervisorProactiveDepth>,
            cooldown_secs: Option<u64>,
            hourly_cap: Option<u32>,
            daily_cap: Option<u32>,
            allow_auto_ticket: Option<bool>,
        }

        impl CategoryPatch {
            fn apply(
                self,
                mut base: SupervisorProactiveCategoryConfig,
            ) -> SupervisorProactiveCategoryConfig {
                if let Some(enabled) = self.enabled {
                    base.enabled = enabled;
                }
                if let Some(max_depth) = self.max_depth {
                    base.max_depth = max_depth;
                }
                if let Some(cooldown_secs) = self.cooldown_secs {
                    base.cooldown_secs = cooldown_secs;
                }
                if let Some(hourly_cap) = self.hourly_cap {
                    base.hourly_cap = hourly_cap;
                }
                if let Some(daily_cap) = self.daily_cap {
                    base.daily_cap = daily_cap;
                }
                if let Some(allow_auto_ticket) = self.allow_auto_ticket {
                    base.allow_auto_ticket = allow_auto_ticket;
                }
                base
            }
        }

        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct RawCategories {
            watch: CategoryPatch,
            explore: CategoryPatch,
            timer: CategoryPatch,
            review: CategoryPatch,
        }

        let raw = RawCategories::deserialize(deserializer)?;
        let defaults = Self::default();
        Ok(Self {
            watch: raw.watch.apply(defaults.watch),
            explore: raw.explore.apply(defaults.explore),
            timer: raw.timer.apply(defaults.timer),
            review: raw.review.apply(defaults.review),
        })
    }
}

impl Default for SupervisorProactiveCategories {
    fn default() -> Self {
        Self {
            watch: SupervisorProactiveCategoryConfig {
                enabled: true,
                max_depth: SupervisorProactiveDepth::Notify,
                ..SupervisorProactiveCategoryConfig::default()
            },
            explore: SupervisorProactiveCategoryConfig {
                max_depth: SupervisorProactiveDepth::Ask,
                ..SupervisorProactiveCategoryConfig::default()
            },
            timer: SupervisorProactiveCategoryConfig {
                enabled: true,
                max_depth: SupervisorProactiveDepth::Notify,
                ..SupervisorProactiveCategoryConfig::default()
            },
            review: SupervisorProactiveCategoryConfig {
                max_depth: SupervisorProactiveDepth::Observe,
                ..SupervisorProactiveCategoryConfig::default()
            },
        }
    }
}

/// Quiet-hours window during which proactive actions are suppressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorQuietHours {
    /// Window start, `HH:MM`. Default: `22:00`.
    pub start: String,
    /// Window end, `HH:MM`. Default: `08:00`.
    pub end: String,
    /// Timezone name or `local`. Default: `local`.
    pub timezone: String,
}

impl Default for SupervisorQuietHours {
    fn default() -> Self {
        Self {
            start: "22:00".to_string(),
            end: "08:00".to_string(),
            timezone: "local".to_string(),
        }
    }
}

/// Slow-judge model settings for proactive evaluation (`supervisor.proactive.slow_judge`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorSlowJudgeConfig {
    /// Whether the slow judge runs. Default: true.
    pub enabled: bool,
    /// Maximum judge calls per hour. Default: 10.
    pub budget_per_hour: u32,
    /// Sampling temperature. Default: 0.2.
    pub temperature: f64,
    /// Maximum output tokens per judge call. Default: 4096.
    pub max_tokens: u32,
}

impl Default for SupervisorSlowJudgeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            budget_per_hour: 10,
            temperature: 0.2,
            max_tokens: 4096,
        }
    }
}

/// Proactive supervisor settings (`supervisor.proactive`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupervisorProactiveConfig {
    /// Off, shadow, or active. Default: active.
    pub mode: SupervisorProactiveMode,
    /// Maximum proactive cards open at once. Default: 1.
    pub max_open_cards: usize,
    /// Optional quiet-hours window. Default: none.
    pub quiet_hours: Option<SupervisorQuietHours>,
    /// Per-category limits.
    pub categories: SupervisorProactiveCategories,
    /// Slow-judge model settings.
    pub slow_judge: SupervisorSlowJudgeConfig,
    /// When non-zero, proactive notices wait this many seconds and arrive as
    /// one digest instead of separate lines. Default: 0 (immediate).
    pub digest_window_secs: u64,
    /// Most pending notices before a digest flushes early. Default: 8.
    pub digest_max_items: usize,
}

impl Default for SupervisorProactiveConfig {
    fn default() -> Self {
        Self {
            mode: SupervisorProactiveMode::Active,
            max_open_cards: 1,
            quiet_hours: None,
            categories: SupervisorProactiveCategories::default(),
            slow_judge: SupervisorSlowJudgeConfig::default(),
            digest_window_secs: 0,
            digest_max_items: 8,
        }
    }
}

/// Default stall timeout: five minutes without a sign of life.
fn default_stall_timeout_secs() -> u64 {
    300
}

/// Default number of stalls a ticket survives: two.
fn default_max_attempts() -> u8 {
    2
}

/// Default re-dispatch backoff: five seconds after the first failure, doubling.
fn default_retry_backoff_secs() -> u64 {
    5
}

/// The shipped worker turn budget, in model turns.
///
/// This is the value `supervisor.max_turns` defaults to, and the one every
/// worker rung falls back to when the config leaves it unset. It lives here
/// (not only in `aish-supervisor-exec`) so the config's serde default and the
/// executor's fallback cannot drift apart: the executor reads
/// [`SupervisorConfig::max_turns`], which is this number.
///
/// Twenty turns was roughly ten tool calls, which a real multi-file task
/// exhausts routinely; the reported failure was work that was still making
/// progress stopping mid-task with `[incomplete: max turns reached]`.
pub const DEFAULT_SUPERVISOR_MAX_TURNS: u32 = 60;

/// Default worker turn budget: see [`DEFAULT_SUPERVISOR_MAX_TURNS`].
fn default_max_turns() -> u32 {
    DEFAULT_SUPERVISOR_MAX_TURNS
}

/// Supervisor hosting mode. Defaults to `auto` via `SupervisorConfig::default`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorMode {
    #[default]
    Auto,
    Daemon,
    Local,
}

/// MCP client configuration (the `mcp:` section).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Master switch. Default: true; with no `servers` it has no effect.
    pub enabled: bool,
    /// Default per-request deadline in milliseconds. `0` disables the client
    /// timeout. Default: 30000 (see `aish_mcp::types::DEFAULT_REQUEST_TIMEOUT_MS`).
    pub request_timeout_ms: u64,
    /// Default cap on the bytes one tool call may return before truncation.
    /// Default: 65536 (see `aish_mcp::types::DEFAULT_MAX_OUTPUT_BYTES`).
    pub max_output_bytes: usize,
    /// Configured servers.
    pub servers: Vec<McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            request_timeout_ms: 30_000,
            max_output_bytes: 64 * 1024,
            servers: Vec::new(),
        }
    }
}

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

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_has_theme() {
        let config = ConfigModel::default();
        assert_eq!(config.theme, "dark");
    }

    #[test]
    fn test_default_tool_arg_preview() {
        let preview = ToolArgPreviewConfig::default();
        assert!(preview.enabled);
        assert_eq!(preview.max_lines, 5);
        assert_eq!(preview.max_chars, 100);
        assert_eq!(preview.max_items, 10);
    }

    #[test]
    fn test_config_deserialize_with_new_fields() {
        let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
temperature: 0.7
prompt_style: "🚀"
theme: light
auto_suggest: true
auto_detect_nl: true
output_language: zh-CN
tool_arg_preview:
  enabled: false
  max_lines: 3
  max_chars: 80
  max_items: 5
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
        assert_eq!(config.model, "gpt-4");
        assert_eq!(config.prompt_style.as_deref(), Some("🚀"));
        assert_eq!(config.theme, "light");
        assert!(config.auto_suggest);
        assert!(config.auto_detect_nl);
        assert_eq!(config.output_language.as_deref(), Some("zh-CN"));
        assert!(!config.tool_arg_preview.enabled);
        assert_eq!(config.tool_arg_preview.max_lines, 3);
        assert_eq!(config.tool_arg_preview.max_chars, 80);
        assert_eq!(config.tool_arg_preview.max_items, 5);
    }

    #[test]
    fn test_temperature_deserialization_preserves_decimal_precision() {
        let config: ConfigModel =
            serde_yaml::from_str("temperature: 0.3").expect("failed to parse YAML");

        assert_eq!(config.temperature, 0.3_f64);
        assert_eq!(config.temperature.to_string(), "0.3");
    }

    #[test]
    fn test_api_protocol_defaults_to_auto_and_round_trips() {
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4\n").unwrap();
        assert_eq!(config.api, ApiProtocol::Auto);
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(!yaml.contains("api:"), "yaml was: {yaml}");

        let config: ConfigModel = serde_yaml::from_str("api: google-generative-ai\n").unwrap();
        assert_eq!(config.api, ApiProtocol::GoogleGenerativeAi);
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(
            yaml.contains("api: google-generative-ai"),
            "yaml was: {yaml}"
        );
    }

    #[test]
    fn test_reasoning_effort_defaults_to_auto_and_round_trips() {
        let config: ConfigModel =
            serde_yaml::from_str("model: gpt-4").expect("failed to parse YAML");
        assert_eq!(config.reasoning_effort, ReasoningEffort::Auto);

        let config: ConfigModel =
            serde_yaml::from_str("reasoning_effort: xhigh").expect("failed to parse xhigh");
        assert_eq!(config.reasoning_effort, ReasoningEffort::XHigh);

        // `auto` is the default: it must not be written back into the file,
        // otherwise every save would add a noisy field to existing configs.
        let yaml = serde_yaml::to_string(&ConfigModel::default()).unwrap();
        assert!(!yaml.contains("reasoning_effort"), "yaml was: {yaml}");

        let mut config = ConfigModel::default();
        config.reasoning_effort = ReasoningEffort::Low;
        let yaml = serde_yaml::to_string(&config).unwrap();
        assert!(yaml.contains("reasoning_effort: low"), "yaml was: {yaml}");
    }

    #[test]
    fn test_config_defaults_without_new_fields() {
        let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
        assert_eq!(config.theme, "dark");
        assert!(!config.auto_suggest);
        assert!(!config.auto_detect_nl);
        assert!(config.prompt_style.is_none());
        assert!(config.output_language.is_none());
        assert!(config.tool_arg_preview.enabled);
        assert_eq!(config.tool_arg_preview.max_lines, 5);
        assert_eq!(config.tool_arg_preview.max_chars, 100);
        assert_eq!(config.tool_arg_preview.max_items, 10);
    }

    #[test]
    fn supervisor_section_defaults_when_absent_or_partial() {
        // An empty config: the whole `supervisor:` section is missing.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("failed to parse");
        assert_eq!(config.supervisor.mode, SupervisorMode::Auto);
        assert_eq!(config.supervisor.stall_timeout_secs, 300);
        assert_eq!(config.supervisor.max_attempts, 2);
        assert_eq!(
            config.supervisor.stall_timeout(),
            std::time::Duration::from_secs(300)
        );

        // A config written by an older binary: only `mode` exists, the
        // watchdog keys must fall back to their defaults instead of failing
        // the whole load.
        let config: ConfigModel = serde_yaml::from_str("supervisor:\n  mode: daemon\n")
            .expect("old supervisor section must load");
        assert_eq!(config.supervisor.mode, SupervisorMode::Daemon);
        assert_eq!(config.supervisor.stall_timeout_secs, 300);
        assert_eq!(config.supervisor.max_attempts, 2);

        // Explicit values win, including `0` (the "never reap" switch).
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  mode: local\n  stall_timeout_secs: 0\n  max_attempts: 5\n",
        )
        .expect("explicit supervisor section must load");
        assert_eq!(config.supervisor.mode, SupervisorMode::Local);
        assert_eq!(config.supervisor.stall_timeout_secs, 0);
        assert_eq!(config.supervisor.max_attempts, 5);
    }

    /// The worker turn budget is a config key, not a compiled constant: a
    /// person who raises it must see the same number in every worker rung.
    #[test]
    fn the_worker_turn_budget_defaults_to_sixty_and_is_configurable() {
        // Absent key: the shipped default, and it is the constant the executor
        // falls back to (one definition, not two).
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert_eq!(config.supervisor.max_turns, 60);
        assert_eq!(
            config.supervisor.max_turns,
            crate::model::DEFAULT_SUPERVISOR_MAX_TURNS
        );

        // A config written by an older binary (no `max_turns`) still loads.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert_eq!(config.supervisor.max_turns, 60);

        // An explicit value wins, and it round-trips through YAML.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  max_turns: 12\n").expect("explicit budget");
        assert_eq!(config.supervisor.max_turns, 12);
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("max_turns: 12"), "{yaml}");
    }

    /// The daemon's autonomous review is on by default: without it a finished
    /// ticket waits on `person/review` until somebody opens the board, which is
    /// the stall this key exists to fix. An older config that never named the
    /// key keeps working, and `false` is a real off switch.
    #[test]
    fn auto_review_defaults_on_and_is_switchable_off() {
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert!(config.supervisor.auto_review);

        // A config written before the key existed must still load, with the
        // shipped default.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.auto_review);

        // Explicit off survives the round trip.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  auto_review: false\n").expect("parse");
        assert!(!config.supervisor.auto_review);
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("auto_review: false"), "{yaml}");
    }

    /// The master switch ships on: the supervisor is a default-on feature, and
    /// a config written before the key existed must keep it on rather than
    /// silently disabling it. `false` is a real off switch and round-trips.
    #[test]
    fn supervisor_enabled_defaults_on_and_round_trips() {
        // Absent key: on.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        assert!(config.supervisor.enabled);
        assert!(config.supervisor_enabled());

        // A config from an older binary that named the section but not the key
        // must still load, with the shipped default.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.enabled);

        // Explicit off survives the round trip.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  enabled: false\n").expect("parse");
        assert!(!config.supervisor_enabled());
        let yaml = serde_yaml::to_string(&config).expect("serialize");
        assert!(yaml.contains("enabled: false"), "{yaml}");
    }

    #[test]
    fn the_exploration_plugin_defaults_on_and_every_knob_is_optional() {
        // Absent section: the plugin ships enabled, which is the difference
        // between "the board watches the machine" and "the board waits to be
        // asked".
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parse");
        let explore = config.supervisor.explore;
        assert!(explore.enabled);
        assert_eq!(explore.interval_secs, 600);
        assert_eq!(explore.max_pending, 1);
        assert_eq!(explore.recurrences, 3);
        assert_eq!(explore.margin_percent, 10);
        assert!(explore.remember_refusals);

        // A partially written section keeps the defaults for what it omits.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  explore:\n    enabled: false\n").expect("parse");
        assert!(!config.supervisor.explore.enabled);
        assert_eq!(config.supervisor.explore.interval_secs, 600);

        // Every knob round-trips as written.
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  explore:\n    enabled: true\n    interval_secs: 30\n    \
             max_pending: 2\n    recurrences: 4\n    margin_percent: 5\n    \
             remember_refusals: false\n",
        )
        .expect("parse");
        let explore = config.supervisor.explore;
        assert!(explore.enabled);
        assert_eq!(explore.interval_secs, 30);
        assert_eq!(explore.max_pending, 2);
        assert_eq!(explore.recurrences, 4);
        assert_eq!(explore.margin_percent, 5);
        assert!(!explore.remember_refusals);
    }

    #[test]
    fn the_autonomy_key_defaults_to_auto_and_reads_all_three_modes() {
        // Absent: the supervisor acts on LOW/MEDIUM by itself.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert_eq!(config.supervisor.autonomy, SupervisorAutonomy::Auto);
        assert_eq!(config.supervisor.autonomy.as_str(), "auto");

        // A config written before the key existed must still load.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert_eq!(config.supervisor.autonomy, SupervisorAutonomy::Auto);

        // Each explicit value round-trips, and a typo is a load error rather
        // than a silent fallback to the most permissive mode.
        for (text, expected) in [
            ("auto", SupervisorAutonomy::Auto),
            ("ask", SupervisorAutonomy::Ask),
            ("off", SupervisorAutonomy::Off),
        ] {
            let yaml = format!("supervisor:\n  autonomy: {text}\n");
            let config: ConfigModel =
                serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{text} must parse: {e}"));
            assert_eq!(config.supervisor.autonomy, expected);
            assert_eq!(
                expected.as_str().parse::<SupervisorAutonomy>(),
                Ok(expected)
            );
        }
        assert!(serde_yaml::from_str::<ConfigModel>("supervisor:\n  autonomy: maybe\n").is_err());
        assert!("MAYBE".parse::<SupervisorAutonomy>().is_err());
    }

    #[test]
    fn the_worker_exec_key_defaults_to_on_and_can_be_turned_off() {
        // A dispatched worker is as capable as one a person opens themselves
        // unless the file says otherwise.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert!(config.supervisor.worker_exec);
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  worker_exec: false\n").expect("parses");
        assert!(!config.supervisor.worker_exec);
    }

    #[test]
    fn the_watch_section_defaults_to_no_edits_and_parses_a_delta() {
        // Absent: no edits, so the shipped signals are exactly what the daemon
        // samples.
        let config: ConfigModel = serde_yaml::from_str("model: gpt-4").expect("parses");
        assert!(config.supervisor.watch.items.is_empty());

        // A config written before the section existed must still load.
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old section loads");
        assert!(config.supervisor.watch.items.is_empty());

        // An entry only names the fields it changes; everything else is
        // `None`, which is what makes the entry a delta rather than a
        // restatement of the shipped signal.
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  watch:\n    items:\n      - id: disk\n        limit: 95\n      \
             - id: units\n        enabled: false\n",
        )
        .expect("watch section parses");
        let items = &config.supervisor.watch.items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "disk");
        assert_eq!(items[0].limit, Some(95.0));
        assert!(items[0].enabled, "an entry is on unless it says otherwise");
        assert!(items[0].name.is_none());
        assert!(items[0].kind.is_none());
        assert!(!items[1].enabled);
        assert!(items[1].limit.is_none());
    }

    #[test]
    fn a_watch_entry_round_trips_every_field() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  watch:\n    items:\n      - id: api-http\n        enabled: true\n        name: api http\n        kind: command\n        command: printf 200\n        limit: 500\n        unit: ''\n        above_is_bad: true\n        interval_secs: 15\n        priority: 9\n",
        )
        .expect("watch entry parses");
        let item = &config.supervisor.watch.items[0];
        assert_eq!(item.id, "api-http");
        assert!(item.enabled);
        assert_eq!(item.name.as_deref(), Some("api http"));
        assert_eq!(item.kind.as_deref(), Some("command"));
        assert_eq!(item.command.as_deref(), Some("printf 200"));
        assert_eq!(item.limit, Some(500.0));
        assert_eq!(item.unit.as_deref(), Some(""));
        assert_eq!(item.above_is_bad, Some(true));
        assert_eq!(item.interval_secs, Some(15));
        assert_eq!(item.priority, Some(9));

        // A wrong type is a load error, not a silent fallback: a string limit
        // would otherwise be dropped and the entry would silently keep the
        // shipped threshold.
        assert!(serde_yaml::from_str::<ConfigModel>(
            "supervisor:\n  watch:\n    items:\n      - id: disk\n        limit: high\n"
        )
        .is_err());
    }

    #[test]
    fn test_new_fields_default_values() {
        let config = ConfigModel::default();
        assert!(config.codex_auth_path.is_none());
        assert!(!config.is_free_key);
        assert!(!config.enable_langfuse);
        assert!(config.approved_ai_commands.is_empty());
        assert_eq!(config.max_llm_messages, 50);
        assert_eq!(config.max_shell_messages, 20);
        assert!(config.context_token_budget.is_none());
        assert!(config.enable_token_estimation);
        assert!(config.context_auto_compact.enabled);
        assert!(config.context_auto_compact.full_compact_enabled);
        assert_eq!(config.context_auto_compact.micro_keep_recent_messages, 6);
        assert_eq!(config.context_auto_compact.shell_keep_recent_commands, 8);
        assert!(config.enable_scripts);
        assert_eq!(config.history_size, 1000);
        assert_eq!(config.terminal_resize_mode, "full");
    }

    #[test]
    fn test_new_fields_deserialize() {
        let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
codex_auth_path: /tmp/auth.json
is_free_key: true
enable_langfuse: true
approved_ai_commands:
  - "ls"
  - "git status"
max_llm_messages: 30
max_shell_messages: 10
context_token_budget: 8000
enable_token_estimation: false
context_auto_compact:
    enabled: true
    full_compact_enabled: false
    context_window_tokens: 32000
    model_context_windows:
      openai/glm-5.1: 128000
    reserved_output_tokens: 4000
    auto_compact_buffer_tokens: 3000
    warning_buffer_tokens: 2000
    blocking_buffer_tokens: 500
    micro_keep_recent_messages: 4
    shell_keep_recent_commands: 3
    max_consecutive_failures: 2
    summary_max_tokens: 1200
enable_scripts: false
history_size: 500
terminal_resize_mode: pty_only
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
        assert_eq!(config.codex_auth_path.as_deref(), Some("/tmp/auth.json"));
        assert!(config.is_free_key);
        assert!(config.enable_langfuse);
        assert_eq!(config.approved_ai_commands, vec!["ls", "git status"]);
        assert_eq!(config.max_llm_messages, 30);
        assert_eq!(config.max_shell_messages, 10);
        assert_eq!(config.context_token_budget, Some(8000));
        assert!(!config.enable_token_estimation);
        assert!(config.context_auto_compact.enabled);
        assert!(!config.context_auto_compact.full_compact_enabled);
        assert_eq!(
            config.context_auto_compact.context_window_tokens,
            Some(32000)
        );
        assert_eq!(
            config
                .context_auto_compact
                .model_context_windows
                .get("openai/glm-5.1"),
            Some(&128000)
        );
        assert_eq!(
            config.context_auto_compact.reserved_output_tokens,
            Some(4000)
        );
        assert_eq!(
            config.context_auto_compact.auto_compact_buffer_tokens,
            Some(3000)
        );
        assert_eq!(
            config.context_auto_compact.warning_buffer_tokens,
            Some(2000)
        );
        assert_eq!(
            config.context_auto_compact.blocking_buffer_tokens,
            Some(500)
        );
        assert_eq!(config.context_auto_compact.micro_keep_recent_messages, 4);
        assert_eq!(config.context_auto_compact.shell_keep_recent_commands, 3);
        assert_eq!(config.context_auto_compact.max_consecutive_failures, 2);
        assert_eq!(config.context_auto_compact.summary_max_tokens, 1200);
        assert!(!config.enable_scripts);
        assert_eq!(config.history_size, 500);
        assert_eq!(config.terminal_resize_mode, "pty_only");
    }

    #[test]
    fn test_new_fields_missing_means_defaults() {
        let yaml = r#"
model: gpt-4
api_base: https://api.example.com/v1
api_key: sk-test
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("failed to parse YAML");
        assert!(config.codex_auth_path.is_none());
        assert!(!config.is_free_key);
        assert!(!config.enable_langfuse);
        assert!(config.approved_ai_commands.is_empty());
        assert_eq!(config.max_llm_messages, 50);
        assert_eq!(config.max_shell_messages, 20);
        assert!(config.context_token_budget.is_none());
        assert!(config.enable_token_estimation);
        assert!(config.context_auto_compact.enabled);
        assert!(config.context_auto_compact.full_compact_enabled);
        assert!(config.context_auto_compact.context_window_tokens.is_none());
        assert!(config.context_auto_compact.model_context_windows.is_empty());
        assert!(config.enable_scripts);
        assert_eq!(config.history_size, 1000);
        assert_eq!(config.terminal_resize_mode, "full");
    }

    #[test]
    fn test_terminal_resize_mode_parse_and_predicates() {
        assert_eq!(TerminalResizeMode::parse("full"), TerminalResizeMode::Full);
        assert_eq!(
            TerminalResizeMode::parse(" PTY_ONLY "),
            TerminalResizeMode::PtyOnly
        );
        assert_eq!(TerminalResizeMode::parse("off"), TerminalResizeMode::Off);
        // Unknown values fall back to the documented default.
        assert_eq!(
            TerminalResizeMode::parse("nonsense"),
            TerminalResizeMode::Full
        );

        assert!(TerminalResizeMode::Full.follows_pty_commands());
        assert!(TerminalResizeMode::PtyOnly.follows_pty_commands());
        assert!(!TerminalResizeMode::Off.follows_pty_commands());
    }

    #[test]
    fn test_context_auto_compact_defaults() {
        let compact = ContextAutoCompactConfig::default();
        assert!(compact.enabled);
        assert!(compact.full_compact_enabled);
        assert!(compact.context_window_tokens.is_none());
        assert!(compact.model_context_windows.is_empty());
        assert_eq!(compact.micro_keep_recent_messages, 6);
        assert_eq!(compact.shell_keep_recent_commands, 8);
        assert_eq!(compact.max_consecutive_failures, 3);
        assert_eq!(compact.summary_max_tokens, 4000);
    }

    #[test]
    fn test_enable_remote_git_prompt_defaults_to_true() {
        let cfg: ConfigModel = serde_yaml::from_str("model: test\n").unwrap();
        assert!(
            cfg.enable_remote_git_prompt,
            "enable_remote_git_prompt must default to true"
        );
    }

    #[test]
    fn test_enable_remote_git_prompt_can_be_disabled() {
        let yaml = "model: test\nenable_remote_git_prompt: false\n";
        let cfg: ConfigModel = serde_yaml::from_str(yaml).unwrap();
        assert!(!cfg.enable_remote_git_prompt);
    }

    #[test]
    fn test_remote_danger_patterns_defaults_nonempty() {
        let cfg = ConfigModel::default();
        assert!(
            !cfg.remote_danger_patterns.is_empty(),
            "must ship sensible defaults"
        );
        // Must catch common prod naming.
        let any_matches = cfg
            .remote_danger_patterns
            .iter()
            .filter_map(|p| regex::Regex::new(p).ok())
            .any(|re| re.is_match("prod-web-03"));
        assert!(any_matches, "defaults must match prod-web-03");
    }

    #[test]
    fn test_remote_rich_prompt_defaults_true() {
        assert!(ConfigModel::default().remote_rich_prompt);
    }

    #[test]
    fn test_remote_show_flags_default_true() {
        let cfg = ConfigModel::default();
        assert!(cfg.remote_show_venv);
        assert!(cfg.remote_show_container);
        assert!(cfg.remote_show_kube);
    }

    #[test]
    fn test_remote_danger_patterns_empty_stays_empty() {
        // Explicit empty list must NOT fall back to defaults — it means
        // "disable danger escalation entirely". Locks the serde semantic
        // so future "fixes" don't silently reintroduce fallback behavior.
        let yaml = "model: test\nremote_danger_patterns: []\n";
        let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
        assert!(
            cfg.remote_danger_patterns.is_empty(),
            "explicit empty must stay empty, no fallback"
        );
    }

    #[test]
    fn test_remote_config_overrides_apply() {
        let yaml = "model: test\nremote_rich_prompt: false\nremote_danger_patterns: ['^my-prod-']\nremote_show_venv: false\nremote_show_container: false\nremote_show_kube: false\n";
        let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
        assert!(!cfg.remote_rich_prompt);
        assert!(!cfg.remote_show_venv);
        assert!(!cfg.remote_show_container);
        assert!(!cfg.remote_show_kube);
        assert_eq!(cfg.remote_danger_patterns, vec!["^my-prod-".to_string()]);
    }

    #[test]
    fn test_legacy_yaml_without_remote_config_loads() {
        let yaml = "model: test\napi_base: https://x\napi_key: k\n";
        let cfg: ConfigModel = serde_yaml::from_str(yaml).expect("parse");
        assert!(cfg.remote_rich_prompt);
        assert!(!cfg.remote_danger_patterns.is_empty());
    }

    #[test]
    fn test_compile_remote_danger_patterns_skips_invalid() {
        // Valid patterns compile; invalid ones are skipped without panic.
        let patterns = vec![
            "^prod-".to_string(),
            "".to_string(),  // empty skipped silently
            "[".to_string(), // invalid regex skipped with warn
            "-prod\\.".to_string(),
        ];
        let compiled = compile_remote_danger_patterns(&patterns);
        // 2 valid + 1 empty-skipped + 1 invalid-skipped => 2 compiled.
        assert_eq!(
            compiled.len(),
            2,
            "invalid and empty patterns must be skipped"
        );
        assert!(compiled[0].is_match("prod-web-03"));
    }

    #[test]
    fn test_compile_remote_danger_patterns_empty_input() {
        let compiled = compile_remote_danger_patterns(&[]);
        assert!(compiled.is_empty());
    }

    // ---------------------------------------------------------------------------
    // Inline completion
    // ---------------------------------------------------------------------------

    #[test]
    fn inline_completion_defaults_are_off() {
        let cfg = InlineCompletionConfig::default();
        assert!(!cfg.enabled, "must be opt-in (off by default)");
        assert_eq!(cfg.debounce_ms, 400);
        assert_eq!(cfg.context_lines, 5);
        assert_eq!(cfg.max_tokens, 512);
        assert_eq!(cfg.min_input_chars, 3);
        assert!(
            !cfg.disable_thinking,
            "should be OFF by default — extras hurt non-reasoning models"
        );
        assert!(
            !cfg.enforce_json,
            "JSON mode should be opt-in (off by default)"
        );
        assert_eq!(cfg.timeout_secs, 30);
    }

    #[test]
    fn config_model_default_includes_inline_completion() {
        let m = ConfigModel::default();
        assert!(!m.inline_completion.enabled);
    }

    #[test]
    fn inline_completion_deserializes_from_yaml() {
        let yaml = r#"
inline_completion:
  enabled: true
  debounce_ms: 250
  context_lines: 8
  max_tokens: 16
  min_input_chars: 2
"#;
        let m: ConfigModel = serde_yaml::from_str(yaml).unwrap();
        assert!(m.inline_completion.enabled);
        assert_eq!(m.inline_completion.debounce_ms, 250);
        assert_eq!(m.inline_completion.context_lines, 8);
        assert_eq!(m.inline_completion.max_tokens, 16);
        assert_eq!(m.inline_completion.min_input_chars, 2);
    }

    #[test]
    fn inline_completion_partial_uses_defaults_for_missing_fields() {
        let yaml = r#"
inline_completion:
  enabled: true
"#;
        let m: ConfigModel = serde_yaml::from_str(yaml).unwrap();
        assert!(m.inline_completion.enabled);
        assert_eq!(m.inline_completion.debounce_ms, 400);
        assert_eq!(m.inline_completion.max_tokens, 512);
    }

    // ---------------------------------------------------------------------------
    // MCP client config
    // ---------------------------------------------------------------------------

    #[test]
    fn mcp_defaults_when_section_absent() {
        // A server that only sets `name` must pick up every other default.
        let yaml = r#"
mcp:
  servers:
    - name: fs
"#;
        let m: ConfigModel = serde_yaml::from_str(yaml).unwrap();
        assert!(m.mcp.enabled);
        assert_eq!(m.mcp.request_timeout_ms, 30_000);
        assert_eq!(m.mcp.max_output_bytes, 65_536);
        assert_eq!(m.mcp.servers.len(), 1);

        let server = &m.mcp.servers[0];
        assert_eq!(server.name, "fs");
        assert_eq!(server.transport, "");
        assert!(server.enabled);
        assert_eq!(server.command, None);
        assert!(server.args.is_empty());
        assert!(server.env.is_empty());
        assert_eq!(server.cwd, None);
        assert_eq!(server.url, None);
        assert!(server.headers.is_empty());
        assert_eq!(server.request_timeout_ms, None);
        assert_eq!(server.trust, "");
        assert_eq!(server.side_effects, "");
        assert!(server.tools.is_empty());
        assert_eq!(server.max_output_bytes, None);

        // Omitting `mcp:` entirely also yields the defaults.
        let empty: ConfigModel = serde_yaml::from_str("{}").unwrap();
        assert!(empty.mcp.enabled);
        assert!(empty.mcp.servers.is_empty());
    }

    #[test]
    fn mcp_deserializes_full_server_with_maps() {
        let yaml = r#"
mcp:
  enabled: false
  request_timeout_ms: 0
  max_output_bytes: 1024
  servers:
    - name: fs
      transport: stdio
      enabled: false
      command: npx
      args: ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
      env:
        LOG_LEVEL: debug
        TOKEN: "${FS_TOKEN}"
      cwd: /tmp
      request_timeout_ms: 5000
      trust: allow
      side_effects: read
      tools:
        write_file: block
        read_file: allow
      max_output_bytes: 2048
    - name: github
      transport: http
      url: https://api.example.com/mcp
      headers:
        Authorization: "Bearer ${GH_TOKEN}"
      trust: ask
      side_effects: network
"#;
        let m: ConfigModel = serde_yaml::from_str(yaml).unwrap();
        assert!(!m.mcp.enabled);
        assert_eq!(m.mcp.request_timeout_ms, 0);
        assert_eq!(m.mcp.max_output_bytes, 1024);
        assert_eq!(m.mcp.servers.len(), 2);

        let stdio = &m.mcp.servers[0];
        assert_eq!(stdio.name, "fs");
        assert_eq!(stdio.transport, "stdio");
        assert!(!stdio.enabled);
        assert_eq!(stdio.command.as_deref(), Some("npx"));
        assert_eq!(
            stdio.args,
            vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
        );
        assert_eq!(
            stdio.env.get("LOG_LEVEL").map(String::as_str),
            Some("debug")
        );
        assert_eq!(
            stdio.env.get("TOKEN").map(String::as_str),
            Some("${FS_TOKEN}")
        );
        assert_eq!(stdio.cwd.as_deref(), Some("/tmp"));
        assert_eq!(stdio.request_timeout_ms, Some(5000));
        assert_eq!(stdio.trust, "allow");
        assert_eq!(stdio.side_effects, "read");
        assert_eq!(
            stdio.tools.get("write_file").map(String::as_str),
            Some("block")
        );
        assert_eq!(
            stdio.tools.get("read_file").map(String::as_str),
            Some("allow")
        );
        assert_eq!(stdio.max_output_bytes, Some(2048));

        let http = &m.mcp.servers[1];
        assert_eq!(http.name, "github");
        assert_eq!(http.transport, "http");
        assert_eq!(http.url.as_deref(), Some("https://api.example.com/mcp"));
        assert_eq!(
            http.headers.get("Authorization").map(String::as_str),
            Some("Bearer ${GH_TOKEN}")
        );
        assert_eq!(http.trust, "ask");
        assert_eq!(http.side_effects, "network");
        assert_eq!(http.request_timeout_ms, None);
    }

    #[test]
    fn config_model_default_mcp_enabled_and_empty_servers() {
        let m = ConfigModel::default();
        assert!(m.mcp.enabled);
        assert!(m.mcp.servers.is_empty());
        assert_eq!(m.mcp.request_timeout_ms, 30_000);
        assert_eq!(m.mcp.max_output_bytes, 65_536);
    }

    #[test]
    fn proactive_defaults_to_active_self_decision_for_old_config() {
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old config parses");
        assert_eq!(
            config.supervisor.proactive.mode,
            SupervisorProactiveMode::Active
        );
        assert_eq!(config.supervisor.proactive.max_open_cards, 1);
        assert!(config.supervisor.proactive.quiet_hours.is_none());
        assert!(
            config.supervisor.proactive.categories.watch.enabled,
            "watch self-decision is on by default"
        );
        assert!(
            config.supervisor.proactive.categories.timer.enabled,
            "timer self-decision is on by default"
        );
        assert!(
            !config.supervisor.proactive.categories.explore.enabled,
            "other categories stay opt-in"
        );
        assert_eq!(
            config.supervisor.proactive.categories.watch.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            config.supervisor.proactive.categories.explore.max_depth,
            SupervisorProactiveDepth::Ask
        );
        assert_eq!(
            config.supervisor.proactive.categories.timer.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            config.supervisor.proactive.categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert_eq!(
            config.supervisor.proactive.categories.watch.cooldown_secs,
            300
        );
        assert_eq!(config.supervisor.proactive.categories.watch.hourly_cap, 4);
        assert_eq!(config.supervisor.proactive.categories.watch.daily_cap, 20);
        assert!(
            !config
                .supervisor
                .proactive
                .categories
                .watch
                .allow_auto_ticket
        );
        assert!(config.supervisor.proactive.slow_judge.enabled);
        assert_eq!(config.supervisor.proactive.slow_judge.budget_per_hour, 10);
        assert_eq!(config.supervisor.proactive.slow_judge.temperature, 0.2);
        assert_eq!(config.supervisor.proactive.slow_judge.max_tokens, 4096);
    }

    #[test]
    fn proactive_old_config_without_proactive_section_keeps_defaults() {
        let config: ConfigModel =
            serde_yaml::from_str("supervisor:\n  mode: daemon\n").expect("old config parses");
        assert_eq!(
            config.supervisor.proactive.mode,
            SupervisorProactiveMode::Active
        );
        assert!(config.supervisor.proactive.categories.watch.enabled);
        assert!(config.supervisor.proactive.categories.timer.enabled);
        assert!(!config.supervisor.proactive.categories.explore.enabled);
    }

    #[test]
    fn proactive_partial_watch_category_inherits_category_defaults() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  proactive:\n    categories:\n      watch:\n        max_depth: notify\n",
        )
        .expect("partial watch YAML parses");
        let watch = &config.supervisor.proactive.categories.watch;
        assert!(watch.enabled, "watch defaults to enabled");
        assert_eq!(watch.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(watch.cooldown_secs, 300);
        assert_eq!(watch.hourly_cap, 4);
        assert_eq!(watch.daily_cap, 20);
        assert!(!watch.allow_auto_ticket);
        let categories = &config.supervisor.proactive.categories;
        assert!(!categories.explore.enabled);
        assert_eq!(categories.explore.max_depth, SupervisorProactiveDepth::Ask);
        assert!(categories.timer.enabled, "timer defaults to enabled");
        assert_eq!(categories.timer.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(
            categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
    }

    #[test]
    fn proactive_partial_explore_category_inherits_category_defaults() {
        let config: ConfigModel = serde_yaml::from_str(
            "supervisor:\n  proactive:\n    categories:\n      explore:\n        enabled: true\n",
        )
        .expect("partial explore YAML parses");
        let explore = &config.supervisor.proactive.categories.explore;
        assert!(explore.enabled);
        assert_eq!(explore.max_depth, SupervisorProactiveDepth::Ask);
        assert_eq!(explore.cooldown_secs, 300);
        assert_eq!(explore.hourly_cap, 4);
        assert_eq!(explore.daily_cap, 20);
        assert!(!explore.allow_auto_ticket);
    }

    #[test]
    fn proactive_full_categories_yaml_preserves_values() {
        let yaml = r#"
supervisor:
  proactive:
    categories:
      watch:
        enabled: true
        max_depth: act
        cooldown_secs: 60
        hourly_cap: 2
        daily_cap: 10
        allow_auto_ticket: true
      explore:
        enabled: true
        max_depth: ask
        cooldown_secs: 120
        hourly_cap: 3
        daily_cap: 15
        allow_auto_ticket: true
      timer:
        enabled: true
        max_depth: notify
        cooldown_secs: 180
        hourly_cap: 5
        daily_cap: 25
        allow_auto_ticket: false
      review:
        enabled: true
        max_depth: observe
        cooldown_secs: 240
        hourly_cap: 6
        daily_cap: 30
        allow_auto_ticket: true
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("full categories YAML parses");
        let categories = &config.supervisor.proactive.categories;
        assert_eq!(categories.watch.max_depth, SupervisorProactiveDepth::Act);
        assert_eq!(categories.watch.cooldown_secs, 60);
        assert_eq!(categories.watch.hourly_cap, 2);
        assert_eq!(categories.watch.daily_cap, 10);
        assert!(categories.watch.allow_auto_ticket);
        assert_eq!(categories.explore.max_depth, SupervisorProactiveDepth::Ask);
        assert_eq!(categories.explore.cooldown_secs, 120);
        assert_eq!(categories.explore.hourly_cap, 3);
        assert_eq!(categories.explore.daily_cap, 15);
        assert!(categories.explore.allow_auto_ticket);
        assert_eq!(categories.timer.max_depth, SupervisorProactiveDepth::Notify);
        assert_eq!(categories.timer.cooldown_secs, 180);
        assert_eq!(categories.timer.hourly_cap, 5);
        assert_eq!(categories.timer.daily_cap, 25);
        assert!(!categories.timer.allow_auto_ticket);
        assert_eq!(
            categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert_eq!(categories.review.cooldown_secs, 240);
        assert_eq!(categories.review.hourly_cap, 6);
        assert_eq!(categories.review.daily_cap, 30);
        assert!(categories.review.allow_auto_ticket);
    }

    #[test]
    fn proactive_config_parses_full_yaml() {
        let yaml = r#"
supervisor:
  proactive:
    mode: active
    max_open_cards: 3
    quiet_hours:
      start: "23:00"
      end: "07:30"
      timezone: UTC
    categories:
      watch:
        enabled: true
        max_depth: act
        cooldown_secs: 60
        hourly_cap: 2
        daily_cap: 10
        allow_auto_ticket: true
      explore:
        enabled: true
        max_depth: ask
      timer:
        enabled: true
        max_depth: notify
      review:
        enabled: true
        max_depth: observe
    slow_judge:
      enabled: true
      budget_per_hour: 5
      temperature: 0.5
      max_tokens: 1024
"#;
        let config: ConfigModel = serde_yaml::from_str(yaml).expect("full proactive YAML parses");
        let proactive = &config.supervisor.proactive;
        assert_eq!(proactive.mode, SupervisorProactiveMode::Active);
        assert_eq!(proactive.mode.as_str(), "active");
        assert_eq!(proactive.max_open_cards, 3);
        let quiet = proactive.quiet_hours.as_ref().expect("quiet hours");
        assert_eq!(quiet.start, "23:00");
        assert_eq!(quiet.end, "07:30");
        assert_eq!(quiet.timezone, "UTC");
        assert!(proactive.categories.watch.enabled);
        assert_eq!(
            proactive.categories.watch.max_depth,
            SupervisorProactiveDepth::Act
        );
        assert_eq!(proactive.categories.watch.cooldown_secs, 60);
        assert_eq!(proactive.categories.watch.hourly_cap, 2);
        assert_eq!(proactive.categories.watch.daily_cap, 10);
        assert!(proactive.categories.watch.allow_auto_ticket);
        assert_eq!(
            proactive.categories.explore.max_depth,
            SupervisorProactiveDepth::Ask
        );
        assert_eq!(
            proactive.categories.timer.max_depth,
            SupervisorProactiveDepth::Notify
        );
        assert_eq!(
            proactive.categories.review.max_depth,
            SupervisorProactiveDepth::Observe
        );
        assert!(proactive.slow_judge.enabled);
        assert_eq!(proactive.slow_judge.budget_per_hour, 5);
        assert_eq!(proactive.slow_judge.temperature, 0.5);
        assert_eq!(proactive.slow_judge.max_tokens, 1024);
        assert_eq!(
            "shadow".parse::<SupervisorProactiveMode>(),
            Ok(SupervisorProactiveMode::Shadow)
        );
        assert_eq!(
            "act".parse::<SupervisorProactiveDepth>(),
            Ok(SupervisorProactiveDepth::Act)
        );
    }
}
