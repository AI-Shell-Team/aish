use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use aish_llm::CancellationToken;

use crate::cancel::CancelListener;
use crate::client::{self, ConnectOptions, Connection, ServerEvent};
use crate::types::{McpError, McpToolDefinition, ServerStatus};

use super::{
    advertised_roots, cancel_pending_connect, initial_status, is_connected, Attempt, McpManager,
    ServerState, Settled, CLOSE_BUDGET, MAX_RECOVERY_LADDERS, RECONNECT_BACKOFF, SHUTDOWN_BUDGET,
    TOOLS_LIST_CHANGED,
};

impl McpManager {
    // -----------------------------------------------------------------------
    // Driver lifecycle
    // -----------------------------------------------------------------------

    fn upgrade(&self) -> Option<Arc<Self>> {
        self.self_ref.upgrade()
    }

    /// Start a driver for one server unless one already owns it.
    pub(super) fn spawn_driver(&self, name: &str, handle: &tokio::runtime::Handle) -> bool {
        let epoch = {
            let mut servers = self.servers.write();
            let Some(state) = servers.iter_mut().find(|state| state.name == name) else {
                return false;
            };
            // The configuration is read while the state lock is held; `servers`
            // before `settings` is the lock order this module keeps to.
            let runnable = {
                let settings = self.settings.read();
                settings.enabled
                    && settings
                        .server(name)
                        .map(|server| server.enabled)
                        .unwrap_or(false)
            };
            if *self.shutdown_rx.borrow() || !runnable || state.attempting {
                return false;
            }
            // Liveness is read from the state already under this guard; taking
            // the read lock again here would deadlock a parking_lot write guard.
            let alive = is_connected(&state.status.borrow())
                && state
                    .connection
                    .as_ref()
                    .map(|connection| connection.is_alive())
                    .unwrap_or(false);
            if alive {
                return false;
            }
            state.attempting = true;
            state.epoch += 1;
            if !matches!(&*state.status.borrow(), ServerStatus::Connecting) {
                state.status.send_replace(ServerStatus::Connecting);
            }
            state.epoch
        };

        let Some(this) = self.upgrade() else {
            self.clear_attempting(name);
            return false;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let task_name = name.to_string();
        let driver = handle.spawn(async move {
            this.drive_server(task_name, generation, epoch).await;
        });

        let mut servers = self.servers.write();
        if let Some(state) = servers.iter_mut().find(|state| state.name == name) {
            if state.epoch == epoch {
                state.driver = Some(driver);
            }
        }
        true
    }

    /// Connect a server that has no driver yet (the lazy path used by `call`
    /// and the tool listing when `start()` was never called).
    pub(super) fn ensure_driver(&self, name: &str) {
        if *self.shutdown_rx.borrow() {
            return;
        }
        let owned = self
            .servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .map(|state| state.attempting)
            .unwrap_or(true);
        if owned {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(server = %name, "mcp: no tokio runtime available to start the connection");
            return;
        };
        self.spawn_driver(name, &handle);
    }

    /// Own one server's connection from connect through teardown.
    async fn drive_server(self: Arc<Self>, name: String, generation: u64, epoch: u64) {
        let mut attempt = self.attempt_connect(&name, generation, epoch).await;
        let mut ladders = 0usize;
        loop {
            match attempt {
                // A failed initial attempt, an exhausted reconnect ladder or a
                // superseded driver is terminal for this task: the next explicit
                // reload/reconnect starts a new one.
                Attempt::Failed | Attempt::Stale => {
                    self.finish_driver(&name, generation, epoch);
                    return;
                }
                Attempt::Connected(connection, mut events) => {
                    while let Some(event) = events.recv().await {
                        if !self.is_current(&name, generation, epoch) {
                            break;
                        }
                        match event {
                            ServerEvent::Notification { method, params: _ } => {
                                if method == TOOLS_LIST_CHANGED {
                                    tracing::debug!(
                                        server = %name,
                                        "mcp: server announced a tool list change"
                                    );
                                    // A tool the server just added has to become
                                    // usable (and visible in `/mcp tools`)
                                    // without a manual reload. The catalogue is
                                    // marked stale first, so a call that races
                                    // the refresh still asks instead of trusting
                                    // the old annotations, and the refresh runs
                                    // on its own task so a slow server cannot
                                    // stall this event loop.
                                    if !self.tools_are_stale(&name) {
                                        self.driver_update(&name, generation, epoch, |state| {
                                            state.tools_stale = true;
                                        });
                                        let this = Arc::clone(&self);
                                        let refreshed = name.clone();
                                        let connection = Arc::clone(&connection);
                                        tokio::spawn(async move {
                                            if !this.is_current(&refreshed, generation, epoch) {
                                                return;
                                            }
                                            match connection.list_tools(None).await {
                                                Ok(tools) => {
                                                    this.store_tools(&refreshed, &connection, tools)
                                                }
                                                Err(error) => tracing::debug!(
                                                    server = %refreshed,
                                                    error = %error.describe(),
                                                    "mcp: refreshing the tool list failed"
                                                ),
                                            }
                                        });
                                    }
                                }
                            }
                            ServerEvent::Closed { error } => {
                                self.mark_connection_loss(&name, generation, epoch, error);
                                break;
                            }
                        }
                    }
                    // Idempotent and cheap on an already dead transport; it also
                    // stops a server that keeps its stdout open after the
                    // connection was superseded.
                    if connection.is_alive() {
                        connection.close().await;
                    }
                    if !self.is_current(&name, generation, epoch) {
                        self.finish_driver(&name, generation, epoch);
                        return;
                    }
                    self.mark_connection_loss(&name, generation, epoch, None);
                    if ladders >= MAX_RECOVERY_LADDERS {
                        tracing::warn!(
                            server = %name,
                            "mcp: giving up automatic reconnection after {} attempts",
                            MAX_RECOVERY_LADDERS * RECONNECT_BACKOFF.len()
                        );
                        self.finish_driver(&name, generation, epoch);
                        return;
                    }
                    ladders += 1;
                    attempt = self.reconnect_ladder(&name, generation, epoch).await;
                }
            }
        }
    }

    /// Walk the backoff ladder once; every step is one full connect attempt.
    async fn reconnect_ladder(&self, name: &str, generation: u64, epoch: u64) -> Attempt {
        for (step, delay) in RECONNECT_BACKOFF.iter().enumerate() {
            if !self.is_current(name, generation, epoch) {
                return Attempt::Stale;
            }
            tracing::debug!(
                server = %name,
                attempt = step + 1,
                "mcp: reconnecting in {}ms",
                delay.as_millis()
            );
            if self.sleep_interruptible(*delay).await {
                return Attempt::Stale;
            }
            if !self.is_current(name, generation, epoch) {
                return Attempt::Stale;
            }
            match self.attempt_connect(name, generation, epoch).await {
                Attempt::Failed => continue,
                settled => return settled,
            }
        }
        tracing::warn!(
            server = %name,
            "mcp: reconnection failed after {} attempts",
            RECONNECT_BACKOFF.len()
        );
        Attempt::Failed
    }

    async fn attempt_connect(&self, name: &str, generation: u64, epoch: u64) -> Attempt {
        let Some(lock) = self.connect_lock_of(name) else {
            return Attempt::Stale;
        };
        // One attempt at a time per server; a second caller that got here anyway
        // re-checks the state below and abandons the work.
        let _guard = lock.lock().await;
        if !self.is_current(name, generation, epoch) {
            return Attempt::Stale;
        }
        if self.has_live_incarnation(name) {
            return Attempt::Stale;
        }
        let Some(settings) = self.enabled_settings(name) else {
            return Attempt::Stale;
        };

        self.driver_update(name, generation, epoch, |state| {
            state.status.send_replace(ServerStatus::Connecting);
        });

        // A handshake that is still in flight when the driver is superseded has
        // to end with it: a server that never answers `initialize` would
        // otherwise keep its driver - and its child - alive past the
        // `shutdown()`/`reload()`/disable that retired this attempt.
        let cancel = Arc::new(CancellationToken::new());
        self.driver_update(name, generation, epoch, |state| {
            state.connect_cancel = Some(cancel.clone());
        });
        // The write above is dropped when the driver was superseded first;
        // cancelling the local token still ends the connect instead of letting
        // it run to its own deadline.
        if !self.is_current(name, generation, epoch) {
            cancel.cancel();
        }

        let (events, events_rx) = mpsc::unbounded_channel::<ServerEvent>();
        let driver_events = events.clone();
        let options = ConnectOptions {
            roots: advertised_roots(),
            cancel: Some(CancelListener::new(cancel.clone())),
            events,
        };
        let outcome = client::connect(&settings, options).await;
        self.driver_update(name, generation, epoch, |state| {
            state.connect_cancel = None;
        });

        match outcome {
            Ok(connection) => {
                let version = connection.protocol_version().to_string();
                let instructions = connection.instructions().is_some();
                match connection.list_tools(None).await {
                    Ok(tools) => {
                        let connection = Arc::new(connection);
                        if !self
                            .install_or_reap(
                                name,
                                generation,
                                epoch,
                                &connection,
                                tools,
                                instructions,
                                version,
                                driver_events,
                            )
                            .await
                        {
                            return Attempt::Stale;
                        }
                        Attempt::Connected(connection, events_rx)
                    }
                    Err(error) => {
                        // A server that cannot list its tools is not usable, so
                        // it counts as a failed connection.
                        connection.close().await;
                        self.report_failure(name, generation, epoch, &error);
                        Attempt::Failed
                    }
                }
            }
            Err(error) => {
                self.report_failure(name, generation, epoch, &error);
                Attempt::Failed
            }
        }
    }

    /// Install a session a driver just established.
    ///
    /// Returns `false` when the state no longer accepts writes from that driver
    /// (a superseded generation, a bumped epoch, a shutdown); see
    /// [`McpManager::install_or_reap`], which callers should use.
    #[allow(clippy::too_many_arguments)]
    fn install_session(
        &self,
        name: &str,
        generation: u64,
        epoch: u64,
        connection: &Arc<Connection>,
        tools: Vec<McpToolDefinition>,
        instructions: bool,
        protocol_version: String,
        driver_events: mpsc::UnboundedSender<ServerEvent>,
    ) -> bool {
        let count = tools.len();
        self.driver_update(name, generation, epoch, |state| {
            state.connection = Some(connection.clone());
            state.tools = Some(tools);
            state.tools_stale = false;
            state.instructions = instructions;
            state.events = Some(driver_events);
            state.status.send_replace(ServerStatus::Connected {
                protocol_version,
                tool_count: count,
            });
        })
    }

    /// Install a session a driver just established, or reap it when the state
    /// no longer accepts writes from that driver.
    ///
    /// A refused session has no owner: returning it anyway would let a live
    /// connection - and, for stdio, its child process - outlive the state that
    /// was supposed to own it, because the driver only closes the connection
    /// once its event stream ends and nothing would ever end it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn install_or_reap(
        &self,
        name: &str,
        generation: u64,
        epoch: u64,
        connection: &Arc<Connection>,
        tools: Vec<McpToolDefinition>,
        instructions: bool,
        protocol_version: String,
        driver_events: mpsc::UnboundedSender<ServerEvent>,
    ) -> bool {
        if self.install_session(
            name,
            generation,
            epoch,
            connection,
            tools,
            instructions,
            protocol_version,
            driver_events,
        ) {
            return true;
        }
        tracing::debug!(
            server = %name,
            "mcp: a session finished after its driver was superseded; reaping it"
        );
        connection.close().await;
        false
    }

