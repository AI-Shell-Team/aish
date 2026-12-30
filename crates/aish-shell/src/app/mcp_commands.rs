use super::*;

impl AishShell {
    /// Handle `/mcp <subcommand>`, dispatched through
    /// [`aish_mcp::parse_command`] so the flag surface has exactly one
    /// definition (the same one `aish_mcp` tests).
    ///
    /// `/mcp` with no argument and `/mcp list` are aliases of `/mcp status`.
    /// Unlike the read-only commands, `add`/`remove`/`enable`/`disable`/`trust`
    /// also work when no manager exists yet — that is the point: the first
    /// server can only be added from here.
    pub(super) fn handle_mcp_command(&mut self, parts: &[&str]) {
        let args: Vec<&str> = parts.iter().skip(1).copied().collect();
        let command = match aish_mcp::parse_command(&args) {
            Ok(command) => command,
            Err(error) => {
                self.report_mcp_parse_error(&args, &error);
                return;
            }
        };

        match command {
            aish_mcp::McpCommand::Status => {
                self.print_mcp_status();
                // Bare `/mcp` (no subcommand) continues into the interactive
                // menu; an explicit `status`/`list` stays a plain report so
                // scripts and copied output keep working.
                if args.is_empty() {
                    let manager = self.mcp_manager.clone();
                    self.mcp_menu(manager.as_ref());
                }
            }
            aish_mcp::McpCommand::Help => println!("{}", t("shell.mcp.help")),
            aish_mcp::McpCommand::Tools { server } => self.print_mcp_tools(server.as_deref()),
            aish_mcp::McpCommand::Tool { server, tool } => {
                self.print_mcp_tool_detail(&server, &tool)
            }
            aish_mcp::McpCommand::Add(args) => {
                // Nothing named and nothing pointed at: run the wizard.
                let wizard = args.name.is_none() && args.command.is_empty() && args.url.is_none();
                let args = if wizard {
                    match self.run_mcp_add_wizard() {
                        Some(args) => args,
                        None => {
                            println!("{}", t("shell.mcp.add_cancelled"));
                            return;
                        }
                    }
                } else {
                    args
                };
                self.apply_mcp_add(args);
            }
            aish_mcp::McpCommand::Remove { name } => self.apply_mcp_remove(&name),
            aish_mcp::McpCommand::Enable { name } => self.apply_mcp_enabled(&name, true),
            aish_mcp::McpCommand::Disable { name } => self.apply_mcp_enabled(&name, false),
            aish_mcp::McpCommand::Trust {
                server,
                tool,
                level,
            } => self.apply_mcp_trust(&server, &tool, level),
            aish_mcp::McpCommand::Test { name } => self.run_mcp_test(&name),
            aish_mcp::McpCommand::Reload => match self.mcp_manager.clone() {
                Some(manager) => self.run_mcp_reload(&manager),
                None => self.print_mcp_inactive_hint(),
            },
            aish_mcp::McpCommand::Reconnect { name } => match self.mcp_manager.clone() {
                Some(manager) => self.run_mcp_reconnect(&manager, Some(&name)),
                None => println!("{}", t("shell.mcp.runtime_unavailable")),
            },
            aish_mcp::McpCommand::Unknown(sub) => {
                print_mcp_line("shell.mcp.unknown_subcommand", &[("sub", sub)]);
                println!("{}", t("shell.mcp.help"));
            }
        }
    }

    /// Report a malformed `/mcp` invocation.
    ///
    /// `parse_command` returns short technical messages; map them onto the few
    /// user-facing shapes: a missing name, a bad `add` flag, a bad `trust`
    /// level, and anything else plus the command list.
    pub(super) fn report_mcp_parse_error(&self, args: &[&str], error: &str) {
        let sub = args.first().copied().unwrap_or("");
        if error.contains("requires") || error.contains("takes exactly one") {
            print_mcp_line("shell.mcp.missing_server_arg", &[("sub", sub.to_string())]);
        } else if sub.eq_ignore_ascii_case("add") {
            print_mcp_line("shell.mcp.add_failed", &[("error", error.to_string())]);
        } else if sub.eq_ignore_ascii_case("trust") {
            print_mcp_line("shell.mcp.trust_failed", &[("error", error.to_string())]);
        } else {
            print_mcp_line("shell.mcp.unknown_subcommand", &[("sub", sub.to_string())]);
            println!("{}", t("shell.mcp.help"));
        }
    }

