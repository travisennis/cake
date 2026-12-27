//! Runtime state for visible MCP servers.
//!
//! Every visible enabled server has one entry and one connection state. An
//! eager server starts connected or failed from startup results. A deferred
//! server stays unconnected until `ToolSearch` needs it. A failed server can be
//! explicitly reconnected with its preserved startup definition; attempts for
//! one server serialize behind its gate and status changes publish to serve.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::clients::mcp::failure::McpConnectionFailure;
use crate::clients::mcp::{McpFailureReason, McpServer, connect_server};
use crate::concurrency::MAX_CONCURRENT_AGENT_OPERATIONS;
use crate::config::mcp::{McpServerConfig, registered_server_prefix};

/// Published state of one visible enabled MCP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpServerState {
    /// Configured but not started yet.
    Deferred,
    /// Connected with a usable tool catalog.
    Ready,
    /// Failed to connect or lost its connection.
    Unavailable,
}

/// One server's published status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatus {
    /// Configured server name.
    pub server: String,
    /// Current lifecycle state.
    pub state: McpServerState,
    /// Stable failure reason code when unavailable.
    pub reason: Option<&'static str>,
    /// Configured display-only hint when unavailable.
    pub hint: Option<String>,
}

/// One deferred server's connection lifecycle.
#[derive(Clone)]
pub enum McpConnectionState {
    /// The server has never been started.
    Unconnected,
    /// A connection is in flight. A cancelled attempt leaves this state, and
    /// the next caller retries instead of waiting forever.
    Connecting,
    /// The server is connected and can be refreshed by a tool-list change.
    Connected(Arc<McpServer>),
    /// The server is unavailable; a failed reconnect keeps the definition.
    Failed(McpConnectionFailure),
}

impl McpConnectionState {
    const fn is_settled(&self) -> bool {
        matches!(self, Self::Connected(_) | Self::Failed(_))
    }
}

impl std::fmt::Debug for McpConnectionState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconnected => formatter.write_str("Unconnected"),
            Self::Connecting => formatter.write_str("Connecting"),
            Self::Connected(server) => formatter.debug_tuple("Connected").field(server).finish(),
            Self::Failed(error) => formatter.debug_tuple("Failed").field(error).finish(),
        }
    }
}

struct McpConnection {
    state: Mutex<McpConnectionState>,
    gate: AsyncMutex<()>,
    reconnecting: AtomicBool,
    watching: AtomicBool,
}

impl McpConnection {
    fn new(initial: McpConnectionState) -> Self {
        Self {
            state: Mutex::new(initial),
            gate: AsyncMutex::new(()),
            reconnecting: AtomicBool::new(false),
            watching: AtomicBool::new(false),
        }
    }

    fn state(&self) -> McpConnectionState {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_state(&self, state: McpConnectionState) {
        if !matches!(state, McpConnectionState::Connected(_)) {
            self.watching.store(false, Ordering::SeqCst);
        }
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    }

    fn update(&self, server: McpServer) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&*state, McpConnectionState::Connected(_)) {
            *state = McpConnectionState::Connected(Arc::new(server));
        }
    }

    fn mark_lost_if_closed(&self, config: &McpServerConfig) -> bool {
        let lost = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lost = matches!(
                &*state,
                McpConnectionState::Connected(server) if !server.client.is_connected()
            );
            if lost {
                *state = McpConnectionState::Failed(McpConnectionFailure::connection_lost(config));
            }
            lost
        };
        if lost {
            self.watching.store(false, Ordering::SeqCst);
        }
        lost
    }

    async fn ensure(&self, config: &McpServerConfig, cwd: &Path) -> McpConnectionState {
        let _gate = self.gate.lock().await;
        let current = self.state();
        if current.is_settled() {
            return current;
        }
        self.set_state(McpConnectionState::Connecting);
        let next = match connect_server(config, cwd).await {
            Ok(server) => McpConnectionState::Connected(Arc::new(server)),
            Err(failure) => {
                eprintln!(
                    "warning: skipping deferred MCP server '{}': {}",
                    failure.server(),
                    failure.detail_with_hint()
                );
                McpConnectionState::Failed(failure)
            },
        };
        self.set_state(next.clone());
        next
    }
}

/// One visible server and its initial startup result.
pub struct McpRuntimeEntry {
    config: McpServerConfig,
    deferred: bool,
    initial: Option<Result<McpServer, McpConnectionFailure>>,
}

