use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::cancel::CancelListener;
use crate::client::{Connection, ServerEvent};
use crate::types::{
    McpError, McpFailureClass, McpFailureStage, McpToolDefinition, ServerStatus, ToolCallResult,
    TransportKind,
};

use super::{is_connected, McpManager};

impl McpManager {
    pub(super) fn cached_tools_of(&self, name: &str) -> Option<Vec<McpToolDefinition>> {
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .and_then(|state| state.tools.clone())
    }

    pub(super) fn tools_are_stale(&self, name: &str) -> bool {
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .map(|state| state.tools_stale)
            .unwrap_or(true)
    }

    /// The live connection of a server, when there is one.
    pub(super) fn live_connection(&self, name: &str) -> Option<Arc<Connection>> {
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .and_then(|state| state.connection.clone())
            .filter(|connection| connection.is_alive())
    }

    /// `true` when a connected and still alive incarnation exists.
    pub(super) fn has_live_incarnation(&self, name: &str) -> bool {
        let servers = self.servers.read();
        let Some(state) = servers.iter().find(|state| state.name == name) else {
            return false;
        };
        is_connected(&state.status.borrow())
            && state
                .connection
                .as_ref()
                .map(|connection| connection.is_alive())
                .unwrap_or(false)
    }

    /// A wake-up receiver for one server's status.
    ///
    /// The state lock is taken and released inside this function, so no caller
    /// holds a `parking_lot` guard across an `.await`. Callers keep this one
    /// receiver for the whole wait: a freshly cloned receiver counts as
    /// "unseen", and `changed()` on it returns `Ok` immediately, which would
    /// turn a wait loop into a busy loop.
    pub(super) fn status_watch(&self, name: &str) -> Option<watch::Receiver<ServerStatus>> {
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .map(|state| state.status_rx.clone())
    }

    /// Error for a server that cannot be called: unknown, disabled, or without
    /// a live connection.
    pub(super) fn unavailable_error(&self, name: &str) -> McpError {
        let settings = self.settings.read();
        let detail = match settings.server(name) {
            None => "the server is not configured",
            Some(_) if !settings.enabled => "mcp is disabled",
            Some(server) if !server.enabled => "the server is disabled",
            Some(_) => "the server is not connected",
        };
        drop(settings);
        self.not_connected_error(name, detail)
    }

    pub(super) fn not_connected_error(&self, name: &str, detail: &str) -> McpError {
        let transport = self
            .settings
            .read()
            .server(name)
            .map(|server| server.transport)
            .unwrap_or(TransportKind::Stdio);
        McpError::new(
            name,
            transport,
            McpFailureStage::Connect,
            McpFailureClass::Connect,
            true,
            format!("server `{name}` is not connected ({detail})"),
        )
    }