    fn report_failure(&self, name: &str, generation: u64, epoch: u64, error: &McpError) {
        // `describe()` is already credential-free: `McpError` sanitizes every
        // free-text field before it is stored.
        let reason = error.describe();
        tracing::warn!(server = %name, "mcp: connection failed: {reason}");
        self.driver_update(name, generation, epoch, |state| {
            state.connection = None;
            state.status.send_replace(ServerStatus::Failed { reason });
        });
    }

    fn mark_connection_loss(
        &self,
        name: &str,
        generation: u64,
        epoch: u64,
        error: Option<McpError>,
    ) {
        let reason = match &error {
            Some(error) => error.describe(),
            None => "the connection was closed".to_string(),
        };
        if let Some(error) = &error {
            tracing::warn!(
                server = %name,
                "mcp: connection lost: {}",
                error.describe()
            );
        } else {
            tracing::debug!(server = %name, "mcp: connection closed by the server");
        }
        self.driver_update(name, generation, epoch, |state| {
            state.connection = None;
            if !matches!(&*state.status.borrow(), ServerStatus::Failed { .. }) {
                state.status.send_replace(ServerStatus::Failed { reason });
            }
        });
    }

    fn finish_driver(&self, name: &str, generation: u64, epoch: u64) {
        self.driver_update(name, generation, epoch, |state| {
            state.attempting = false;
            state.driver = None;
        });
    }