impl McpRuntimeEntry {
    /// A deferred server that has not started yet.
    #[must_use]
    pub const fn deferred(config: McpServerConfig) -> Self {
        Self {
            config,
            deferred: true,
            initial: None,
        }
    }

    /// An eager server that connected during startup.
    #[must_use]
    pub const fn connected(config: McpServerConfig, server: McpServer) -> Self {
        Self {
            config,
            deferred: false,
            initial: Some(Ok(server)),
        }
    }

    /// An eager server that failed during startup.
    #[must_use]
    pub const fn failed(config: McpServerConfig, failure: McpConnectionFailure) -> Self {
        Self {
            config,
            deferred: false,
            initial: Some(Err(failure)),
        }
    }
}

struct McpRuntimeServer {
    config: McpServerConfig,
    deferred: bool,
    connection: Arc<McpConnection>,
}

/// Servers available after one connection attempt and the ones that failed.
#[derive(Debug, Default)]
pub struct McpConnectOutcome {
    /// Selected deferred servers that are connected, in configuration order.
    pub servers: Vec<McpServer>,
    /// Selected servers that could not start, with bounded failure data.
    pub failed: Vec<McpConnectionFailure>,
}

/// Why an explicit reconnect request was rejected before it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpReconnectError {
    /// No visible enabled server has that name.
    Unknown,
    /// The server is deferred or already ready.
    NotFailed,
    /// Another reconnect attempt for the server is already in flight.
    Busy,
}

/// Terminal outcome of one explicit reconnect attempt.
#[derive(Debug)]
pub enum McpReconnectOutcome {
    /// The server connected with this snapshot.
    Reconnected(McpServer),
    /// The attempt failed and kept the preserved definition.
    Failed(McpConnectionFailure),
    /// The server changed state before the attempt acquired its gate.
    NotFailed,
}

struct ReconnectBusy {
    connection: Arc<McpConnection>,
}

impl Drop for ReconnectBusy {
    fn drop(&mut self) {
        self.connection.reconnecting.store(false, Ordering::SeqCst);
    }
}

/// One accepted reconnect attempt that has not run yet.
pub struct McpReconnectAttempt {
    config: McpServerConfig,
    cwd: PathBuf,
    connection: Arc<McpConnection>,
    runtime: Arc<McpRuntime>,
    _busy: ReconnectBusy,
}

impl McpReconnectAttempt {
    /// Run the reconnect with the preserved startup definition.
    pub async fn run(self) -> McpReconnectOutcome {
        let _gate = self.connection.gate.lock().await;
        let current = self.connection.state();
        if let McpConnectionState::Connected(server) = current {
            return McpReconnectOutcome::Reconnected((*server).clone());
        }
        if !matches!(current, McpConnectionState::Failed(_)) {
            return McpReconnectOutcome::NotFailed;
        }
        match connect_server(&self.config, &self.cwd).await {
            Ok(server) => {
                self.connection
                    .set_state(McpConnectionState::Connected(Arc::new(server.clone())));
                watch_connection(&self.connection, &self.config, &self.runtime.status_tx);
                self.runtime.notify_status_change();
                McpReconnectOutcome::Reconnected(server)
            },
            Err(failure) => {
                self.connection
                    .set_state(McpConnectionState::Failed(failure.clone()));
                self.runtime.notify_status_change();
                McpReconnectOutcome::Failed(failure)
            },
        }
    }
}

/// Visible MCP servers, their connection states, and status publication.
#[derive(Clone)]
pub struct McpRuntime {
    cwd: PathBuf,
    servers: Arc<Vec<McpRuntimeServer>>,
    enabled_tools: Option<Arc<Vec<String>>>,
    status_tx: watch::Sender<u64>,
}

impl McpRuntime {
    /// Build a runtime over visible enabled server definitions and startup
    /// results.
    #[must_use]
    pub fn new(
        cwd: PathBuf,
        entries: Vec<McpRuntimeEntry>,
        enabled_tools: Option<&[String]>,
    ) -> Self {
        let (status_tx, _) = watch::channel(0_u64);
        let servers = entries
            .into_iter()
            .map(|entry| {
                let initial = match entry.initial {
                    Some(Ok(server)) => McpConnectionState::Connected(Arc::new(server)),
                    Some(Err(failure)) => McpConnectionState::Failed(failure),
                    None => McpConnectionState::Unconnected,
                };
                McpRuntimeServer {
                    config: entry.config,
                    deferred: entry.deferred,
                    connection: Arc::new(McpConnection::new(initial)),
                }
            })
            .collect::<Vec<_>>();
        for server in &servers {
            watch_connection(&server.connection, &server.config, &status_tx);
        }
        Self {
            cwd,
            servers: Arc::new(servers),
            enabled_tools: enabled_tools.map(|names| Arc::new(names.to_vec())),
            status_tx,
        }
    }

