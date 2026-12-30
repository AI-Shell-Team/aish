use std::sync::Arc;

use crate::config::{McpSettings, ServerSettings};
use crate::types::{ServerSnapshot, ServerStatus, ToolSummary};

use super::{
    is_connected, new_server_state, retire_server_state, same_server_settings, take_server_state,
    ApplyOutcome, McpManager, ReconfigurePlan, ServerState,
};

impl McpManager {
    // -----------------------------------------------------------------------
    // Runtime reconfiguration
    // -----------------------------------------------------------------------

    /// Apply a freshly resolved configuration: what a `/mcp add`, `remove`,
    /// `enable` or `disable` leaves behind once it rewrote the config file.
    ///
    /// The runtime follows the configuration. A server that is enabled and
    /// either new or changed is reconnected; a server that was deleted or
    /// disabled is closed and forgotten. Unchanged servers keep the connection
    /// they have, so applying the same settings twice changes nothing and
    /// returns an empty [`ApplyOutcome`].
    ///
    /// Concurrent calls are serialized by the state locks: each call commits
    /// its own configuration revision and closes what that revision orphaned
    /// before starting replacements.
    pub async fn apply_settings(self: &Arc<Self>, settings: McpSettings) -> ApplyOutcome {
        let plan = {
            let _gate = self.reconfig.lock();
            self.reconfig_locked(settings)
        };
        self.settle(plan).await
    }

    /// Track one new server without touching the others: the convenience entry
    /// point a quick-add uses.
    ///
    /// Returns `false` when a server of that name is already configured.
    pub fn add_server(self: &Arc<Self>, settings: ServerSettings) -> bool {
        let plan = {
            let _gate = self.reconfig.lock();
            let mut updated = self.settings.read().clone();
            if updated.server(&settings.name).is_some() {
                return false;
            }
            updated.servers.push(settings);
            self.reconfig_locked(updated)
        };
        // An addition removes nothing, so no transport has to be closed and no
        // driver has to be retired: only the spawn half of `settle` applies.
        self.spawn_planned(&plan.spawn);
        true
    }

    /// Close one server's transport and drop it from the runtime.
    ///
    /// The configuration entry goes away with it, so the server disappears
    /// from both [`McpManager::snapshots`] and [`McpManager::server`]. Returns
    /// `false` when no server of that name is configured.
    pub async fn remove_server(self: &Arc<Self>, name: &str) -> bool {
        let plan = {
            let _gate = self.reconfig.lock();
            let mut updated = self.settings.read().clone();
            let configured = updated.servers.len();
            updated.servers.retain(|server| server.name != name);
            if updated.servers.len() == configured {
                return false;
            }
            self.reconfig_locked(updated)
        };
        self.settle(plan).await;
        true
    }

    /// Enable or disable one configured server without touching its other
    /// parameters.
    ///
    /// Enabling connects (or reconnects) the server. Disabling closes its
    /// transport and removes its runtime state, so [`McpManager::snapshots`]
    /// stops listing it. Returns `false` when no server of that name is
    /// configured.
    pub async fn set_server_enabled(self: &Arc<Self>, name: &str, enabled: bool) -> bool {
        let plan = {
            let _gate = self.reconfig.lock();
            let mut updated = self.settings.read().clone();
            let Some(server) = updated
                .servers
                .iter_mut()
                .find(|server| server.name == name)
            else {
                return false;
            };
            if server.enabled == enabled {
                // Already in the requested state: nothing to reconcile.
                return true;
            }
            server.enabled = enabled;
            self.reconfig_locked(updated)
        };
        self.settle(plan).await;
        true
    }

