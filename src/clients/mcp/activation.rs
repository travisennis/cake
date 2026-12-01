//! Deferred MCP tool catalog and activation state.
//!
//! A deferred tool starts in the catalog inactive. `ToolSearch` queues names,
//! and the agent marks one active only after its registry entry succeeds.
//! Removing a tool or server drops it from the catalog, so the active set is
//! derived from catalog entries and never from registry presence.

use std::collections::HashSet;
use std::sync::Arc;

use crate::clients::mcp::{McpClient, McpTool};

/// One deferred MCP tool and its activation latch.
#[derive(Clone)]
pub struct McpToolEntry {
    /// Local server name.
    pub server: String,
    /// The advertised tool definition.
    pub tool: McpTool,
    /// Live connection used by the tool executor.
    pub client: Arc<McpClient>,
    active: bool,
}

/// The deferred MCP catalog, activation requests, and restore queue.
#[derive(Default)]
pub struct McpToolState {
    catalog: Vec<McpToolEntry>,
    pending_activations: Vec<String>,
    pending_restored: Vec<String>,
}

/// The only mutation path for catalog entries.
enum McpToolTransition<'a> {
    Upsert {
        server: &'a str,
        tool: &'a McpTool,
        client: Arc<McpClient>,
    },
    Remove {
        server: &'a str,
        registered_name: &'a str,
    },
    Activate {
        registered_name: &'a str,
    },
    Deactivate {
        registered_name: &'a str,
    },
}

impl McpToolState {
    /// Every deferred tool in discovery order.
    #[must_use]
    pub fn catalog(&self) -> &[McpToolEntry] {
        &self.catalog
    }

    /// Find one deferred tool by registered name.
    #[must_use]
    pub fn get(&self, registered_name: &str) -> Option<&McpToolEntry> {
        self.catalog
            .iter()
            .find(|entry| entry.tool.registered_name == registered_name)
    }

    /// Whether the deferred catalog is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.catalog.is_empty()
    }

    /// Registered names whose catalog entry is active.
    #[must_use]
    pub fn active_names(&self) -> HashSet<String> {
        self.catalog
            .iter()
            .filter(|entry| entry.active)
            .map(|entry| entry.tool.registered_name.clone())
            .collect()
    }

    /// Whether one catalog entry is active.
    #[must_use]
    pub fn is_active(&self, registered_name: &str) -> bool {
        self.get(registered_name).is_some_and(|entry| entry.active)
    }

    /// Add a tool or replace its definition while preserving its latch.
    pub fn upsert(&mut self, server: &str, tool: &McpTool, client: Arc<McpClient>) {
        self.apply(McpToolTransition::Upsert {
            server,
            tool,
            client,
        });
    }

    /// Remove a tool from the catalog, which also clears its active latch.
    pub fn remove(&mut self, server: &str, registered_name: &str) {
        self.apply(McpToolTransition::Remove {
            server,
            registered_name,
        });
    }

    /// Mark one catalog entry active, returning whether it exists.
    pub fn activate(&mut self, registered_name: &str) -> bool {
        self.apply(McpToolTransition::Activate { registered_name });
        self.is_active(registered_name)
    }

    /// Clear one catalog entry's active latch.
    pub fn deactivate(&mut self, registered_name: &str) {
        self.apply(McpToolTransition::Deactivate { registered_name });
    }

    /// Clear active latches excluded by an exact-name allowlist.
    pub fn deactivate_disallowed(&mut self, enabled_tools: Option<&[String]>) {
        let Some(enabled_tools) = enabled_tools else {
            return;
        };
        let disallowed: Vec<String> = self
            .catalog
            .iter()
            .filter(|entry| {
                !enabled_tools
                    .iter()
                    .any(|name| name == &entry.tool.registered_name)
            })
            .map(|entry| entry.tool.registered_name.clone())
            .collect();
        for registered_name in disallowed {
            self.deactivate(&registered_name);
        }
    }

    /// Queue names selected by one `ToolSearch` batch.
    pub fn queue_activations(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            if !self
                .pending_activations
                .iter()
                .any(|pending| pending == &name)
            {
                self.pending_activations.push(name);
            }
        }
    }

    /// Take every queued activation request.
    pub fn take_activations(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_activations)
    }

    /// Queue a restored tool that needs a lazy server connection.
    pub fn queue_restore(&mut self, name: String) {
        if !self.pending_restored.iter().any(|pending| pending == &name) {
            self.pending_restored.push(name);
        }
    }

    /// Take every restored name waiting for a lazy server.
    pub fn take_restored(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_restored)
    }

    fn apply(&mut self, transition: McpToolTransition<'_>) {
        match transition {
            McpToolTransition::Upsert {
                server,
                tool,
                client,
            } => {
                if let Some(entry) = self
                    .catalog
                    .iter_mut()
                    .find(|entry| entry.tool.registered_name == tool.registered_name)
                {
                    entry.server = server.to_string();
                    entry.tool = tool.clone();
                    entry.client = client;
                } else {
                    self.catalog.push(McpToolEntry {
                        server: server.to_string(),
                        tool: tool.clone(),
                        client,
                        active: false,
                    });
                }
            },
            McpToolTransition::Remove {
                server,
                registered_name,
            } => self.catalog.retain(|entry| {
                entry.server != server || entry.tool.registered_name != registered_name
            }),
            McpToolTransition::Activate { registered_name } => {
                if let Some(entry) = self
                    .catalog
                    .iter_mut()
                    .find(|entry| entry.tool.registered_name == registered_name)
                {
                    entry.active = true;
                }
            },
            McpToolTransition::Deactivate { registered_name } => {
                if let Some(entry) = self
                    .catalog
                    .iter_mut()
                    .find(|entry| entry.tool.registered_name == registered_name)
                {
                    entry.active = false;
                }
            },
        }
    }
}
