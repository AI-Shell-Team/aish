use crate::config::ExposeMode;
use crate::types::{SideEffects, TransportKind, TrustLevel};

/// Parsed `/mcp` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpCommand {
    /// `/mcp`, `/mcp status`, `/mcp list`: show every server.
    Status,
    /// `/mcp help`: show the command list.
    Help,
    /// `/mcp tools [server]`: list the tools of one server, or of all of them.
    Tools {
        server: Option<String>,
    },
    /// `/mcp tool <server> <tool>`: show one tool.
    Tool {
        server: String,
        tool: String,
    },
    /// `/mcp add ...`: quick-add, or the wizard when nothing was given.
    Add(AddArgs),
    Remove {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Trust {
        server: String,
        tool: String,
        level: TrustLevel,
    },
    Test {
        name: String,
    },
    Reload,
    Reconnect {
        name: String,
    },
    Unknown(String),
}

/// Arguments of `/mcp add`, filled from flags (quick-add) or by the wizard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddArgs {
    /// Server name; `None` until the first positional argument or the wizard
    /// fills it, and `add_to_config` rejects an empty one.
    pub name: Option<String>,
    /// Requested transport; `None` makes `add_to_config` pick `http` when a
    /// URL was given and `stdio` otherwise.
    pub transport: Option<TransportKind>,
    /// `-- <cmd> [args...]`, or what the wizard collected.
    pub command: Vec<String>,
    /// Endpoint of an `http` server.
    pub url: Option<String>,
    /// `--token <t>` becomes an `Authorization: Bearer <t>` header when no
    /// `Authorization` header was given explicitly (`add_to_config` is the one
    /// place that builds it).
    pub token: Option<String>,
    /// Trust level to configure; `None` keeps the safe `ask` default.
    pub trust: Option<TrustLevel>,
    /// Declared side-effect scope; `None` keeps `unknown`, the most dangerous
    /// default, so an undeclared server is never auto-approved.
    pub side_effects: Option<SideEffects>,
    /// Per-request deadline in milliseconds (`0` disables the client-side
    /// deadline).
    pub timeout_ms: Option<u64>,
    /// Cap on the bytes one tool call may return before truncation.
    pub max_output_bytes: Option<usize>,
    /// `--expose gateway|tools`; `None` means the default `gateway` exposure.
    pub expose: Option<ExposeMode>,
    /// Extra environment variables (`KEY=VALUE`) for a stdio child.
    pub env: Vec<(String, String)>,
    /// Extra HTTP headers for an `http` server; `--token` deliberately stays
    /// out of this list.
    pub headers: Vec<(String, String)>,
}

/// Parse the argv of a `/mcp` invocation (without `/mcp` itself).
///
/// Subcommands are matched case-insensitively and `rm`/`list` are aliases. An
/// unknown subcommand is [`McpCommand::Unknown`] rather than an error, so the
/// shell can suggest the closest name; an unknown *flag* is an error, because
/// silently dropping a flag would configure the wrong server.
pub fn parse_command(args: &[&str]) -> Result<McpCommand, String> {
    let Some((subcommand, rest)) = args.split_first() else {
        // A bare `/mcp` is the status view.
        return Ok(McpCommand::Status);
    };
    match subcommand.to_ascii_lowercase().as_str() {
        "status" | "list" => Ok(McpCommand::Status),
        "help" => Ok(McpCommand::Help),
        "tools" => match rest {
            [] => Ok(McpCommand::Tools { server: None }),
            [server] => Ok(McpCommand::Tools {
                server: Some((*server).to_string()),
            }),
            _ => Err("`tools` takes at most one server name".to_string()),
        },
        "tool" => match rest {
            [server, tool] => Ok(McpCommand::Tool {
                server: (*server).to_string(),
                tool: (*tool).to_string(),
            }),
            _ => Err("`tool` requires a server name and a tool name".to_string()),
        },
        "add" => parse_add(rest).map(McpCommand::Add),
        "remove" | "rm" => single_name(rest, "remove").map(|name| McpCommand::Remove { name }),
        "enable" => single_name(rest, "enable").map(|name| McpCommand::Enable { name }),
        "disable" => single_name(rest, "disable").map(|name| McpCommand::Disable { name }),
        "trust" => match rest {
            [server, tool, level] => {
                let level = TrustLevel::parse(level).ok_or_else(|| {
                    format!("unknown trust level `{level}` (expected `ask`, `allow` or `block`)")
                })?;
                Ok(McpCommand::Trust {
                    server: (*server).to_string(),
                    tool: (*tool).to_string(),
                    level,
                })
            }
            _ => Err(
                "`trust` requires a server name, a tool name (`*` for the whole server) and a level"
                    .to_string(),
            ),
        },
        "test" => single_name(rest, "test").map(|name| McpCommand::Test { name }),
        "reload" => Ok(McpCommand::Reload),
        "reconnect" => single_name(rest, "reconnect").map(|name| McpCommand::Reconnect { name }),
        other => Ok(McpCommand::Unknown(other.to_string())),
    }
}

