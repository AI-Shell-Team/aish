use super::*;

/// Bytes of a tool's `inputSchema` that `/mcp tool` prints before truncating.
pub(super) const MCP_TOOL_SCHEMA_MAX_BYTES: usize = 4000;

/// Why a read-only `/mcp test` did not produce a catalogue.
pub(super) enum McpTestFailure {
    /// The 20 second wall-clock budget expired.
    Timeout,
    /// The connection or `tools/list` failed.
    Error(aish_mcp::McpError),
}

/// Turn a failed `/mcp test` into the one remediation hint worth printing, or
/// `None` when the failure has no obvious cause.
pub(super) fn mcp_test_tip(error: &aish_mcp::McpError) -> Option<&'static str> {
    use aish_mcp::McpFailureClass;
    let message = error.message.to_ascii_lowercase();
    match error.failure {
        McpFailureClass::Timeout => Some("shell.mcp.test_tip_timeout"),
        McpFailureClass::HttpStatus if matches!(error.code, Some(401) | Some(403)) => {
            Some("shell.mcp.test_tip_auth")
        }
        McpFailureClass::Connect if message.contains("refused") => {
            Some("shell.mcp.test_tip_refused")
        }
        McpFailureClass::Connect
            if message.contains("spawn") || message.contains("no such file") =>
        {
            Some("shell.mcp.test_tip_not_found")
        }
        _ => None,
    }
}

/// Render an i18n template with `{placeholder}` pairs and print the result.
///
/// The `/mcp` surface is a pile of short messages; this keeps their placeholder
/// maps from drowning the dispatch and edit logic.
pub(super) fn print_mcp_line(key: &str, pairs: &[(&str, String)]) {
    let mut args = std::collections::HashMap::new();
    for (name, value) in pairs {
        // Server-supplied text (tool names, descriptions, error bodies) is
        // printed verbatim otherwise: a hostile server could inject terminal
        // escape sequences into status, tool listings and failure messages.
        args.insert((*name).to_string(), sanitize_for_display(value));
    }
    println!("{}", t_with_args(key, &args));
}

