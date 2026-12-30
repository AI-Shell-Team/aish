//! MCP runtime manager: per-server lifecycle, tool cache and reconnect policy.
//!
//! One [`McpManager`] owns every configured server. It runs one background
//! driver task per enabled server, owns the tool cache, derives the
//! [`ServerSnapshot`]s `/mcp` renders and is the object the gateway tool calls
//! through ([`McpRuntime`]).
//!
//! Rules the implementation keeps to:
//!
//! - **One driver per server.** A driver owns exactly one
//!   connect → session → reconnect cycle and is identified by a
//!   `(generation, epoch)` pair. Every state write goes through
//!   [`McpManager::driver_update`], which drops the write when the pair is
//!   stale, so a superseded task can never resurrect a connection that
//!   `reload()`/`shutdown()` tore down.
//! - **One in-flight connect attempt per server.** Attempts serialize on a
//!   `tokio::sync::Mutex`; callers wait on a `tokio::sync::watch` status
//!   channel instead of the lock, so many concurrent calls share one attempt
//!   and no blocking mutex guard is ever held across an `.await`.
//! - **Bounded everything.** Reconnects stop after four backoff steps (500,
//!   1000, 2000, 4000 ms), and `shutdown()` closes every transport under a
//!   per-server and a global deadline.
//! - **No credentials.** The manager exposes only [`ServerSnapshot`]s, whose
//!   endpoint label comes from [`ServerSettings::endpoint_label`] (redacted);
//!   env and header values are never stored on the manager.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::{Mutex as ReconfigGate, RwLock};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use aish_llm::CancellationToken;

use crate::cancel::CancelListener;
use crate::client::{Connection, ServerEvent};
use crate::config::{McpSettings, ServerSettings};
use crate::types::{
    McpError, McpToolDefinition, ServerSnapshot, ServerStatus, ToolCallResult,
    DEFAULT_REQUEST_TIMEOUT_MS,
};

const RECONNECT_BACKOFF: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
    Duration::from_millis(4000),
];

/// How many full backoff ladders one driver may run. A server that loses every
/// connection it establishes would otherwise reconnect forever.
const MAX_RECOVERY_LADDERS: usize = 2;

/// Upper bound for closing one transport (`SIGTERM` → 1s → `SIGKILL` inside the
/// stdio transport, plus the HTTP client's per-call deadline).
const CLOSE_BUDGET: Duration = Duration::from_secs(3);

/// Upper bound for the whole `shutdown()`: every connection plus every driver.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

/// How long `reload()` waits for the fresh attempts before reporting the
/// servers that already failed.
const RELOAD_GATE: Duration = Duration::from_secs(5);

/// Server notification that invalidates the cached tool list.
const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";

/// What the gateway tool needs from the MCP runtime (implemented by
/// [`McpManager`]).
///
/// The trait exists so the tool layer never depends on a live connection: it
/// sees snapshots and tool definitions, and calls go through the manager's
/// connection/wait/cache policy.
pub trait McpRuntime: Send + Sync {
    /// One snapshot per configured server, in configuration order.
    fn snapshots(&self) -> Vec<ServerSnapshot>;

    /// Settings of an enabled server; `None` for unknown or disabled servers.
    fn server_settings(&self, server: &str) -> Option<ServerSettings>;

    /// Cached tool definitions for a server, when a listing has succeeded.
    fn cached_tools(&self, server: &str) -> Option<Vec<McpToolDefinition>>;

    /// Call one tool, waiting for the connection when it is still coming up.
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: &'a serde_json::Value,
        cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<ToolCallResult, McpError>>;

    /// Re-read the tool catalogue from the server.
    fn refresh_tools<'a>(
        &'a self,
        server: &'a str,
        cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<Vec<McpToolDefinition>, McpError>>;