    /// Wait until the server is connected or definitively failed.
    ///
    /// Waiting happens on the status channel, so concurrent callers share one
    /// connect attempt and none of them blocks the attempt itself.
    pub(super) async fn wait_for_connection(
        &self,
        name: &str,
        timeout: Option<Duration>,
    ) -> Result<Arc<Connection>, McpError> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let Some(mut status_rx) = self.status_watch(name) else {
            return Err(self.unavailable_error(name));
        };
        loop {
            // `borrow_and_update` marks the current revision as seen, so the
            // `changed()` below waits for the next real transition instead of
            // reporting the value this iteration already handled.
            let status = status_rx.borrow_and_update().clone();
            match status {
                ServerStatus::Connected { .. } => {
                    if let Some(connection) = self.live_connection(name) {
                        return Ok(connection);
                    }
                    // The transport died; the driver publishes `Failed` shortly.
                }
                ServerStatus::Failed { reason } => {
                    return Err(self.not_connected_error(name, &format!("last error: {reason}")));
                }
                ServerStatus::Disabled => {
                    return Err(self.not_connected_error(
                        name,
                        "the server is disabled or the runtime is shut down",
                    ));
                }
                ServerStatus::Connecting => {}
            }
            if *self.shutdown_rx.borrow() {
                // Nothing will ever connect: refuse now instead of waiting out
                // the request deadline for a driver that cannot start.
                return Err(self.not_connected_error(name, "the runtime is shut down"));
            }
            // A manager that was never `start()`ed still connects on demand.
            self.ensure_driver(name);

            let changed = match deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, status_rx.changed()).await {
                        Ok(changed) => changed,
                        Err(_) => {
                            let millis = timeout.map(|timeout| timeout.as_millis()).unwrap_or(0);
                            return Err(self.not_connected_error(
                                name,
                                &format!("the connection attempt did not settle within {millis}ms"),
                            ));
                        }
                    }
                }
                None => status_rx.changed().await,
            };
            if changed.is_err() {
                return Err(self.not_connected_error(name, "the connection state channel is gone"));
            }
        }
    }

    /// Cached catalogue when it is current, else a fresh `tools/list`.
    pub(super) async fn resolve_tools(
        &self,
        server: &str,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<Vec<McpToolDefinition>, McpError> {
        self.enabled_settings(server)
            .ok_or_else(|| self.unavailable_error(server))?;
        if let Some(tools) = self.cached_tools_of(server) {
            if !self.tools_are_stale(server) {
                return Ok(tools);
            }
        }
        self.refresh_server_tools(server, cancel).await
    }

    pub(super) async fn refresh_server_tools(
        &self,
        server: &str,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<Vec<McpToolDefinition>, McpError> {
        let settings = self
            .enabled_settings(server)
            .ok_or_else(|| self.unavailable_error(server))?;
        let connection = self
            .wait_for_connection(server, settings.effective_timeout())
            .await?;
        let tools = match connection.list_tools(cancel).await {
            Ok(tools) => tools,
            Err(error) => {
                self.report_lost_connection(server, &connection, &error);
                return Err(error);
            }
        };
        self.store_tools(server, &connection, tools.clone());
        Ok(tools)
    }

    /// Record that a call proved the connection is gone, and let the driver
    /// react.
    ///
    /// The stdio transport notices on its own and reports
    /// `ServerEvent::Closed`; an HTTP transport has no read loop to notice, so
    /// the failing call is the only signal and, without this, `/mcp status`
    /// would keep saying `Connected` for a server that is gone. Forwarding the
    /// same event keeps a single teardown owner: the driver clears the
    /// connection and runs its bounded reconnect ladder.
    pub(super) fn report_lost_connection(
        &self,
        name: &str,
        connection: &Arc<Connection>,
        error: &McpError,
    ) {
        if !error.is_connection_loss() {
            return;
        }
        let events = {
            let servers = self.servers.read();
            let Some(state) = servers.iter().find(|state| state.name == name) else {
                return;
            };
            // Only the connection that failed: a newer session installed while
            // the call was in flight must not be torn down by an old error.
            let current = state
                .connection
                .as_ref()
                .map(|current| Arc::ptr_eq(current, connection))
                .unwrap_or(false);
            if !current {
                return;
            }
            state.events.clone()
        };
        let Some(events) = events else {
            return;
        };
        tracing::debug!(
            server = %name,
            "mcp: a call reported a lost connection: {}",
            error.describe()
        );
        let _ = events.send(ServerEvent::Closed {
            error: Some(error.clone()),
        });
    }

    pub(super) async fn invoke_tool(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<ToolCallResult, McpError> {
        let settings = self
            .enabled_settings(server)
            .ok_or_else(|| self.unavailable_error(server))?;
        let known = self
            .cached_tools_of(server)
            .map(|tools| tools.iter().any(|definition| definition.name == tool))
            .unwrap_or(false);
        if !known {
            // The server may have gained the tool since the last listing. One
            // refresh, and the call proceeds either way: the server is the
            // authority on its own catalogue.
            if let Err(error) = self.refresh_server_tools(server, cancel.clone()).await {
                tracing::debug!(
                    server = %server,
                    "mcp: refreshing the tool cache before `{tool}` failed: {}",
                    error.describe()
                );
            }
        }
        let connection = self
            .wait_for_connection(server, settings.effective_timeout())
            .await?;
        match connection.call_tool(tool, args, cancel).await {
            Ok(result) => Ok(result),
            Err(error) => {
                self.report_lost_connection(server, &connection, &error);
                Err(error)
            }
        }
    }

    /// Record a fresh catalogue when it still belongs to the live connection.
    pub(super) fn store_tools(
        &self,
        name: &str,
        connection: &Arc<Connection>,
        tools: Vec<McpToolDefinition>,
    ) {
        let count = tools.len();
        let version = connection.protocol_version().to_string();
        let mut servers = self.servers.write();
        let Some(state) = servers.iter_mut().find(|state| state.name == name) else {
            return;
        };
        let current = state
            .connection
            .as_ref()
            .map(|current| Arc::ptr_eq(current, connection))
            .unwrap_or(false);
        if !current {
            return;
        }
        state.tools = Some(tools);
        state.tools_stale = false;
        if is_connected(&state.status.borrow()) {
            state.status.send_replace(ServerStatus::Connected {
                protocol_version: version,
                tool_count: count,
            });
        }
    }
}