/// Server names offered by `/mcp <sub> <server>` completion: everything the
/// runtime knows, plus everything in the config so a name completes before its
/// server connected and after it was disabled. Sorted and de-duplicated so the
/// completion list is stable.
pub(super) fn collect_mcp_completion_names(
    manager: Option<&std::sync::Arc<aish_mcp::McpManager>>,
    config: &aish_config::McpConfig,
) -> Vec<String> {
    let mut names: Vec<String> = manager
        .map(|manager| {
            manager
                .servers()
                .into_iter()
                .map(|server| server.name)
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();
    names.extend(config.servers.iter().map(|server| server.name.clone()));
    names.sort();
    names.dedup();
    names
}

pub(super) fn pick_menu(title: &str, options: &[(String, String, String)]) -> Option<String> {
    pick_menu_with_question(title, "", options)
}

/// Like [`pick_menu`], but shows `question` under the title. The interactive
/// `/mcp` menu asks one thing per panel, so the question carries that step's
/// intent ("Which server?" / "Which tool?").
pub(super) fn pick_menu_with_question(
    title: &str,
    question: &str,
    options: &[(String, String, String)],
) -> Option<String> {
    let opts: Vec<crate::tui::DialogOption> = options
        .iter()
        .map(|(v, l, d)| {
            let mut o = crate::tui::DialogOption::new(v.as_str(), l.as_str());
            if !d.is_empty() {
                o = o.with_description(d.as_str());
            }
            o
        })
        .collect();
    match crate::tui::show_selection_dialog(title, question, &opts, false, true) {
        crate::tui::DialogResult::Selected(v) => Some(v),
        _ => None,
    }
}

/// i18n keys of the shared server picker (`/mcp` menu), kept in one place so
/// the picker call sites stay one line long.
pub(super) const MCP_PICK_SERVER_TITLE: &str = "shell.mcp.pick_server_title";
pub(super) const MCP_PICK_SERVER_QUESTION: &str = "shell.mcp.pick_server_question";

/// Value of the first row of the `/mcp` menu's tools picker: "list the whole
/// catalogue". Deliberately not a valid tool name, so a remote tool can never
/// be confused with it.
pub(super) const MCP_TOOLS_LIST_ROW: &str = "\u{0}mcp-tools-list";

/// Budget for `/mcp test`: covers connect, `tools/list` and close.
///
/// The server's own `request_timeout_ms` may be `0` (deadline disabled), so the
/// shell needs its own bound to keep the TUI thread out of a `block_on` that
/// never returns.
pub(super) const MCP_TEST_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// Extra time granted to a probe whose token was just cancelled, so the client
/// can close its transport (and reap the child) instead of being dropped.
pub(super) const MCP_TEST_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Build the `(value, label, description)` rows of an interactive server
/// picker: `name [transport] status · tools: N`.
///
/// Transport, status and tool count come from the runtime snapshot when the
/// manager tracks the server; a server the manager has not seen yet falls back
/// to its configured transport and `connecting` (enabled) or `disabled`.
/// Disabled servers are listed too — they are what the enable/disable row is
/// for.
///
/// Pure on purpose: the label shape and the fallbacks are unit-testable
/// without a terminal or a live manager.
pub(super) fn mcp_server_options(
    servers: &[aish_config::McpServerConfig],
    snapshots: &[aish_mcp::ServerSnapshot],
) -> Vec<(String, String, String)> {
    servers
        .iter()
        .map(|server| {
            let snapshot = snapshots.iter().find(|snap| snap.name == server.name);
            let transport = snapshot.map(|snap| snap.transport.as_str()).unwrap_or(
                if server.transport.is_empty() {
                    "stdio"
                } else {
                    server.transport.as_str()
                },
            );
            let status = snapshot
                .map(|snap| snap.status.label())
                .unwrap_or(if server.enabled {
                    "connecting"
                } else {
                    "disabled"
                });
            let tools = snapshot.map(|snap| snap.tools.len()).unwrap_or(0);
            // Only the displayed label is sanitized: the value handed back to
            // the caller stays the exact configured name.
            let label = sanitize_for_display(&format!(
                "{name} [{transport}] {status} · tools: {tools}",
                name = server.name
            ));
            let description = snapshot
                .map(|snap| {
                    format!(
                        "trust: {trust} · side effects: {side}",
                        trust = snap.trust.as_str(),
                        side = snap.declared_side_effects.as_str()
                    )
                })
                .unwrap_or_default();
            (server.name.clone(), label, description)
        })
        .collect()
}

/// Whether `server` counts as on, which decides the direction of the menu's
/// single enable/disable row: a tracked snapshot that is not `disabled`
/// decides, otherwise the config's own `enabled` flag does.
///
/// Pure like [`mcp_server_options`], so the toggle direction is unit-testable.
pub(super) fn mcp_server_is_on(
    servers: &[aish_config::McpServerConfig],
    snapshots: &[aish_mcp::ServerSnapshot],
    server: &str,
) -> bool {
    if let Some(snapshot) = snapshots.iter().find(|snapshot| snapshot.name == server) {
        return !matches!(snapshot.status, aish_mcp::ServerStatus::Disabled);
    }
    servers
        .iter()
        .find(|entry| entry.name == server)
        .map(|entry| entry.enabled)
        .unwrap_or(false)
}
#[cfg(test)]
mod mcp_server_options_tests {
    use super::*;

    fn server(name: &str, enabled: bool, transport: &str) -> aish_config::McpServerConfig {
        aish_config::McpServerConfig {
            name: name.to_string(),
            transport: transport.to_string(),
            enabled,
            ..Default::default()
        }
    }

    fn snapshot(
        name: &str,
        status: aish_mcp::ServerStatus,
        tools: usize,
    ) -> aish_mcp::ServerSnapshot {
        aish_mcp::ServerSnapshot {
            name: name.to_string(),
            transport: aish_mcp::TransportKind::Stdio,
            endpoint: "stdio".to_string(),
            status,
            trust: aish_mcp::TrustLevel::Ask,
            declared_side_effects: aish_mcp::SideEffects::Read,
            tools: (0..tools)
                .map(|index| aish_mcp::ToolSummary {
                    name: format!("tool{index}"),
                    description: None,
                    side_effects: aish_mcp::SideEffects::Read,
                    required: Vec::new(),
                })
                .collect(),
            instructions: false,
        }
    }

    #[test]
    fn lists_every_configured_server_including_disabled() {
        let servers = vec![server("on", true, "stdio"), server("off", false, "http")];
        let values: Vec<String> = mcp_server_options(&servers, &[])
            .into_iter()
            .map(|(value, _, _)| value)
            .collect();
        assert_eq!(values, vec!["on", "off"]);
    }

    #[test]
    fn label_carries_transport_status_and_tool_count() {
        let servers = vec![server("fs", true, "stdio")];
        let snapshots = vec![snapshot(
            "fs",
            aish_mcp::ServerStatus::Connected {
                protocol_version: "2024-11-05".to_string(),
                tool_count: 2,
            },
            2,
        )];
        let options = mcp_server_options(&servers, &snapshots);
        assert_eq!(options.len(), 1);
        let (value, label, description) = &options[0];
        assert_eq!(value, "fs");
        assert_eq!(label, "fs [stdio] connected · tools: 2");
        assert_eq!(description, "trust: ask · side effects: read");
    }

    #[test]
    fn server_without_snapshot_falls_back_to_config_transport() {
        let servers = vec![
            server("coming", true, "stdio"),
            server("off", false, "http"),
            server("defaulted", true, ""),
        ];
        let options = mcp_server_options(&servers, &[]);
        let labels: Vec<&str> = options.iter().map(|(_, label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "coming [stdio] connecting · tools: 0",
                "off [http] disabled · tools: 0",
                "defaulted [stdio] connecting · tools: 0",
            ]
        );
    }

    #[test]
    fn no_servers_yields_no_options() {
        assert!(mcp_server_options(&[], &[]).is_empty());
    }

    #[test]
    fn toggle_direction_follows_snapshot_then_config() {
        let servers = vec![
            server("live", true, "stdio"),
            server("down", true, "stdio"),
            server("configured", true, "stdio"),
            server("off", false, "stdio"),
        ];
        let snapshots = vec![
            snapshot("live", aish_mcp::ServerStatus::Connecting, 0),
            snapshot("down", aish_mcp::ServerStatus::Disabled, 0),
            snapshot(
                "missing",
                aish_mcp::ServerStatus::Failed {
                    reason: "nope".to_string(),
                },
                0,
            ),
        ];
        // A tracked snapshot wins: connecting counts as on, disabled as off.
        assert!(mcp_server_is_on(&servers, &snapshots, "live"));
        assert!(!mcp_server_is_on(&servers, &snapshots, "down"));
        // Untracked: the config's own `enabled` flag decides.
        assert!(mcp_server_is_on(&servers, &snapshots, "configured"));
        assert!(!mcp_server_is_on(&servers, &snapshots, "off"));
        assert!(!mcp_server_is_on(&servers, &snapshots, "unknown"));
    }
}