/// Parse `add` arguments.
///
/// Both flag spellings work (`--timeout 5000` and `--timeout=5000`) and
/// everything after `--` is the child command line.
fn parse_add(args: &[&str]) -> Result<AddArgs, String> {
    let mut parsed = AddArgs::default();
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index];
        index += 1;

        if arg == "--" {
            parsed.command = args[index..]
                .iter()
                .map(|value| (*value).to_string())
                .collect();
            break;
        }
        let Some(option) = arg.strip_prefix("--") else {
            if parsed.name.is_none() {
                parsed.name = Some(arg.to_string());
                continue;
            }
            return Err(format!("unexpected argument: {arg}"));
        };

        let (flag, inline) = match option.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (option, None),
        };
        match flag {
            "transport" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.transport = Some(match value.to_ascii_lowercase().as_str() {
                    "stdio" => TransportKind::Stdio,
                    "http" => TransportKind::Http,
                    other => {
                        return Err(format!(
                            "unknown transport `{other}` (expected `stdio` or `http`)"
                        ))
                    }
                });
            }
            "trust" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.trust = Some(TrustLevel::parse(&value).ok_or_else(|| {
                    format!("unknown trust level `{value}` (expected `ask`, `allow` or `block`)")
                })?);
            }
            "side-effects" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.side_effects = Some(SideEffects::parse(&value).ok_or_else(|| {
                    format!(
                        "unknown side effects `{value}` (expected `read`, `network`, `write` or `unknown`)"
                    )
                })?);
            }
            "timeout" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.timeout_ms = Some(
                    value
                        .parse()
                        .map_err(|_| format!("`--timeout` expects milliseconds, got `{value}`"))?,
                );
            }
            "max-output" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.max_output_bytes = Some(value.parse().map_err(|_| {
                    format!("`--max-output` expects a number of bytes, got `{value}`")
                })?);
            }
            "expose" => {
                let value = take_value(args, &mut index, flag, inline)?;
                parsed.expose = Some(match value.trim().to_ascii_lowercase().as_str() {
                    "gateway" => ExposeMode::Gateway,
                    "tools" => ExposeMode::Tools,
                    _ => {
                        return Err(format!(
                            "invalid --expose value: {value} (expected gateway or tools)"
                        ))
                    }
                });
            }
            "env" => {
                let value = take_value(args, &mut index, flag, inline)?;
                let (key, value) = split_pair(&value, "--env")?;
                parsed.env.push((key.to_string(), value.to_string()));
            }
            "header" => {
                let value = take_value(args, &mut index, flag, inline)?;
                let (key, value) = split_pair(&value, "--header")?;
                parsed.headers.push((key.to_string(), value.to_string()));
            }
            "url" => {
                parsed.url = Some(take_value(args, &mut index, flag, inline)?);
            }
            "token" => {
                // Recorded only; `add_to_config` materializes the
                // `Authorization` header, so `--token t --header
                // authorization=...` cannot end up with two of them.
                parsed.token = Some(take_value(args, &mut index, flag, inline)?);
            }
            other => return Err(format!("unknown option: --{other}")),
        }
    }

    if parsed.url.is_some() && !parsed.command.is_empty() {
        return Err("`--url` and `-- <command>` are mutually exclusive".to_string());
    }
    if let Some(url) = parsed.url.as_mut() {
        let trimmed = url.trim().to_string();
        *url = if trimmed.is_empty() || trimmed.contains("://") {
            trimmed
        } else {
            format!("https://{trimmed}")
        };
    }
    // An empty name means the user asked for the wizard, not for a server
    // literally named "".
    if parsed.name.as_deref().map(str::trim).map(str::is_empty) == Some(true) {
        parsed.name = None;
    }
    Ok(parsed)
}

/// One server name, exactly.
fn single_name(args: &[&str], subcommand: &str) -> Result<String, String> {
    match args {
        [name] if !name.trim().is_empty() => Ok((*name).to_string()),
        [] | [_] => Err(format!("`{subcommand}` requires a server name")),
        _ => Err(format!("`{subcommand}` takes exactly one server name")),
    }
}

/// The value of a flag, either `--flag=value` or the next argument.
fn take_value(
    args: &[&str],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value.to_string());
    }
    match args.get(*index) {
        Some(value) => {
            *index += 1;
            Ok((*value).to_string())
        }
        None => Err(format!("`--{flag}` requires a value")),
    }
}

/// Split a `KEY=VALUE` flag payload.
fn split_pair<'a>(value: &'a str, flag: &str) -> Result<(&'a str, &'a str), String> {
    let (key, value) = value
        .split_once('=')
        .ok_or_else(|| format!("`{flag}` expects KEY=VALUE, got `{value}`"))?;
    if key.trim().is_empty() {
        return Err(format!("`{flag}` expects KEY=VALUE, got an empty key"));
    }
    Ok((key, value))
}
