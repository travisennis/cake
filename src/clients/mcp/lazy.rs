//! On-demand connections for deferred MCP servers.
//!
//! A deferred server is configured but not started until `ToolSearch` needs
//! its catalog. Each server has one connection state: a first connection is
//! shared by concurrent searches, a connected server can be refreshed, and a
//! failed start is terminal for the run.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use tokio::sync::Mutex as AsyncMutex;

use crate::clients::mcp::{McpConnectionFailure, McpServer, connect_server};
use crate::concurrency::MAX_CONCURRENT_AGENT_OPERATIONS;
use crate::config::mcp::{McpServerConfig, registered_server_prefix};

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
    /// The first connection attempt failed; this is terminal for the run.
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
}

impl McpConnection {
    fn new() -> Self {
        Self {
            state: Mutex::new(McpConnectionState::Unconnected),
            gate: AsyncMutex::new(()),
        }
    }

    fn state(&self) -> McpConnectionState {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_state(&self, state: McpConnectionState) {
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

    async fn ensure(&self, config: &McpServerConfig, cwd: &std::path::Path) -> McpConnectionState {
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

/// Deferred MCP servers and their connection states.
#[derive(Clone)]
pub struct LazyMcpRuntime {
    cwd: PathBuf,
    servers: Arc<Vec<LazyMcpServer>>,
    enabled_tools: Option<Arc<Vec<String>>>,
}

struct LazyMcpServer {
    config: McpServerConfig,
    connection: Arc<McpConnection>,
}

/// Servers available after one connection attempt and the ones that failed.
#[derive(Debug, Default)]
pub struct LazyConnectOutcome {
    /// Every connected lazy server, in configuration order.
    pub servers: Vec<McpServer>,
    /// Selected servers that could not start, with bounded failure data.
    pub failed: Vec<McpConnectionFailure>,
}

impl LazyMcpRuntime {
    /// Build a runtime over deferred server definitions.
    #[must_use]
    pub fn new(
        cwd: PathBuf,
        configs: Vec<McpServerConfig>,
        enabled_tools: Option<&[String]>,
    ) -> Self {
        let servers = configs
            .into_iter()
            .map(|config| LazyMcpServer {
                config,
                connection: Arc::new(McpConnection::new()),
            })
            .collect();
        Self {
            cwd,
            servers: Arc::new(servers),
            enabled_tools: enabled_tools.map(|names| Arc::new(names.to_vec())),
        }
    }

    /// Whether no deferred servers need a connection.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Configured definitions in discovery order.
    pub fn configs(&self) -> impl Iterator<Item = &McpServerConfig> {
        self.servers.iter().map(|server| &server.config)
    }

    /// Configured server names in discovery order.
    #[must_use]
    pub fn server_names(&self) -> Vec<&str> {
        self.servers
            .iter()
            .map(|server| server.config.name.as_str())
            .collect()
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
        self.servers.iter().any(|server| {
            registered_server_prefix(&server.config.name)
                .is_some_and(|prefix| name.starts_with(&prefix))
        })
    }

    /// Every lazy server already connected in this run.
    #[must_use]
    pub fn connected_servers(&self) -> Vec<McpServer> {
        self.servers
            .iter()
            .filter_map(|server| match server.connection.state() {
                McpConnectionState::Connected(connected) => Some((*connected).clone()),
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

    /// Connect the named server, or every deferred server when unnamed.
    ///
    /// A server that is already connected or failed is not started again.
    pub async fn connect(&self, server: Option<&str>) -> LazyConnectOutcome {
        self.ensure(|entry| {
            server.is_none_or(|name| entry.config.name.eq_ignore_ascii_case(name.trim()))
        })
        .await
    }

    /// Connect the servers that own any of the registered tool names.
    pub async fn connect_for_tools(&self, tools: &[String]) -> LazyConnectOutcome {
        let names: HashSet<&str> = self
            .servers
            .iter()
            .filter(|server| {
                registered_server_prefix(&server.config.name)
                    .is_some_and(|prefix| tools.iter().any(|tool| tool.starts_with(&prefix)))
            })
            .map(|server| server.config.name.as_str())
            .collect();
        self.ensure(|entry| names.contains(entry.config.name.as_str()))
            .await
    }

    async fn ensure<F>(&self, mut selected: F) -> LazyConnectOutcome
    where
        F: FnMut(&LazyMcpServer) -> bool,
    {
        let cwd = self.cwd.clone();
        let targets: Vec<(McpServerConfig, Arc<McpConnection>)> = self
            .servers
            .iter()
            .filter(|server| selected(server))
            .map(|server| (server.config.clone(), Arc::clone(&server.connection)))
            .collect();
        let results = futures::stream::iter(targets.into_iter().map(|(config, connection)| {
            let cwd = cwd.clone();
            async move { connection.ensure(&config, &cwd).await }
        }))
        .buffered(MAX_CONCURRENT_AGENT_OPERATIONS)
        .collect::<Vec<_>>()
        .await;

        let failed = results
            .into_iter()
            .filter_map(|state| match state {
                McpConnectionState::Failed(failure) => Some(failure),
                _ => None,
            })
            .collect();
        LazyConnectOutcome {
            servers: self.connected_servers(),
            failed,
        }
    }
}

impl std::fmt::Debug for LazyMcpRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LazyMcpRuntime")
            .field("cwd", &self.cwd)
            .field("servers", &self.server_names())
            .field("enabled_tools", &self.enabled_tools)
            .finish_non_exhaustive()
    }
}