    fn clear_attempting(&self, name: &str) {
        let mut servers = self.servers.write();
        if let Some(state) = servers.iter_mut().find(|state| state.name == name) {
            state.attempting = false;
        }
    }

    /// Apply a state change only when the driver still owns the server.
    ///
    /// Returns `true` when the write was applied. A `false` means the caller's
    /// driver was superseded (generation bumped, epoch bumped, shutdown) and it
    /// must not treat the state as its own - see [`McpManager::install_session`].
    fn driver_update(
        &self,
        name: &str,
        generation: u64,
        epoch: u64,
        update: impl FnOnce(&mut ServerState),
    ) -> bool {
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        if *self.shutdown_rx.borrow() {
            return false;
        }
        let mut servers = self.servers.write();
        let Some(state) = servers.iter_mut().find(|state| state.name == name) else {
            return false;
        };
        if state.epoch != epoch {
            return false;
        }
        update(state);
        true
    }

    fn is_current(&self, name: &str, generation: u64, epoch: u64) -> bool {
        if *self.shutdown_rx.borrow() {
            return false;
        }
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .map(|state| state.epoch == epoch)
            .unwrap_or(false)
    }

    fn connect_lock_of(&self, name: &str) -> Option<Arc<Mutex<()>>> {
        self.servers
            .read()
            .iter()
            .find(|state| state.name == name)
            .map(|state| state.connect_lock.clone())
    }

