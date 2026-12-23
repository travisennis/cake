//! MCP server status publication and explicit reconnect control for `cake serve`.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;

use crate::cli::serve::{ServeFrame, emit, serve_error};
use crate::clients::mcp::{
    McpReconnectError, McpReconnectOutcome, McpRuntime, McpServerState, McpServerStatus,
};

pub(super) struct ReconnectEvent {
    pub(super) server: String,
    pub(super) outcome: McpReconnectOutcome,
}

pub(super) struct ServeMcp {
    runtime: Option<Arc<McpRuntime>>,
    reconnect_tx: UnboundedSender<ReconnectEvent>,
    reconnect_tasks: HashMap<String, AbortHandle>,
    published: HashMap<String, McpServerStatus>,
}

impl ServeMcp {
    pub(super) fn new(
        runtime: Option<Arc<McpRuntime>>,
    ) -> (Self, UnboundedReceiver<ReconnectEvent>) {
        let (reconnect_tx, reconnect_rx) = unbounded_channel();
        (
            Self {
                runtime,
                reconnect_tx,
                reconnect_tasks: HashMap::new(),
                published: HashMap::new(),
            },
            reconnect_rx,
        )
    }

    pub(super) fn status_receiver(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.subscribe_status())
    }

    pub(super) fn sync_statuses(&mut self) -> anyhow::Result<bool> {
        let Some(runtime) = &self.runtime else {
            return Ok(true);
        };
        let current = runtime.statuses();
        for status in &current {
            if self.published.get(&status.server) == Some(status) {
                continue;
            }
            if !emit(&ServeFrame::McpServerStatus {
                server: status.server.clone(),
                state: status.state,
                reason: status.reason,
                hint: status.hint.clone(),
            })? {
                return Ok(false);
            }
        }
        self.published = current
            .into_iter()
            .map(|status| (status.server.clone(), status))
            .collect();
        Ok(true)
    }

    pub(super) fn request_reconnect(&mut self, server: &str) -> anyhow::Result<bool> {
        let Some(runtime) = self.runtime.clone() else {
            return emit_reconnect_error(
                "unknown_mcp_server",
                format!("MCP server '{server}' is not available for reconnect"),
            );
        };
        let prepared = runtime.prepare_reconnect(server);
        if !self.sync_statuses()? {
            return Ok(false);
        }
        match prepared {
            Ok(attempt) => {
                let sender = self.reconnect_tx.clone();
                let name = server.to_string();
                let task_name = name.clone();
                let handle = tokio::spawn(async move {
                    let outcome = attempt.run().await;
                    drop(sender.send(ReconnectEvent {
                        server: name,
                        outcome,
                    }));
                });
                self.reconnect_tasks
                    .insert(task_name, handle.abort_handle());
                Ok(true)
            },
            Err(error) => emit_reconnect_error(
                reconnect_error_code(error),
                reconnect_error_message(error, server),
            ),
        }
    }

    pub(super) fn handle_reconnect_event(&mut self, event: ReconnectEvent) -> anyhow::Result<bool> {
        self.reconnect_tasks.remove(&event.server);
        if !self.sync_statuses()? {
            return Ok(false);
        }
        let frame = match event.outcome {
            McpReconnectOutcome::Reconnected(server) => ServeFrame::McpReconnectResult {
                server: server.name,
                state: McpServerState::Ready,
                reason: None,
                hint: None,
            },
            McpReconnectOutcome::Failed(failure) => ServeFrame::McpReconnectResult {
                server: failure.server().to_string(),
                state: McpServerState::Unavailable,
                reason: Some(failure.reason_code()),
                hint: failure.hint().map(str::to_string),
            },
            McpReconnectOutcome::NotFailed => {
                let status = self.status_for(&event.server);
                match status {
                    Some(status) => ServeFrame::McpReconnectResult {
                        server: status.server,
                        state: status.state,
                        reason: status.reason,
                        hint: status.hint,
                    },
                    None => ServeFrame::McpReconnectResult {
                        server: event.server,
                        state: McpServerState::Deferred,
                        reason: None,
                        hint: None,
                    },
                }
            },
        };
        emit(&frame)
    }

    pub(super) fn abort_reconnects(&mut self) {
        for (_, handle) in self.reconnect_tasks.drain() {
            handle.abort();
        }
    }

    fn status_for(&self, server: &str) -> Option<McpServerStatus> {
        self.runtime.as_ref().and_then(|runtime| {
            runtime
                .statuses()
                .into_iter()
                .find(|status| status.server == server)
        })
    }
}

const fn reconnect_error_code(error: McpReconnectError) -> &'static str {
    match error {
        McpReconnectError::Unknown => "unknown_mcp_server",
        McpReconnectError::NotFailed => "mcp_server_not_failed",
        McpReconnectError::Busy => "mcp_reconnect_busy",
    }
}

fn reconnect_error_message(error: McpReconnectError, server: &str) -> String {
    match error {
        McpReconnectError::Unknown => {
            format!("MCP server '{server}' is not known to this owner")
        },
        McpReconnectError::NotFailed => format!("MCP server '{server}' is not failed"),
        McpReconnectError::Busy => format!("MCP server '{server}' is already reconnecting"),
    }
}

fn emit_reconnect_error(code: &'static str, message: String) -> anyhow::Result<bool> {
    emit(&serve_error(
        code,
        message,
        false,
        None,
        Some("mcp_reconnect".to_string()),
    ))
}