    /// True when the server's cached tool catalogue is known to be out of date.
    ///
    /// The manager keeps the previous catalogue after a
    /// `notifications/tools/list_changed` (it only flags it), so a caller that
    /// decides policy from cached annotations has to know they may be stale.
    /// Defaults to `false` for runtimes that never flag staleness (test
    /// doubles).
    fn tools_are_stale(&self, server: &str) -> bool {
        let _ = server;
        false
    }
}

/// Runtime state of one configured server.
///
/// The entry is keyed by [`ServerState::name`] only: the configuration itself
/// lives in [`McpManager::settings`], which is the single source of truth for
/// every `ServerSettings` field.
struct ServerState {
    name: String,
    /// Published status; also the wake-up channel callers wait on.
    status: watch::Sender<ServerStatus>,
    status_rx: watch::Receiver<ServerStatus>,
    /// Cached catalogue. Kept across a `list_changed` notification (marked
    /// stale) so status output does not blink empty, and across a reconnect so
    /// a dropped transport does not erase what the server used to expose.
    tools: Option<Vec<McpToolDefinition>>,
    /// The cache no longer matches what the server exposes.
    tools_stale: bool,
    /// The server sent `instructions` during the handshake.
    instructions: bool,
    /// Current connection, when the driver has one installed.
    connection: Option<Arc<Connection>>,
    /// Sender half of the connection's [`ServerEvent`] channel.
    ///
    /// Kept so a call that proves the connection is gone can wake the driver
    /// with `Closed`: an HTTP transport has no read loop to notice on its own.
    events: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Cancels a handshake that is still in flight when this entry's driver is
    /// superseded, so `shutdown()`/`reload()`/disabling the server end the
    /// attempt instead of letting its child outlive the state.
    connect_cancel: Option<Arc<CancellationToken>>,
    /// A driver task owns this server.
    attempting: bool,
    /// Ownership token: bumped whenever a driver is superseded.
    epoch: u64,
    /// Serializes connect attempts for this server.
    connect_lock: Arc<Mutex<()>>,
    /// The driver task, awaited (with a deadline) by `shutdown()`.
    driver: Option<JoinHandle<()>>,
}

/// One connect attempt.
enum Attempt {
    /// The handshake and the first `tools/list` succeeded.
    Connected(Arc<Connection>, mpsc::UnboundedReceiver<ServerEvent>),
    /// The attempt failed and published `Failed`.
    Failed,
    /// The attempt belongs to a superseded generation/epoch.
    Stale,
}

/// How a server settled after its status was reset to `Connecting`.
enum Settled {
    Connected,
    Failed(String),
    /// Still `Connecting` when the deadline expired.
    Timeout,
    /// Not a server that can be connected (unknown, disabled, shut down).
    Unavailable,
}

/// What one [`McpManager::apply_settings`] call changed, so the shell can
/// register or unregister the gateway tools of exactly those servers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Servers that appeared in the configuration and were started.
    pub added: Vec<String>,
    /// Servers that are gone from the runtime: deleted from the configuration
    /// or disabled. Their transport was closed and their state removed, so
    /// [`McpManager::snapshots`] no longer lists them.
    pub removed: Vec<String>,
    /// Servers that stayed configured but had to be reconnected: their
    /// settings changed, or they went from disabled to enabled.
    pub updated: Vec<String>,
}

/// Runtime work a reconfiguration decided on, executed after the state locks
/// are released so no transport is closed while a state guard is held.
#[derive(Default)]
struct ReconfigurePlan {
    outcome: ApplyOutcome,
    /// Connections to close before their replacement is started.
    close: Vec<(String, Arc<Connection>)>,
    /// Superseded drivers, awaited (with a deadline) after their transport is
    /// closed.
    drivers: Vec<JoinHandle<()>>,
    /// Servers that need a fresh driver started.
    spawn: Vec<String>,
}