    /// Subscribe to status version changes.
    pub fn subscribe_status(&self) -> watch::Receiver<u64> {
        self.status_tx.subscribe()
    }

    fn notify_status_change(&self) {
        bump_status(&self.status_tx);
    }

    /// Whether at least one deferred server exists.
    #[must_use]
    pub fn has_deferred_servers(&self) -> bool {
        self.servers.iter().any(|server| server.deferred)
    }

    /// Deferred definitions in discovery order.
    pub fn configs(&self) -> impl Iterator<Item = &McpServerConfig> {
        self.servers
            .iter()
            .filter(|server| server.deferred)
            .map(|server| &server.config)
    }

    /// Deferred server names in discovery order.
    #[must_use]
    pub fn server_names(&self) -> Vec<&str> {
        self.configs().map(|config| config.name.as_str()).collect()
    }

    /// Whether the exact-name allowlist permits one registered tool.
    #[must_use]
    pub fn tool_enabled(&self, name: &str) -> bool {
        self.enabled_tools
            .as_ref()
            .is_none_or(|names| names.iter().any(|enabled| enabled == name))
    }

    /// Whether one registered name could come from a deferred server.
    #[must_use]
    pub fn owns_tool(&self, name: &str) -> bool {
        self.servers
            .iter()
            .filter(|server| server.deferred)
            .any(|server| {
                registered_server_prefix(&server.config.name)
                    .is_some_and(|prefix| name.starts_with(&prefix))
            })
    }

    /// Every server currently connected, in configuration order.
    #[must_use]
    pub fn connected_servers(&self) -> Vec<McpServer> {
        self.refresh_health();
        self.servers
            .iter()
            .filter_map(|server| match server.connection.state() {
                McpConnectionState::Connected(connected) if connected.client.is_connected() => {
                    Some((*connected).clone())
                },
                _ => None,
            })
            .collect()
    }

    /// Replace one connected server's snapshot after a tool-list refresh.
    pub fn update_server(&self, server: McpServer) {
        if let Some(entry) = self
            .servers
            .iter()
            .find(|entry| entry.config.name == server.name)
        {
            entry.connection.update(server);
        }
    }

    /// Mark connections whose transport closed as failed.
    pub fn refresh_health(&self) -> bool {
        let mut changed = false;
        for entry in self.servers.iter() {
            if entry.connection.mark_lost_if_closed(&entry.config) {
                changed = true;
            }
        }
        if changed {
            self.notify_status_change();
        }
        changed
    }

