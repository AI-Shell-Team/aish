use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::{
    default_max_chars, default_max_consecutive_compact_failures, default_max_items,
    default_max_lines, default_micro_keep_recent_messages, default_shell_keep_recent_commands,
    default_summary_max_tokens, default_true,
};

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
