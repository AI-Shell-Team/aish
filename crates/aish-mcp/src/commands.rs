//! `/mcp` command parsing and configuration edits.
//!
//! Three jobs:
//!
//! - [`parse_command`] turns the argv the shell already split into a
//!   [`McpCommand`]. It never touches the filesystem and never produces
//!   user-facing prose: errors are short technical strings the shell renders
//!   with its own locale.
//! - [`add_to_config`] / [`remove_from_config`] / [`set_enabled_in_config`] /
//!   [`set_trust_in_config`] apply one change to the `mcp:` section of an
//!   [`McpConfig`]. They are pure; writing the file is the shell's job.
//! - [`merge_into_document`] is the other half of that write: it folds a typed
//!   [`McpConfig`] back into the raw `config.yaml` document, so every key the
//!   typed model does not own survives an edit.

mod config;
mod merge;
mod parse;

#[cfg(test)]
mod tests;

pub use config::{
    add_to_config, remove_from_config, server_names, set_enabled_in_config, set_trust_in_config,
};
pub use merge::merge_into_document;
pub use parse::{parse_command, AddArgs, McpCommand};