    /// Sleep, unless the runtime was shut down or reloaded; `true` means
    /// "give up": either event supersedes the driver that is sleeping.
    async fn sleep_interruptible(&self, delay: Duration) -> bool {
        let mut shutdown = self.shutdown_tx.subscribe();
        if *shutdown.borrow() {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = shutdown.changed() => true,
        }
    }

    // -----------------------------------------------------------------------
    // Teardown helpers
    // -----------------------------------------------------------------------

    /// Close connections under a global and a per-server deadline.
    pub(super) async fn close_connections(&self, connections: Vec<(String, Arc<Connection>)>) {
        let deadline = Instant::now() + SHUTDOWN_BUDGET;
        for (name, connection) in connections {
            let close_deadline = (Instant::now() + CLOSE_BUDGET).min(deadline);
            if tokio::time::timeout_at(close_deadline, connection.close())
                .await
                .is_err()
            {
                tracing::warn!(
                    server = %name,
                    "mcp: transport did not close within {}ms",
                    CLOSE_BUDGET.as_millis()
                );
            }
        }
    }

    /// Wait for drivers to observe the new generation; never past the budget.
    pub(super) async fn retire_drivers(&self, drivers: Vec<JoinHandle<()>>) {
        if drivers.is_empty() {
            return;
        }
        let pending = futures::future::join_all(drivers);
        if tokio::time::timeout_at(Instant::now() + SHUTDOWN_BUDGET, pending)
            .await
            .is_err()
        {
            tracing::warn!(
                "mcp: background tasks did not stop within {}ms",
                SHUTDOWN_BUDGET.as_millis()
            );
        }
    }

