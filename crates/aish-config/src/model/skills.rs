use serde::{Deserialize, Serialize};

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
