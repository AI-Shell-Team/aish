use std::collections::BTreeMap;

use aish_config::{McpConfig, McpServerConfig};

use crate::types::{TransportKind, TrustLevel};

use super::AddArgs;

/// Add one server to the `mcp.servers` list and return the entry as written.
///
/// The transport defaults to `http` when a URL was given and to `stdio`
/// otherwise. A `stdio` server needs a command, an `http` server needs a URL,
/// and the name must be non-empty (the caller reports that as it likes).
pub fn add_to_config(config: &mut McpConfig, args: &AddArgs) -> Result<McpServerConfig, String> {
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "a server name is required".to_string())?
        .to_string();
    if config.servers.iter().any(|server| server.name == name) {
        return Err(format!("a server named `{name}` is already configured"));
    }

    let transport = args.transport.unwrap_or(if args.url.is_some() {
        TransportKind::Http
    } else {
        TransportKind::Stdio
    });
    match transport {
        TransportKind::Stdio => {
            if args.command.is_empty() {
                return Err(format!(
                    "the stdio transport of `{name}` needs a command (`-- <command> [args...]`) or `--url`"
                ));
            }
            if args.url.is_some() {
                return Err("`--url` and `-- <command>` are mutually exclusive".to_string());
            }
        }
        TransportKind::Http => {
            if args
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .is_none()
            {
                return Err(format!(
                    "the http transport of `{name}` needs `--url <url>`"
                ));
            }
            if !args.command.is_empty() {
                return Err("`--url` and `-- <command>` are mutually exclusive".to_string());
            }
        }
    }

    let mut headers: BTreeMap<String, String> = args.headers.iter().cloned().collect();
    // The single place an `Authorization` header is built: from `--token`, or
    // from a wizard that filled `token` without building the header. An
    // explicitly configured `Authorization` header (any casing) always wins, and
    // is never duplicated — `parse_add` deliberately keeps the token out of
    // `headers`.
    if let Some(token) = args
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        if !headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
        {
            headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        }
    }

    let server = McpServerConfig {
        name,
        transport: transport.as_str().to_string(),
        enabled: true,
        command: args.command.first().cloned(),
        args: args.command.iter().skip(1).cloned().collect(),
        env: args.env.iter().cloned().collect(),
        cwd: None,
        url: args.url.clone(),
        headers,
        request_timeout_ms: args.timeout_ms,
        // An empty trust/side-effects value means "not configured": the
        // resolver turns it into `ask`/`unknown`, which is the safe default.
        trust: args
            .trust
            .map(|level| level.as_str().to_string())
            .unwrap_or_default(),
        side_effects: args
            .side_effects
            .map(|effects| effects.as_str().to_string())
            .unwrap_or_default(),
        tools: BTreeMap::new(),
        max_output_bytes: args.max_output_bytes,
        // Empty means the default `gateway` exposure.
        expose: args
            .expose
            .map(|mode| mode.as_str().to_string())
            .unwrap_or_default(),
    };
    config.servers.push(server.clone());
    Ok(server)
}

/// Drop one server from the configuration.
pub fn remove_from_config(config: &mut McpConfig, name: &str) -> Result<(), String> {
    let before = config.servers.len();
    config.servers.retain(|server| server.name != name);
    if config.servers.len() == before {
        return Err(format!("no MCP server named `{name}` is configured"));
    }
    Ok(())
}

/// Flip one server's `enabled` flag; every other parameter is untouched.
pub fn set_enabled_in_config(
    config: &mut McpConfig,
    name: &str,
    enabled: bool,
) -> Result<(), String> {
    let Some(server) = config.servers.iter_mut().find(|server| server.name == name) else {
        return Err(format!("no MCP server named `{name}` is configured"));
    };
    server.enabled = enabled;
    Ok(())
}

/// Set the trust level of one tool, or of the whole server when `tool` is `*`.
pub fn set_trust_in_config(
    config: &mut McpConfig,
    server: &str,
    tool: &str,
    level: TrustLevel,
) -> Result<(), String> {
    let tool = tool.trim();
    if tool.is_empty() {
        return Err("the tool name must not be empty".to_string());
    }
    let Some(entry) = config.servers.iter_mut().find(|entry| entry.name == server) else {
        return Err(format!("no MCP server named `{server}` is configured"));
    };
    if tool == crate::types::ANY_TOOL {
        entry.trust = level.as_str().to_string();
    } else {
        entry
            .tools
            .insert(tool.to_string(), level.as_str().to_string());
    }
    Ok(())
}

/// Every configured server name, in configuration order (for completion).
pub fn server_names(config: &McpConfig) -> Vec<String> {
    config
        .servers
        .iter()
        .map(|server| server.name.clone())
        .collect()
}