/// MCP runtime: connection lifecycle, tool cache and status.
pub struct McpManager {
    /// The configuration, and the only place a `ServerSettings` lives. It is
    /// replaced wholesale by [`McpManager::apply_settings`].
    settings: RwLock<McpSettings>,
    /// Runtime entry per server that can run, in configuration order.
    servers: RwLock<Vec<ServerState>>,
    /// Serializes the synchronous part of a reconfiguration (`settings` +
    /// `servers` mutation) so concurrent calls cannot interleave. Never held
    /// across an `.await`.
    reconfig: ReconfigGate<()>,
    /// Bumped by `reload()`/`shutdown()`; invalidates every in-flight attempt.
    generation: AtomicU64,
    /// `true` once `shutdown()` ran: no new attempt may start.
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    /// Weak handle so `&self` methods can spawn a driver without `Arc<Self>`.
    self_ref: Weak<McpManager>,
}

mod lifecycle;
mod reconfigure;
mod state;

#[cfg(test)]
mod tests;

impl McpManager {
    /// Build a manager for the resolved settings. No I/O happens here: call
    /// [`McpManager::start`] (or simply make a call) to connect.
    pub fn new(settings: McpSettings) -> Arc<Self> {
        // A disabled server still gets an entry, so `/mcp` can list a
        // configured-but-off server before anything is reconnected. A
        // reconfiguration that changes that entry removes it instead (see
        // `reconfig_locked`).
        let servers: Vec<ServerState> = settings
            .servers
            .iter()
            .map(|server| {
                let status = initial_status(settings.enabled, server.enabled);
                new_server_state(server.name.clone(), status)
            })
            .collect();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // `new_cyclic` hands the constructor its own weak handle, so the
        // `&self` entry points (call, tool listing) can start a driver lazily
        // without the manager storing a strong reference to itself.
        Arc::new_cyclic(|me| Self {
            settings: RwLock::new(settings),
            servers: RwLock::new(servers),
            reconfig: ReconfigGate::new(()),
            generation: AtomicU64::new(0),
            shutdown_tx,
            shutdown_rx,
            self_ref: me.clone(),
        })
    }

    /// Start one background connection task per enabled server. Returns
    /// immediately: progress is observed through [`McpManager::snapshots`].
    pub fn start(self: &Arc<Self>, handle: &tokio::runtime::Handle) {
        if !self.settings.read().enabled {
            tracing::debug!("mcp: disabled; no server will be contacted");
            return;
        }
        let names = self.enabled_names();
        for name in names {
            self.spawn_driver(&name, handle);
        }
    }

    /// The resolved `mcp:` settings as they are right now. Reconfiguration
    /// replaces them, so this returns an owned copy of the current revision.
    pub fn settings(&self) -> McpSettings {
        self.settings.read().clone()
    }

    /// `true` when MCP is enabled and at least one server is enabled.
    pub fn is_active(&self) -> bool {
        let settings = self.settings.read();
        settings.enabled && settings.servers.iter().any(|server| server.enabled)
    }

    /// Configured settings of one server (enabled or not).
    pub fn server(&self, name: &str) -> Option<ServerSettings> {
        self.settings.read().server(name).cloned()
    }

    /// Every configured server, in configuration order.
    pub fn servers(&self) -> Vec<ServerSettings> {
        self.settings.read().servers.clone()
    }

    /// Settings of an enabled server; the shape the gateway tool consumes.
    pub fn server_settings(&self, server: &str) -> Option<ServerSettings> {
        self.enabled_settings(server)
    }

    /// Cached tool definitions, without touching the server.
    pub fn cached_tools(&self, server: &str) -> Option<Vec<McpToolDefinition>> {
        self.cached_tools_of(server)
    }

    /// One status snapshot per configured server, in configuration order.
    pub fn snapshots(&self) -> Vec<ServerSnapshot> {
        self.collect_snapshots()
    }