    /// Reconcile the runtime with `settings`, assuming the reconfiguration
    /// gate is held and never awaiting.
    ///
    /// Everything decidable from the state alone happens here, under the state
    /// locks, so no caller can observe a half-applied configuration. The
    /// transport and driver the change orphaned are handed back in the
    /// returned plan, because closing a transport needs `.await`.
    fn reconfig_locked(&self, settings: McpSettings) -> ReconfigurePlan {
        let mut plan = ReconfigurePlan::default();
        // A configuration change revives a stopped runtime: enabled servers are
        // rebuilt instead of staying in the `Disabled` state `shutdown()` left.
        let restart = *self.shutdown_rx.borrow();
        let mcp_enabled = settings.enabled;

        let mut states = self.servers.write();
        let mut config = self.settings.write();
        let previous = std::mem::replace(&mut *config, settings);

        let mut existing = std::mem::take(&mut *states);
        let mut next: Vec<ServerState> = Vec::with_capacity(config.servers.len());

        for entry in &config.servers {
            let state = take_server_state(&mut existing, &entry.name);
            let prev = previous.server(&entry.name);
            let was_enabled = prev.map(|server| server.enabled).unwrap_or(false);
            let changed = restart || prev.is_none_or(|server| !same_server_settings(server, entry));

            if !(mcp_enabled && entry.enabled) {
                // A server that cannot run keeps no runtime state: close the
                // transport, retire the driver and forget both. This is the
                // deleted-or-disabled path.
                if let Some(mut state) = state {
                    let (connection, driver) = retire_server_state(&mut state);
                    if let Some(connection) = connection {
                        plan.close.push((entry.name.clone(), connection));
                    }
                    if let Some(driver) = driver {
                        plan.drivers.push(driver);
                    }
                    if was_enabled {
                        plan.outcome.removed.push(entry.name.clone());
                    }
                }
                continue;
            }

            match state {
                // Unchanged: the live connection — or the disabled placeholder
                // the manager was built with — stays exactly as it is.
                Some(state) if !changed => next.push(state),
                Some(mut state) => {
                    let (connection, driver) = retire_server_state(&mut state);
                    if let Some(connection) = connection {
                        plan.close.push((entry.name.clone(), connection));
                    }
                    if let Some(driver) = driver {
                        plan.drivers.push(driver);
                    }
                    state.status.send_replace(ServerStatus::Connecting);
                    next.push(state);
                    plan.spawn.push(entry.name.clone());
                    plan.outcome.updated.push(entry.name.clone());
                }
                None => {
                    next.push(new_server_state(
                        entry.name.clone(),
                        ServerStatus::Connecting,
                    ));
                    plan.spawn.push(entry.name.clone());
                    if prev.is_none() {
                        plan.outcome.added.push(entry.name.clone());
                    } else {
                        plan.outcome.updated.push(entry.name.clone());
                    }
                }
            }
        }

        // Whatever no configuration entry claims any more was deleted while
        // this manager was running.
        for mut state in existing {
            let (connection, driver) = retire_server_state(&mut state);
            if let Some(connection) = connection {
                plan.close.push((state.name.clone(), connection));
            }
            if let Some(driver) = driver {
                plan.drivers.push(driver);
            }
            if previous
                .server(&state.name)
                .map(|server| server.enabled)
                .unwrap_or(false)
            {
                plan.outcome.removed.push(state.name);
            }
        }

        *states = next;
        plan
    }

    /// Execute the asynchronous half of a reconfiguration: close the orphaned
    /// transports first (their drivers only notice a superseded epoch after
    /// the event stream ends), await the retired drivers, then start the
    /// replacements.
    async fn settle(&self, plan: ReconfigurePlan) -> ApplyOutcome {
        self.close_connections(plan.close).await;
        self.retire_drivers(plan.drivers).await;
        self.spawn_planned(&plan.spawn);
        plan.outcome
    }

    /// Start a driver for every server in `names`.
    fn spawn_planned(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        // Controllers are re-armed before spawning: a reconfiguration asks for
        // the runtime to be live again, even when `shutdown()` ran before it.
        self.shutdown_tx.send_replace(false);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // Without a runtime the first call connects lazily, exactly like a
            // manager that was never `start()`ed.
            tracing::warn!(
                "mcp: no tokio runtime available; {} server(s) will connect on first use",
                names.len()
            );
            return;
        };
        for name in names {
            self.spawn_driver(name, &handle);
        }
    }

    // -----------------------------------------------------------------------
    // Public API internals
    // -----------------------------------------------------------------------

    pub(super) fn collect_snapshots(&self) -> Vec<ServerSnapshot> {
        // Lock order is `servers` before `settings` throughout this module.
        let servers = self.servers.read();
        let settings = self.settings.read();
        servers
            .iter()
            .filter_map(|state| {
                // A runtime entry without a configuration entry cannot happen:
                // `reconfig_locked` drops both together.
                let server = settings.server(&state.name)?;
                let status = state.status.borrow().clone();
                let connected = is_connected(&status);
                let tools = if connected {
                    state
                        .tools
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .map(|tool| ToolSummary {
                            name: tool.name.clone(),
                            description: tool.description.clone(),
                            side_effects: crate::trust::combine_side_effects(
                                server.side_effects,
                                crate::trust::reported_side_effects(&tool.annotations),
                            ),
                            required: ToolSummary::required_from_schema(tool.input_schema.as_ref()),
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                Some(ServerSnapshot {
                    name: server.name.clone(),
                    transport: server.transport,
                    endpoint: server.endpoint_label(),
                    status,
                    trust: server.trust,
                    declared_side_effects: server.side_effects,
                    tools,
                    instructions: connected && state.instructions,
                })
            })
            .collect()
    }

    /// Settings of an enabled server, when MCP itself is enabled.
    pub(super) fn enabled_settings(&self, name: &str) -> Option<ServerSettings> {
        let settings = self.settings.read();
        if !settings.enabled {
            return None;
        }
        settings
            .server(name)
            .filter(|server| server.enabled)
            .cloned()
    }

    pub(super) fn enabled_names(&self) -> Vec<String> {
        let settings = self.settings.read();
        if !settings.enabled {
            return Vec::new();
        }
        settings
            .servers
            .iter()
            .filter(|server| server.enabled)
            .map(|server| server.name.clone())
            .collect()
    }
}
