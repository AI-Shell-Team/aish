// Suppress clippy lints that fire on Rust 1.95 stable but not on older versions.
#![allow(
    clippy::type_complexity,
    clippy::redundant_closure,
    clippy::match_like_matches_macro,
    clippy::option_as_ref_deref,
    clippy::field_reassign_with_default,
    clippy::len_zero,
    clippy::borrowed_box,
    clippy::new_without_default,
    clippy::needless_borrow,
    clippy::manual_strip,
    clippy::too_many_arguments
)]

pub mod loader;
pub mod model;

pub use loader::ConfigLoader;
pub use model::{
    compile_remote_danger_patterns, ApiAccountConfig, ConfigModel, InlineCompletionConfig,
    McpConfig, McpServerConfig, MemoryConfig, OutputOffloadConfig, ReasoningEffort, RegistrySource,
    SkillsConfig, SupervisorAutonomy, SupervisorConfig, SupervisorExploreConfig, SupervisorMode,
    SupervisorProactiveCategories, SupervisorProactiveCategoryConfig, SupervisorProactiveConfig,
    SupervisorProactiveDepth, SupervisorProactiveMode, SupervisorQuietHours,
    SupervisorSlowJudgeConfig, SupervisorWatchConfig, SupervisorWatchItemConfig,
    TerminalResizeMode, ToolArgPreviewConfig, DEFAULT_SUPERVISOR_MAX_TURNS,
};