    /// Publish every visible server's current status.
    #[must_use]
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.refresh_health();
        self.servers
            .iter()
            .map(|entry| status_for(&entry.connection.state(), &entry.config))
            .collect()
    }

    /// Connect the named deferred server, or every deferred server.
    ///
    /// A server that is already connected or failed is not started again.
    pub async fn connect(&self, server: Option<&str>) -> McpConnectOutcome {
        self.ensure(|entry| {
            entry.deferred
                && server.is_none_or(|name| entry.config.name.eq_ignore_ascii_case(name.trim()))
        })
        .await
    }

    /// Connect deferred servers that own any of the registered tool names.
    pub async fn connect_for_tools(&self, tools: &[String]) -> McpConnectOutcome {
        let names: HashSet<&str> = self
            .servers
            .iter()
            .filter(|server| {
                server.deferred
                    && registered_server_prefix(&server.config.name)
                        .is_some_and(|prefix| tools.iter().any(|tool| tool.starts_with(&prefix)))
            })
            .map(|server| server.config.name.as_str())
            .collect();
        self.ensure(|entry| names.contains(entry.config.name.as_str()))
            .await
    }

    /// Validate one explicit reconnect request and reserve its per-server slot.
    ///
    /// # Errors
    ///
    /// Returns [`McpReconnectError::Unknown`] for no visible enabled server,
    /// [`McpReconnectError::NotFailed`] for a deferred or ready server, and
    /// [`McpReconnectError::Busy`] while one attempt is already running.
    pub fn prepare_reconnect(
        self: &Arc<Self>,
        server: &str,
    ) -> Result<McpReconnectAttempt, McpReconnectError> {
        self.refresh_health();
        let Some(entry) = self
            .servers
            .iter()
            .find(|entry| entry.config.name == server)
        else {
            return Err(McpReconnectError::Unknown);
        };
        if !matches!(entry.connection.state(), McpConnectionState::Failed(_)) {
            return Err(McpReconnectError::NotFailed);
        }
        if entry
            .connection
            .reconnecting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(McpReconnectError::Busy);
        }
        Ok(McpReconnectAttempt {
            config: entry.config.clone(),
            cwd: self.cwd.clone(),
            connection: Arc::clone(&entry.connection),
            runtime: Arc::clone(self),
            _busy: ReconnectBusy {
                connection: Arc::clone(&entry.connection),
            },
        })
    }

    async fn ensure<F>(&self, mut selected: F) -> McpConnectOutcome
    where
        F: FnMut(&McpRuntimeServer) -> bool,
    {
        let cwd = self.cwd.clone();
        let targets: Vec<(McpServerConfig, Arc<McpConnection>)> = self
            .servers
            .iter()
            .filter(|server| selected(server))
            .map(|server| (server.config.clone(), Arc::clone(&server.connection)))
            .collect();
        if targets.is_empty() {
            return McpConnectOutcome::default();
        }
        let results = futures::stream::iter(targets.into_iter().map(|(config, connection)| {
            let cwd = cwd.clone();
            async move {
                let state = connection.ensure(&config, &cwd).await;
                (config, connection, state)
            }
        }))
        .buffered(MAX_CONCURRENT_AGENT_OPERATIONS)
        .collect::<Vec<_>>()
        .await;
        self.notify_status_change();
        let mut outcome = McpConnectOutcome::default();
        for (config, connection, state) in results {
            match state {
                McpConnectionState::Connected(server) => {
                    watch_connection(&connection, &config, &self.status_tx);
                    outcome.servers.push((*server).clone());
                },
                McpConnectionState::Failed(failure) => outcome.failed.push(failure),
                McpConnectionState::Unconnected | McpConnectionState::Connecting => {},
            }
        }
        outcome
    }
}

fn bump_status(status_tx: &watch::Sender<u64>) {
    status_tx.send_modify(|version| *version = version.wrapping_add(1));
}

fn watch_connection(
    connection: &Arc<McpConnection>,
    config: &McpServerConfig,
    status_tx: &watch::Sender<u64>,
) {
    let McpConnectionState::Connected(server) = connection.state() else {
        return;
    };
    if connection
        .watching
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let client = Arc::clone(&server.client);
    let connection = Arc::clone(connection);
    let config = config.clone();
    let status_tx = status_tx.clone();
    tokio::spawn(async move {
        client.wait_closed().await;
        if connection.mark_lost_if_closed(&config) {
            bump_status(&status_tx);
        }
    });
}

fn status_for(state: &McpConnectionState, config: &McpServerConfig) -> McpServerStatus {
    match state {
        McpConnectionState::Unconnected | McpConnectionState::Connecting => McpServerStatus {
            server: config.name.clone(),
            state: McpServerState::Deferred,
            reason: None,
            hint: None,
        },
        McpConnectionState::Connected(server) if server.client.is_connected() => McpServerStatus {
            server: config.name.clone(),
            state: McpServerState::Ready,
            reason: None,
            hint: None,
        },
        McpConnectionState::Connected(_) => McpServerStatus {
            server: config.name.clone(),
            state: McpServerState::Unavailable,
            reason: Some(McpFailureReason::ConnectionLost.as_str()),
            hint: config.hint.clone(),
        },
        McpConnectionState::Failed(failure) => McpServerStatus {
            server: config.name.clone(),
            state: McpServerState::Unavailable,
            reason: Some(failure.reason_code()),
            hint: failure.hint().map(str::to_string),
        },
    }
}

impl std::fmt::Debug for McpRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self
            .servers
            .iter()
            .map(|server| server.config.name.as_str())
            .collect();
        formatter
            .debug_struct("McpRuntime")
            .field("cwd", &self.cwd)
            .field("servers", &names)
            .field("enabled_tools", &self.enabled_tools)
            .finish_non_exhaustive()
    }
}