    /// Print the "nothing to do here" hint for a command that needs a live
    /// manager: which of the two cases applies (nothing configured vs.
    /// configured but inactive) is what tells the user which knob to turn.
    pub(super) fn print_mcp_inactive_hint(&self) {
        let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);
        if settings.servers.is_empty() {
            println!("{}", t("shell.mcp.no_servers"));
            println!("{}", t("shell.mcp.help_hint"));
        } else {
            println!("{}", t("shell.mcp.disabled_hint"));
        }
    }

    /// `/mcp status` / `/mcp list`: one block per configured server followed by
    /// a summary line. Endpoints are already redacted by the manager; no
    /// credential ever reaches this output.
    pub(super) fn print_mcp_status(&self) {
        let Some(manager) = self.mcp_manager.clone() else {
            self.print_mcp_inactive_hint();
            return;
        };
        for line in aish_mcp::render_status(&manager) {
            println!("{}", sanitize_for_display(&line));
        }
        if let Some(line) = aish_mcp::render_summary_line(&manager) {
            println!("{}", sanitize_for_display(&line));
        }
        let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);
        if settings.servers.is_empty() {
            println!("{}", t("shell.mcp.help_hint"));
        }
    }

    /// `/mcp tools [server]`: list the tools one server advertised — or, with
    /// no server, every server that is currently running.
    pub(super) fn print_mcp_tools(&self, server: Option<&str>) {
        let Some(manager) = self.mcp_manager.clone() else {
            self.print_mcp_inactive_hint();
            return;
        };
        match server {
            Some(server) => {
                self.wait_for_mcp_catalogue(&manager, server);
                match aish_mcp::render_server_tools(&manager, server) {
                    Some(lines) => {
                        for line in lines {
                            println!("{}", sanitize_for_display(&line));
                        }
                    }
                    None => print_mcp_line(
                        "shell.mcp.unknown_server",
                        &[("server", server.to_string())],
                    ),
                }
            }
            None => {
                let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);
                if settings.servers.is_empty() {
                    println!("{}", t("shell.mcp.no_servers"));
                    return;
                }
                let names: Vec<String> = manager
                    .snapshots()
                    .into_iter()
                    .map(|snapshot| snapshot.name)
                    .collect();
                if names.is_empty() {
                    println!("{}", t("shell.mcp.disabled_hint"));
                    return;
                }
                for name in names {
                    self.wait_for_mcp_catalogue(&manager, &name);
                    if let Some(lines) = aish_mcp::render_server_tools(&manager, &name) {
                        for line in lines {
                            println!("{}", sanitize_for_display(&line));
                        }
                    }
                }
            }
        }
    }

    /// `/mcp tool <server> <tool>`: everything the trust model knows about one
    /// tool, so the user can see whether a call would prompt *before* making it.
    pub(super) fn print_mcp_tool_detail(&self, server: &str, tool: &str) {
        let Some(manager) = self.mcp_manager.clone() else {
            let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);
            if settings.server(server).is_none() {
                print_mcp_line(
                    "shell.mcp.unknown_server",
                    &[("server", server.to_string())],
                );
            } else {
                println!("{}", t("shell.mcp.runtime_unavailable"));
            }
            return;
        };
        let Some(settings) = manager.server(server) else {
            print_mcp_line(
                "shell.mcp.unknown_server",
                &[("server", server.to_string())],
            );
            return;
        };

        self.wait_for_mcp_catalogue(&manager, server);
        let definitions = manager.cached_tools(server).unwrap_or_default();
        let Some(definition) = definitions
            .into_iter()
            .find(|definition| definition.name == tool)
        else {
            print_mcp_line(
                "shell.mcp.tool_unknown",
                &[("server", server.to_string()), ("tool", tool.to_string())],
            );
            return;
        };

        print_mcp_line(
            "shell.mcp.tool_detail_header",
            &[("server", server.to_string()), ("tool", tool.to_string())],
        );
        print_mcp_line(
            "shell.mcp.tool_detail_description",
            &[(
                "description",
                definition.description.clone().unwrap_or_default(),
            )],
        );

        // The trust verdict is what the approval path would decide for a call
        // right now: declared scope combined with what the server reported,
        // then evaluated against the effective trust level.
        let declared = settings.side_effects;
        let reported = aish_mcp::reported_side_effects(&definition.annotations);
        let effective = aish_mcp::combine_side_effects(declared, reported);
        print_mcp_line(
            "shell.mcp.tool_detail_side_effects",
            &[
                ("declared", declared.as_str().to_string()),
                (
                    "reported",
                    reported
                        .map(|effects| effects.as_str())
                        .unwrap_or("none")
                        .to_string(),
                ),
                ("effective", effective.as_str().to_string()),
            ],
        );

        let trust = settings.effective_trust(tool);
        let verdict = match aish_mcp::evaluate_call_trust(trust, effective) {
            aish_mcp::TrustDecision::Allow => t("shell.mcp.verdict_allow"),
            aish_mcp::TrustDecision::Confirm => t("shell.mcp.verdict_confirm"),
            aish_mcp::TrustDecision::Block => t("shell.mcp.verdict_block"),
        };
        print_mcp_line(
            "shell.mcp.tool_detail_trust",
            &[("trust", trust.as_str().to_string()), ("verdict", verdict)],
        );

        let schema = definition
            .input_schema
            .as_ref()
            .and_then(|schema| serde_json::to_string_pretty(schema).ok())
            .unwrap_or_else(|| "{}".to_string());
        let (schema, _truncated) =
            aish_mcp::types::truncate_utf8(&schema, MCP_TOOL_SCHEMA_MAX_BYTES);
        print_mcp_line("shell.mcp.tool_detail_schema", &[("schema", schema)]);
    }

    /// Give a connecting server a short bounded window to finish its handshake
    /// so `/mcp tools` issued right after startup (or right after an `enable`)
    /// sees a real catalogue instead of a bare `connecting` line.
    pub(super) fn wait_for_mcp_catalogue(
        &self,
        manager: &std::sync::Arc<aish_mcp::McpManager>,
        server: &str,
    ) {
        if let Some(runtime) = &self.mcp_runtime {
            runtime.block_on(async {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    manager.cached_or_fetch_tools(server, None),
                )
                .await;
            });
        }
    }

    /// `/mcp add ...` (quick-add or wizard): stage the entry, write it, then
    /// bring the server and its gateway tool up.
    pub(super) fn apply_mcp_add(&mut self, args: aish_mcp::AddArgs) {
        let mut staging = self.config.mcp.clone();
        let entry = match aish_mcp::add_to_config(&mut staging, &args) {
            Ok(entry) => entry,
            Err(error) => {
                print_mcp_line("shell.mcp.add_failed", &[("error", error)]);
                return;
            }
        };
        let previous = std::mem::replace(&mut self.config.mcp, staging);
        if let Err(error) = self.commit_mcp_config(previous) {
            print_mcp_line("shell.mcp.config_write_failed", &[("error", error)]);
            return;
        }
        print_mcp_line(
            "shell.mcp.added",
            &[
                ("server", entry.name.clone()),
                ("transport", entry.transport.clone()),
                ("status", self.mcp_status_label(&entry.name)),
            ],
        );
    }

    /// `/mcp add` with no arguments: collect a server definition step by step.
    /// Returns `None` when the user cancels any step.
    pub(super) fn run_mcp_add_wizard(&self) -> Option<aish_mcp::AddArgs> {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        // Never accept an empty name: re-ask until the user types one or
        // cancels the prompt.
        let name = loop {
            let value = prompt_edit_value(&t("shell.mcp.add.name_prompt"), "", "", false)?;
            if !value.is_empty() {
                break value;
            }
        };
        let mut args = aish_mcp::AddArgs {
            name: Some(name),
            ..Default::default()
        };

        // Option labels are the config values themselves (`stdio`/`http`,
        // `ask`/`allow`/`block`, `read`/`network`/`write`/`unknown`), matching
        // how `/setting` presents its enumerations.
        let transport = match show_selection_dialog(
            &t("shell.mcp.add.transport_title"),
            &t("shell.mcp.add.transport_question"),
            &[
                DialogOption::new("stdio", "stdio"),
                DialogOption::new("http", "http"),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) if value == "stdio" => aish_mcp::TransportKind::Stdio,
            DialogResult::Selected(value) if value == "http" => aish_mcp::TransportKind::Http,
            _ => return None,
        };

        match transport {
            aish_mcp::TransportKind::Stdio => {
                let command = prompt_edit_value(&t("shell.mcp.add.command_prompt"), "", "", false)?;
                if command.is_empty() {
                    return None;
                }
                let extra = prompt_edit_optional(&t("shell.mcp.add.args_prompt"), "")?;
                let mut parts = vec![command];
                parts.extend(extra.split_whitespace().map(str::to_string));
                args.command = parts;
            }
            aish_mcp::TransportKind::Http => {
                let url = prompt_edit_value(&t("shell.mcp.add.url_prompt"), "", "", false)?;
                if url.is_empty() {
                    return None;
                }
                let token = prompt_edit_optional(&t("shell.mcp.add.token_prompt"), "")?;
                args.url = Some(url);
                if !token.is_empty() {
                    args.token = Some(token);
                }
            }
        }
        args.transport = Some(transport);

        args.trust = match show_selection_dialog(
            &t("shell.mcp.add.trust_title"),
            &t("shell.mcp.add.trust_question"),
            &[
                DialogOption::new("ask", "ask"),
                DialogOption::new("allow", "allow"),
                DialogOption::new("block", "block"),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) => aish_mcp::TrustLevel::parse(&value),
            _ => None,
        };
        args.trust?;

        // Exposure is picked before the side effects because it is the other
        // half of "how this server shows up": `gateway` (one discovery tool)
        // or `tools` (one tool per remote tool).
        args.expose = match show_selection_dialog(
            &t("shell.mcp.add.expose_title"),
            &t("shell.mcp.add.expose_question"),
            &[
                DialogOption::new("gateway", "gateway"),
                DialogOption::new("tools", "tools"),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) => aish_mcp::ExposeMode::parse(&value),
            _ => None,
        };
        args.expose?;

        args.side_effects = match show_selection_dialog(
            &t("shell.mcp.add.side_effects_title"),
            &t("shell.mcp.add.side_effects_question"),
            &[
                DialogOption::new("read", "read"),
                DialogOption::new("network", "network"),
                DialogOption::new("write", "write"),
                DialogOption::new("unknown", "unknown"),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) => aish_mcp::SideEffects::parse(&value),
            _ => None,
        };
        args.side_effects?;

        // The summary labels are the `mcp.servers` key names, so the text the
        // user confirms matches what lands in the config file.
        let target = match transport {
            aish_mcp::TransportKind::Stdio => args.command.join(" "),
            aish_mcp::TransportKind::Http => args.url.clone().unwrap_or_default(),
        };
        let summary = format!(
            "{name}\n{transport}: {target}\ntrust: {trust}\nexpose: {expose}\nside_effects: {side_effects}",
            name = args.name.as_deref().unwrap_or_default(),
            transport = transport.as_str(),
            trust = args.trust.map(|level| level.as_str()).unwrap_or("ask"),
            expose = args.expose.map(|mode| mode.as_str()).unwrap_or("gateway"),
            side_effects = args
                .side_effects
                .map(|effects| effects.as_str())
                .unwrap_or("unknown"),
        );
        let question = t_with_args("shell.mcp.add.confirm_summary", &{
            let mut map = std::collections::HashMap::new();
            map.insert("summary".to_string(), summary);
            map
        });

        match show_selection_dialog(
            &t("shell.mcp.add.confirm_title"),
            &question,
            &[
                DialogOption::new("yes", t("shell.mcp.add.confirm_yes")),
                DialogOption::new("no", t("shell.mcp.add.confirm_no")),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) if value == "yes" => Some(args),
            _ => None,
        }
    }

    /// Bare `/mcp`: pick one action from a panel, run it, and return.
    ///
    /// Every action that needs a server or a tool then walks its own panel
    /// (`mcp_pick_server` / `mcp_pick_tools_row` / `mcp_pick_tool` /
    /// `mcp_pick_trust_level`), so a user never types a name or a flag. The
    /// menu does not loop: one action per `/mcp`, which keeps the panels
    /// sequential (one panel exits before the next opens) and avoids nesting an
    /// async wait inside a panel.
    ///
    /// The top menu has nine rows so each one is reachable with the panel's
    /// 1-9 quick select; `Esc` leaves it (`shell.mcp.menu_cancelled`).
    ///
    /// `manager` is the runtime handle cloned by the caller, so the panels
    /// never hold a borrow of `self` across a config mutation.
    ///
    /// A cancelled panel (`Esc`) changes nothing and returns.
    pub(super) fn mcp_menu(&mut self, manager: Option<&std::sync::Arc<aish_mcp::McpManager>>) {
        // Exactly nine rows, so every row is reachable with the panel's 1-9
        // quick select. `tools` and `toggle` carry the rows that would have
        // needed a tenth and an eleventh.
        // A manager that exists but has no configured server (everything was
        // removed, or MCP is disabled) is the same dead end for every other
        // action, so the menu collapses to the wizard.
        let nothing_configured = manager
            .map(|manager| manager.settings().servers.is_empty())
            .unwrap_or(true);
        let options: Vec<(String, String, String)> = if manager.is_none() || nothing_configured {
            // Without a live manager only the wizard can do anything — and the
            // first server is created by it, never by hand-editing config.yaml.
            // The empty/inactive hints were already printed by
            // `print_mcp_status`; `Esc` leaves the menu.
            vec![("add".to_string(), t("shell.mcp.menu_add"), String::new())]
        } else {
            [
                ("add", "shell.mcp.menu_add"),
                ("tools", "shell.mcp.menu_tools"),
                ("test", "shell.mcp.menu_test"),
                ("trust", "shell.mcp.menu_trust"),
                ("toggle", "shell.mcp.menu_toggle"),
                ("reconnect", "shell.mcp.menu_reconnect"),
                ("reload", "shell.mcp.menu_reload"),
                ("remove", "shell.mcp.menu_remove"),
                ("help", "shell.mcp.menu_help"),
            ]
            .into_iter()
            .map(|(value, key)| (value.to_string(), t(key), String::new()))
            .collect()
        };

        let Some(action) = pick_menu_with_question(
            &t("shell.mcp.menu_title"),
            &t("shell.mcp.menu_question"),
            &options,
        ) else {
            println!("{}", t("shell.mcp.menu_cancelled"));
            return;
        };

        match action.as_str() {
            // Same wizard as `/mcp add`, so the two entry points never drift.
            "add" => match self.run_mcp_add_wizard() {
                Some(args) => self.apply_mcp_add(args),
                None => println!("{}", t("shell.mcp.add_cancelled")),
            },
            // One panel: "list the whole catalogue" first, then one row per
            // tool whose choice prints the `/mcp tool` detail.
            "tools" => {
                let Some(manager) = manager else { return };
                let Some(server) = self.mcp_pick_server(
                    Some(manager),
                    MCP_PICK_SERVER_TITLE,
                    MCP_PICK_SERVER_QUESTION,
                ) else {
                    return;
                };
                let Some(choice) = self.mcp_pick_tools_row(manager, &server) else {
                    return;
                };
                if choice == MCP_TOOLS_LIST_ROW {
                    self.print_mcp_tools(Some(&server));
                } else {
                    self.print_mcp_tool_detail(&server, &choice);
                }
            }
            "test" => {
                if let Some(server) =
                    self.mcp_pick_server(manager, MCP_PICK_SERVER_TITLE, MCP_PICK_SERVER_QUESTION)
                {
                    self.run_mcp_test(&server);
                }
            }
            "trust" => {
                let Some(manager) = manager else { return };
                let Some(server) = self.mcp_pick_server(
                    Some(manager),
                    MCP_PICK_SERVER_TITLE,
                    MCP_PICK_SERVER_QUESTION,
                ) else {
                    return;
                };
                let Some(tool) = self.mcp_pick_tool(manager, &server) else {
                    return;
                };
                let Some(level) = Self::mcp_pick_trust_level() else {
                    return;
                };
                self.apply_mcp_trust(&server, &tool, level);
            }
            // One row instead of two: the runtime state decides the direction.
            "toggle" => {
                let Some(server) =
                    self.mcp_pick_server(manager, MCP_PICK_SERVER_TITLE, MCP_PICK_SERVER_QUESTION)
                else {
                    return;
                };
                let enabled = !mcp_server_is_on(
                    &self.config.mcp.servers,
                    &manager
                        .map(|manager| manager.snapshots())
                        .unwrap_or_default(),
                    &server,
                );
                self.apply_mcp_enabled(&server, enabled);
            }
            "reconnect" => {
                let Some(manager) = manager else { return };
                if let Some(server) = self.mcp_pick_server(
                    Some(manager),
                    MCP_PICK_SERVER_TITLE,
                    MCP_PICK_SERVER_QUESTION,
                ) {
                    self.run_mcp_reconnect(manager, Some(&server));
                }
            }
            "reload" => match manager {
                Some(manager) => self.run_mcp_reload(manager),
                None => self.print_mcp_inactive_hint(),
            },
            "remove" => {
                let Some(server) =
                    self.mcp_pick_server(manager, MCP_PICK_SERVER_TITLE, MCP_PICK_SERVER_QUESTION)
                else {
                    return;
                };
                if !Self::mcp_confirm_remove(&server) {
                    return;
                }
                self.apply_mcp_remove(&server);
            }
            "help" => println!("{}", t("shell.mcp.help")),
            _ => {}
        }
    }

    /// Ask for a trust level (`ask`/`allow`/`block`) — the menu's `trust`
    /// action shares the wizard's vocabulary.
    pub(super) fn mcp_pick_trust_level() -> Option<aish_mcp::TrustLevel> {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        match show_selection_dialog(
            &t("shell.mcp.pick_level_title"),
            &t("shell.mcp.pick_level_question"),
            &[
                DialogOption::new("ask", "ask"),
                DialogOption::new("allow", "allow"),
                DialogOption::new("block", "block"),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) => aish_mcp::TrustLevel::parse(&value),
            _ => None,
        }
    }

    /// Confirm a destructive menu action. `false` on cancel.
    pub(super) fn mcp_confirm_remove(server: &str) -> bool {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        let question = t_with_args("shell.mcp.menu_remove_confirm_question", &{
            let mut map = std::collections::HashMap::new();
            map.insert("server".to_string(), server.to_string());
            map
        });
        match show_selection_dialog(
            &t("shell.mcp.menu_remove_confirm_title"),
            &question,
            &[
                DialogOption::new("yes", t("shell.mcp.menu_remove_confirm_yes")),
                DialogOption::new("no", t("shell.mcp.menu_remove_confirm_no")),
            ],
            false,
            true,
        ) {
            DialogResult::Selected(value) if value == "yes" => true,
            _ => false,
        }
    }

    /// Pick one server, from every configured one (disabled rows included —
    /// they are what the enable/disable row acts on).
    ///
    /// Labels come from [`mcp_server_options`]: `name [transport] status ·
    /// tools: N`. Returns `None` when nothing is configured or the user
    /// cancels.
    pub(super) fn mcp_pick_server(
        &self,
        manager: Option<&std::sync::Arc<aish_mcp::McpManager>>,
        title_key: &str,
        question_key: &str,
    ) -> Option<String> {
        let snapshots = manager
            .map(|manager| manager.snapshots())
            .unwrap_or_default();
        let options = mcp_server_options(&self.config.mcp.servers, &snapshots);
        if options.is_empty() {
            println!("{}", t("shell.mcp.no_servers"));
            println!("{}", t("shell.mcp.help_hint"));
            return None;
        }
        pick_menu_with_question(&t(title_key), &t(question_key), &options)
    }

    /// Tools picker for the menu's `tools` action: row 1 lists the whole
    /// catalogue, the remaining rows are one tool each, and picking a tool is
    /// exactly what `/mcp tool <server> <tool>` prints.
    ///
    /// Returns [`MCP_TOOLS_LIST_ROW`] for row 1, otherwise the chosen tool
    /// name; `None` when the user cancels. A server with no catalogue still
    /// gets row 1, so the "no tools" line stays reachable.
    pub(super) fn mcp_pick_tools_row(
        &self,
        manager: &std::sync::Arc<aish_mcp::McpManager>,
        server: &str,
    ) -> Option<String> {
        self.wait_for_mcp_catalogue(manager, server);
        let tools = manager.cached_tools(server).unwrap_or_default();
        let mut options: Vec<(String, String, String)> = vec![(
            MCP_TOOLS_LIST_ROW.to_string(),
            t("shell.mcp.menu_tools_list"),
            String::new(),
        )];
        for tool in &tools {
            // Names and descriptions come from the server; only the rendered
            // columns are sanitized, the row value stays the exact tool name.
            options.push((
                tool.name.clone(),
                sanitize_for_display(&tool.name),
                sanitize_for_display(tool.description.as_deref().unwrap_or_default()),
            ));
        }
        pick_menu_with_question(
            &t("shell.mcp.pick_tool_title"),
            &t("shell.mcp.pick_tool_question"),
            &options,
        )
    }

    /// Trust picker for one server: `*` (the whole server) first, then one row
    /// per advertised tool. Returns the chosen tool name or `*`, and `None`
    /// when the user cancels.
    pub(super) fn mcp_pick_tool(
        &self,
        manager: &std::sync::Arc<aish_mcp::McpManager>,
        server: &str,
    ) -> Option<String> {
        self.wait_for_mcp_catalogue(manager, server);
        let tools = manager.cached_tools(server).unwrap_or_default();
        let mut options: Vec<(String, String, String)> = vec![(
            aish_mcp::ANY_TOOL.to_string(),
            t("shell.mcp.pick_tool_any"),
            String::new(),
        )];
        for tool in &tools {
            // Names and descriptions come from the server; only the rendered
            // columns are sanitized, the row value stays the exact tool name.
            options.push((
                tool.name.clone(),
                sanitize_for_display(&tool.name),
                sanitize_for_display(tool.description.as_deref().unwrap_or_default()),
            ));
        }
        pick_menu_with_question(
            &t("shell.mcp.pick_tool_title"),
            &t("shell.mcp.pick_tool_question"),
            &options,
        )
    }

    /// `/mcp remove <name>` (and the menu's remove action): drop a server from
    /// the config, the runtime and the tool table.
    pub(super) fn apply_mcp_remove(&mut self, name: &str) {
        let mut staging = self.config.mcp.clone();
        if let Err(error) = aish_mcp::remove_from_config(&mut staging, name) {
            print_mcp_line("shell.mcp.remove_failed", &[("error", error)]);
            return;
        }
        let previous = std::mem::replace(&mut self.config.mcp, staging);
        if let Err(error) = self.commit_mcp_config(previous) {
            print_mcp_line("shell.mcp.config_write_failed", &[("error", error)]);
            return;
        }
        print_mcp_line("shell.mcp.removed", &[("server", name.to_string())]);
    }

    /// `/mcp enable|disable <name>` (and the menu's enable/disable actions):
    /// flip one server's `enabled` flag and make the runtime and the tool table
    /// follow immediately.
    pub(super) fn apply_mcp_enabled(&mut self, name: &str, enabled: bool) {
        let already = self
            .config
            .mcp
            .servers
            .iter()
            .find(|server| server.name == name)
            .map(|server| server.enabled == enabled)
            .unwrap_or(false);
        if already {
            if enabled {
                print_mcp_line("shell.mcp.already_enabled", &[("server", name.to_string())]);
            } else {
                print_mcp_line(
                    "shell.mcp.already_disabled",
                    &[("server", name.to_string())],
                );
            }
            return;
        }

        let mut staging = self.config.mcp.clone();
        if let Err(error) = aish_mcp::set_enabled_in_config(&mut staging, name, enabled) {
            print_mcp_line("shell.mcp.toggle_failed", &[("error", error)]);
            return;
        }
        let previous = std::mem::replace(&mut self.config.mcp, staging);
        if let Err(error) = self.commit_mcp_config(previous) {
            print_mcp_line("shell.mcp.config_write_failed", &[("error", error)]);
            return;
        }
        if enabled {
            print_mcp_line(
                "shell.mcp.enabled",
                &[
                    ("server", name.to_string()),
                    ("status", self.mcp_status_label(name)),
                ],
            );
        } else {
            print_mcp_line("shell.mcp.disabled", &[("server", name.to_string())]);
        }
    }

    /// `/mcp trust <server> <tool|*> <ask|allow|block>` (and the menu's trust
    /// action): change the trust policy and re-register the server's gateway
    /// tool, which captured the previous settings when it was built.
    pub(super) fn apply_mcp_trust(
        &mut self,
        server: &str,
        tool: &str,
        level: aish_mcp::TrustLevel,
    ) {
        let mut staging = self.config.mcp.clone();
        if let Err(error) = aish_mcp::set_trust_in_config(&mut staging, server, tool, level) {
            print_mcp_line("shell.mcp.trust_failed", &[("error", error)]);
            return;
        }
        let previous = std::mem::replace(&mut self.config.mcp, staging);
        if let Err(error) = self.commit_mcp_config(previous) {
            print_mcp_line("shell.mcp.config_write_failed", &[("error", error)]);
            return;
        }
        print_mcp_line(
            "shell.mcp.trust_updated",
            &[
                ("server", server.to_string()),
                ("tool", tool.to_string()),
                ("level", level.as_str().to_string()),
            ],
        );
    }

    /// `/mcp test <name>`: a read-only connection test driven straight from the
    /// config. It never touches the manager or the tool table, so a server can
    /// be probed before it is enabled.
    pub(super) fn run_mcp_test(&mut self, name: &str) {
        let Some(runtime) = self.mcp_runtime.clone() else {
            println!("{}", t("shell.mcp.runtime_unavailable"));
            return;
        };
        let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);
        let Some(server) = settings.server(name).cloned() else {
            print_mcp_line("shell.mcp.unknown_server", &[("server", name.to_string())]);
            return;
        };

        let cwd = std::env::current_dir()
            .ok()
            .and_then(|path| path.to_str().map(str::to_string))
            .unwrap_or_default();
        let outcome = runtime.block_on(async {
            // One budget covers the whole probe: connecting, listing and
            // closing. On expiry the token is cancelled *and* the probe task
            // keeps running for a short grace period, so the client tears its
            // transport (and the child process) down itself instead of being
            // dropped mid-handshake. `request_timeout_ms: 0` disables the
            // transport's own deadline, so this outer bound is what keeps the
            // TUI thread from blocking forever.
            let token = std::sync::Arc::new(aish_llm::CancellationToken::new());
            let cancel = aish_mcp::CancelListener::new(token.clone());
            let transport = server.transport;
            let server = server.clone();
            let cwd = cwd.clone();
            let mut probe = tokio::spawn(async move {
                let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
                let options = aish_mcp::ConnectOptions {
                    roots: vec![cwd],
                    cancel: Some(cancel.clone()),
                    events,
                };
                let connection = aish_mcp::client::connect(&server, options).await?;
                let version = connection.server_info().version.clone();
                let tools = connection.list_tools(Some(cancel)).await;
                connection.close().await;
                tools.map(|tools| (version, tools))
            });

            match tokio::time::timeout(MCP_TEST_BUDGET, &mut probe).await {
                Ok(Ok(Ok(result))) => Ok(result),
                Ok(Ok(Err(error))) => Err(McpTestFailure::Error(error)),
                Ok(Err(join_error)) => Err(McpTestFailure::Error(aish_mcp::McpError::eof(
                    name,
                    transport,
                    format!("the connection probe stopped: {join_error}"),
                ))),
                Err(_) => {
                    token.cancel();
                    match tokio::time::timeout(MCP_TEST_DRAIN, &mut probe).await {
                        Ok(Ok(Ok(result))) => Ok(result),
                        _ => {
                            probe.abort();
                            Err(McpTestFailure::Timeout)
                        }
                    }
                }
            }
        });

        match outcome {
            Ok((version, tools)) => {
                print_mcp_line(
                    "shell.mcp.test_ok",
                    &[
                        ("server", name.to_string()),
                        ("version", version),
                        ("tools", tools.len().to_string()),
                    ],
                );
                for tool in tools.iter().take(10) {
                    print_mcp_line(
                        "shell.mcp.test_tool_line",
                        &[
                            ("name", tool.name.clone()),
                            ("description", tool.description.clone().unwrap_or_default()),
                        ],
                    );
                }
            }
            Err(failure) => {
                let (error, tip) = match &failure {
                    McpTestFailure::Timeout => {
                        ("timeout".to_string(), Some("shell.mcp.test_tip_timeout"))
                    }
                    McpTestFailure::Error(error) => (error.describe(), mcp_test_tip(error)),
                };
                print_mcp_line(
                    "shell.mcp.test_failed",
                    &[("server", name.to_string()), ("error", error)],
                );
                if let Some(tip) = tip {
                    println!("{}", t(tip));
                }
            }
        }
    }

    /// Write the staged `mcp` section to disk, then align the runtime and the
    /// tool table with it.
    ///
    /// On a write failure the previous section is restored, so the in-memory
    /// config never diverges from the file on disk.
    pub(super) fn commit_mcp_config(
        &mut self,
        previous: aish_config::McpConfig,
    ) -> Result<(), String> {
        if let Err(error) = self.persist_mcp_config() {
            self.config.mcp = previous;
            return Err(error);
        }
        self.sync_mcp_tools();
        Ok(())
    }

    /// Write the current in-memory `mcp` section back to `config.yaml`.
    ///
    /// Uses the raw-document editor so key order is preserved, and merges the
    /// typed section into the document instead of replacing it
    /// ([`aish_mcp::commands::merge_into_document`]): a key the typed config does
    /// not model — a user extension inside `mcp:`, a hand-added key on one
    /// server entry — is left alone, while only the fields this shell owns
    /// (`enabled`, the timeouts, the `servers` list) are written. Servers are
    /// joined by name, so `remove` still drops its entry. The write itself is
    /// atomic (temp file + rename, permissions preserved). Comments are not
    /// preserved — the YAML is re-serialized.
    pub(super) fn persist_mcp_config(&self) -> Result<(), String> {
        let path = self.config_save_path();
        let mcp = self.config.mcp.clone();
        aish_config::ConfigLoader::update_raw(&path, |document| {
            aish_mcp::commands::merge_into_document(document, &mcp)
                .map_err(aish_core::AishError::Config)
        })
        .map_err(|error| error.to_string())
    }

    /// Align the runtime and the LLM tool table with the in-memory `mcp` config.
    ///
    /// Runs after every `/mcp` edit: it starts a manager the first time an
    /// enabled server appears, pushes the new settings into the running
    /// manager, then rebuilds the MCP gateway tools so an add, remove, enable,
    /// disable or trust change takes effect without a restart.
    ///
    /// The rebuild is idempotent and cheap: one ~200 byte tool per enabled
    /// server, and only the names this shell registered are unregistered, so a
    /// builtin is never touched.
    pub(super) fn sync_mcp_tools(&mut self) {
        let (settings, _) = aish_mcp::resolve_settings(&self.config.mcp);

        if self.mcp_manager.is_none() && !settings.is_inactive() {
            let manager = aish_mcp::McpManager::new(settings.clone());
            match &self.mcp_runtime {
                Some(handle) => manager.start(handle),
                None => println!("{}", t("shell.mcp.runtime_unavailable")),
            }
            self.mcp_manager = Some(manager);
        }

        if let Some(manager) = self.mcp_manager.clone() {
            if let Some(runtime) = self.mcp_runtime.clone() {
                let _ = runtime.block_on(manager.apply_settings(settings.clone()));
            }
        }

        for name in std::mem::take(&mut self.mcp_tool_names) {
            self.ai_handler.unregister_tool(&name);
        }
        if let Some(manager) = self.mcp_manager.clone() {
            let servers: Vec<aish_mcp::ServerSettings> = if settings.enabled {
                settings.enabled_servers().cloned().collect()
            } else {
                // The master switch is off: no gateway tool may stay exposed,
                // even for a server whose own `enabled` flag is true.
                Vec::new()
            };
            for server in &servers {
                let runtime: std::sync::Arc<dyn aish_mcp::McpRuntime> = manager.clone();
                let mut tools: Vec<Box<dyn aish_llm::Tool>> = Vec::new();

                // `expose: tools`: put the real schemas in the request so the
                // model can call a remote tool directly. The catalogue may
                // still be in flight, so wait a short, bounded time; a server
                // that is not ready keeps only its gateway tool until the next
                // `/mcp reload`.
                if self.mcp_exposes_tools(&server.name) {
                    if let Some(handle) = self.mcp_runtime.clone() {
                        let catalogue = handle.block_on(async {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(3),
                                manager.cached_or_fetch_tools(&server.name, None),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok)
                        });
                        if let Some(catalogue) = catalogue {
                            tools.extend(aish_mcp::direct_tools(
                                runtime.clone(),
                                server,
                                &catalogue,
                            ));
                        }
                    }
                }

                tools.extend(aish_mcp::gateway_tools_with(
                    runtime,
                    std::slice::from_ref(server),
                ));

                for tool in tools {
                    let name = tool.name().to_string();
                    if self.ai_handler.has_tool(&name) {
                        tracing::warn!(
                            tool = %name,
                            "MCP tool collides with an existing tool; skipping"
                        );
                        continue;
                    }
                    self.ai_handler.register_tool(tool);
                    self.mcp_tool_names.insert(name);
                }
            }
        }

        self.refresh_mcp_completion_names();
    }

    /// Whether this server opted into per-tool exposure (`expose: tools`).
    pub(super) fn mcp_exposes_tools(&self, server: &str) -> bool {
        self.config
            .mcp
            .servers
            .iter()
            .find(|entry| entry.name == server)
            .and_then(|entry| aish_mcp::ExposeMode::parse(&entry.expose))
            .unwrap_or(aish_mcp::ExposeMode::Gateway)
            == aish_mcp::ExposeMode::Tools
    }

    /// Refresh the shared `/mcp` server-name list used by tab completion.
    pub(super) fn refresh_mcp_completion_names(&self) {
        let names = collect_mcp_completion_names(self.mcp_manager.as_ref(), &self.config.mcp);
        if let Ok(mut slot) = self.mcp_completion_names.lock() {
            *slot = names;
        }
    }

    /// Status label of a server after a change: its manager snapshot when the
    /// runtime already tracks it, otherwise `connecting` (a freshly enabled
    /// server is already on its way up).
    pub(super) fn mcp_status_label(&self, server: &str) -> String {
        if let Some(manager) = &self.mcp_manager {
            if let Some(snapshot) = manager
                .snapshots()
                .into_iter()
                .find(|snapshot| snapshot.name == server)
            {
                return snapshot.status.label().to_string();
            }
        }
        "connecting".to_string()
    }

    /// `/mcp reload`: reconnect every server from the current config. Reports
    /// each failure; prints a success line only when every server reconnected.
    pub(super) fn run_mcp_reload(&mut self, manager: &std::sync::Arc<aish_mcp::McpManager>) {
        let Some(runtime) = self.mcp_runtime.clone() else {
            println!("{}", t("shell.mcp.runtime_unavailable"));
            return;
        };
        println!("{}", t("shell.mcp.reload_header"));
        let failures = runtime.block_on(manager.reload());
        for (server, err) in &failures {
            let mut args = std::collections::HashMap::new();
            args.insert("server".to_string(), server.clone());
            args.insert("reason".to_string(), err.describe());
            println!("{}", t_with_args("shell.mcp.reconnect_failed", &args));
        }
        if failures.is_empty() {
            println!("{}", t("shell.mcp.reload_done"));
        }
        // Reconnects re-read every catalogue: refresh the exposed tool set so
        // `expose: tools` servers pick up added or removed remote tools.
        self.sync_mcp_tools();
    }

    /// `/mcp reconnect <server>`: reconnect one server and report the outcome.
    pub(super) fn run_mcp_reconnect(
        &mut self,
        manager: &std::sync::Arc<aish_mcp::McpManager>,
        server: Option<&str>,
    ) {
        let Some(server) = server else {
            println!("{}", t("shell.mcp.help"));
            return;
        };
        let Some(runtime) = self.mcp_runtime.clone() else {
            println!("{}", t("shell.mcp.runtime_unavailable"));
            return;
        };

        let mut start_args = std::collections::HashMap::new();
        start_args.insert("server".to_string(), server.to_string());
        println!(
            "{}",
            t_with_args("shell.mcp.reconnect_started", &start_args)
        );

        let server_name = server.to_string();
        match runtime.block_on(manager.reconnect(&server_name)) {
            Ok(()) => {
                let mut args = std::collections::HashMap::new();
                args.insert("server".to_string(), server_name);
                println!("{}", t_with_args("shell.mcp.reconnect_done", &args));
            }
            Err(err) => {
                let mut args = std::collections::HashMap::new();
                args.insert("server".to_string(), server_name);
                args.insert("reason".to_string(), err.describe());
                println!("{}", t_with_args("shell.mcp.reconnect_failed", &args));
            }
        }
        // A reconnect re-reads that server's catalogue: keep `expose: tools`
        // in sync with what the server actually offers now.
        self.sync_mcp_tools();
    }
}