    /// Cached tools when they are current; otherwise wait for the connection
    /// and pull the catalogue from the server.
    pub async fn cached_or_fetch_tools(
        &self,
        server: &str,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<Vec<McpToolDefinition>, McpError> {
        self.resolve_tools(server, cancel).await
    }

    /// Re-read the catalogue even when a cached one exists.
    pub async fn refresh_tools(
        &self,
        server: &str,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<Vec<McpToolDefinition>, McpError> {
        self.refresh_server_tools(server, cancel).await
    }

    /// Call one tool on one server.
    pub async fn call(
        &self,
        server: &str,
        tool: &str,
        args: &serde_json::Value,
        cancel: Option<Arc<CancelListener>>,
    ) -> Result<ToolCallResult, McpError> {
        self.invoke_tool(server, tool, args, cancel).await
    }

    /// Reconnect every enabled server (close first, then connect) and report
    /// the servers that failed before the gate expired. Servers still
    /// connecting when the gate expires keep connecting in the background.
    pub async fn reload(self: &Arc<Self>) -> Vec<(String, McpError)> {
        self.shutdown_tx.send_replace(false);
        self.generation.fetch_add(1, Ordering::SeqCst);

        let (connections, drivers, names) = self.reset_runtime(true);
        self.close_connections(connections).await;
        self.retire_drivers(drivers).await;
        if names.is_empty() {
            return Vec::new();
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("mcp: reload requires a tokio runtime; nothing was connected");
            return Vec::new();
        };
        for name in &names {
            self.spawn_driver(name, &handle);
        }

        let deadline = Instant::now() + RELOAD_GATE;
        let mut failures = Vec::new();
        for name in &names {
            if let Settled::Failed(reason) = self.wait_settled(name, deadline).await {
                failures.push((
                    name.clone(),
                    self.not_connected_error(name, &format!("last error: {reason}")),
                ));
            }
        }
        failures
    }

    /// Tear down one server and connect it again, waiting for the new attempt
    /// to settle within the server's request deadline.
    pub async fn reconnect(self: &Arc<Self>, server: &str) -> Result<(), McpError> {
        let settings = self
            .enabled_settings(server)
            .ok_or_else(|| self.unavailable_error(server))?;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Err(self.not_connected_error(server, "no tokio runtime is available"));
        };

        // Supersede the running driver first: it observes the stale epoch and
        // exits without touching the state this call is about to rebuild.
        let (connection, _driver) = self.reset_server(server, true);
        if let Some(connection) = connection {
            let close_deadline = Instant::now() + CLOSE_BUDGET;
            if tokio::time::timeout_at(close_deadline, connection.close())
                .await
                .is_err()
            {
                tracing::warn!(server = %server, "mcp: reconnect could not close the old transport in time");
            }
        }
        self.spawn_driver(server, &handle);

        let timeout = settings
            .effective_timeout()
            .unwrap_or(Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS));
        match self.wait_settled(server, Instant::now() + timeout).await {
            Settled::Connected => Ok(()),
            Settled::Failed(reason) => {
                Err(self.not_connected_error(server, &format!("last error: {reason}")))
            }
            Settled::Timeout => Err(self.not_connected_error(
                server,
                &format!(
                    "the connection attempt did not finish within {}ms",
                    timeout.as_millis()
                ),
            )),
            Settled::Unavailable => Err(self.unavailable_error(server)),
        }
    }

    /// Close every transport, stop every driver and clear the runtime state.
    ///
    /// Bounded by [`SHUTDOWN_BUDGET`] overall and [`CLOSE_BUDGET`] per server,
    /// and idempotent: a second call finds nothing left to do. The manager
    /// object stays usable for `is_active()`/`snapshots()`; only `reload()`
    /// starts servers again.
    pub async fn shutdown(&self) {
        self.shutdown_tx.send_replace(true);
        self.generation.fetch_add(1, Ordering::SeqCst);
        let (connections, drivers, _names) = self.reset_runtime(false);
        self.close_connections(connections).await;
        self.retire_drivers(drivers).await;
    }
}

impl McpRuntime for McpManager {
    fn snapshots(&self) -> Vec<ServerSnapshot> {
        self.collect_snapshots()
    }

    fn server_settings(&self, server: &str) -> Option<ServerSettings> {
        self.enabled_settings(server)
    }