    /// Invalidate every driver and clear every per-server runtime field.
    ///
    /// `restart` decides what an enabled server shows afterwards: `Connecting`
    /// for `reload()` (a fresh driver is about to start) and `Disabled` for
    /// `shutdown()` (nothing will connect again until a reload).
    #[allow(clippy::type_complexity)]
    pub(super) fn reset_runtime(
        &self,
        restart: bool,
    ) -> (
        Vec<(String, Arc<Connection>)>,
        Vec<JoinHandle<()>>,
        Vec<String>,
    ) {
        let mut connections = Vec::new();
        let mut drivers = Vec::new();
        let mut enabled = Vec::new();
        let mut servers = self.servers.write();
        // Lock order: `servers` first, then `settings`.
        let settings = self.settings.read();
        for state in servers.iter_mut() {
            state.epoch += 1;
            state.attempting = false;
            cancel_pending_connect(state);
            if let Some(connection) = state.connection.take() {
                connections.push((state.name.clone(), connection));
            }
            if let Some(driver) = state.driver.take() {
                drivers.push(driver);
            }
            state.tools = None;
            state.tools_stale = false;
            state.instructions = false;
            let runnable = settings
                .server(&state.name)
                .map(|server| server.enabled)
                .unwrap_or(false);
            let status = if restart {
                initial_status(settings.enabled, runnable)
            } else {
                ServerStatus::Disabled
            };
            state.status.send_replace(status);
            if restart && runnable && settings.enabled {
                enabled.push(state.name.clone());
            }
        }
        (connections, drivers, enabled)
    }

    /// Same as [`McpManager::reset_runtime`] for one server.
    pub(super) fn reset_server(
        &self,
        name: &str,
        connecting: bool,
    ) -> (Option<Arc<Connection>>, Option<JoinHandle<()>>) {
        let mut servers = self.servers.write();
        let Some(state) = servers.iter_mut().find(|state| state.name == name) else {
            return (None, None);
        };
        state.epoch += 1;
        state.attempting = false;
        cancel_pending_connect(state);
        state.tools = None;
        state.tools_stale = false;
        state.instructions = false;
        if connecting {
            state.status.send_replace(ServerStatus::Connecting);
        }
        (state.connection.take(), state.driver.take())
    }

    /// Wait for a status change to leave `Connecting`.
    pub(super) async fn wait_settled(&self, name: &str, deadline: Instant) -> Settled {
        let Some(mut status_rx) = self.status_watch(name) else {
            return Settled::Unavailable;
        };
        loop {
            // See `wait_for_connection`: one receiver, marked as seen on every
            // pass, is what makes `changed()` block instead of spin.
            let status = status_rx.borrow_and_update().clone();
            match status {
                ServerStatus::Connected { .. } => return Settled::Connected,
                ServerStatus::Failed { reason } => return Settled::Failed(reason),
                ServerStatus::Disabled => return Settled::Unavailable,
                ServerStatus::Connecting => {}
            }
            match tokio::time::timeout_at(deadline, status_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Settled::Unavailable,
                Err(_) => return Settled::Timeout,
            }
        }
    }

    /// Test-only: put one server into a state without a real connection, so
    /// status rendering can be exercised for states that need a live fixture.
    #[cfg(test)]
    pub(crate) fn force_state(
        &self,
        server: &str,
        status: ServerStatus,
        tools: Option<Vec<McpToolDefinition>>,
    ) {
        let mut servers = self.servers.write();
        let Some(state) = servers.iter_mut().find(|state| state.name == server) else {
            return;
        };
        state.instructions = tools.is_some();
        state.tools = tools;
        state.tools_stale = false;
        state.status.send_replace(status);
    }
}