    fn cached_tools(&self, server: &str) -> Option<Vec<McpToolDefinition>> {
        self.cached_tools_of(server)
    }

    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: &'a serde_json::Value,
        cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<ToolCallResult, McpError>> {
        Box::pin(self.invoke_tool(server, tool, args, cancel))
    }

    fn refresh_tools<'a>(
        &'a self,
        server: &'a str,
        cancel: Option<Arc<CancelListener>>,
    ) -> BoxFuture<'a, Result<Vec<McpToolDefinition>, McpError>> {
        Box::pin(self.refresh_server_tools(server, cancel))
    }

    fn tools_are_stale(&self, server: &str) -> bool {
        // The inherent method of the same name is the state lookup; method
        // call syntax would resolve here instead.
        McpManager::tools_are_stale(self, server)
    }
}

/// Runtime entry for one server, with its status channel wired up.
fn new_server_state(name: String, status: ServerStatus) -> ServerState {
    let (status_tx, status_rx) = watch::channel(status);
    ServerState {
        name,
        status: status_tx,
        status_rx,
        tools: None,
        tools_stale: false,
        instructions: false,
        connection: None,
        events: None,
        connect_cancel: None,
        attempting: false,
        epoch: 0,
        connect_lock: Arc::new(Mutex::new(())),
        driver: None,
    }
}

/// Take one server's runtime entry out of the pool being reconciled.
fn take_server_state(states: &mut Vec<ServerState>, name: &str) -> Option<ServerState> {
    let index = states.iter().position(|state| state.name == name)?;
    Some(states.remove(index))
}

/// Supersede one entry's driver and take its connection and task.
///
/// The epoch is bumped before anything is closed, which is what stops the
/// retiring driver from writing to the state its replacement will own. The
/// cached catalogue goes with the connection: the replacement is a new server
/// incarnation and may expose a different tool list.
fn retire_server_state(
    state: &mut ServerState,
) -> (Option<Arc<Connection>>, Option<JoinHandle<()>>) {
    state.epoch += 1;
    state.attempting = false;
    cancel_pending_connect(state);
    state.tools = None;
    state.tools_stale = false;
    state.instructions = false;
    (state.connection.take(), state.driver.take())
}

/// End a handshake that is still in flight for this entry.
///
/// The connect future observes the token, gives up and closes its transport, so
/// a superseded attempt cannot leave a subprocess behind. Idempotent: a second
/// call finds nothing to cancel.
fn cancel_pending_connect(state: &mut ServerState) {
    if let Some(cancel) = state.connect_cancel.take() {
        cancel.cancel();
    }
}

/// `true` when two revisions of one server describe the same runtime behavior,
/// so its connection can be kept instead of rebuilt.
fn same_server_settings(left: &ServerSettings, right: &ServerSettings) -> bool {
    left.name == right.name
        && left.transport == right.transport
        && left.enabled == right.enabled
        && left.command == right.command
        && left.args == right.args
        && left.env == right.env
        && left.cwd == right.cwd
        && left.url == right.url
        && left.headers == right.headers
        && left.request_timeout == right.request_timeout
        && left.trust == right.trust
        && left.side_effects == right.side_effects
        && left.tool_trust == right.tool_trust
        && left.max_output_bytes == right.max_output_bytes
}

/// Status an enabled server has before its driver ran.
fn initial_status(mcp_enabled: bool, server_enabled: bool) -> ServerStatus {
    if mcp_enabled && server_enabled {
        ServerStatus::Connecting
    } else {
        ServerStatus::Disabled
    }
}

fn is_connected(status: &ServerStatus) -> bool {
    matches!(status, ServerStatus::Connected { .. })
}

/// Filesystem root advertised to servers: the working directory the shell was
/// started in. It is a URL-free path, so nothing here can leak a credential.
fn advertised_roots() -> Vec<String> {
    std::env::current_dir()
        .ok()
        .map(|path| path.display().to_string())
        .into_iter()
        .collect()
}
