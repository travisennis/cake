//! Typed, bounded diagnostics for stdio MCP connection failures.

use std::fmt;

use serde::Serialize;

use crate::config::mcp::McpServerConfig;

/// Stage where a stdio MCP connection attempt failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailureStage {
    /// Starting the configured executable.
    Spawn,
    /// Negotiating the protocol handshake.
    Initialize,
    /// Validating the handshake response or protocol version.
    Protocol,
    /// Reading the server's tool list.
    ToolList,
    /// A previously connected server closed its transport.
    Connection,
}

impl McpFailureStage {
    /// Stable `snake_case` label for diagnostics and machine output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Initialize => "initialize",
            Self::Protocol => "protocol",
            Self::ToolList => "tool_list",
            Self::Connection => "connection",
        }
    }

    /// Human phrase used in diagnostic summaries.
    const fn human(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Initialize => "initialize",
            Self::Protocol => "protocol handshake",
            Self::ToolList => "tools/list",
            Self::Connection => "connection",
        }
    }
}

/// Bounded reason code for a failed stdio MCP connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailureReason {
    /// The configured executable does not exist.
    MissingExecutable,
    /// The configured executable could not be started.
    SpawnFailed,
    /// The initialize handshake exceeded its timeout.
    InitializeTimeout,
    /// The initialize handshake failed or the connection closed.
    InitializeFailed,
    /// Cake and the server share no protocol version.
    ProtocolUnsupported,
    /// The server returned a malformed handshake response.
    ProtocolFailed,
    /// `tools/list` failed, timed out, or returned an invalid result.
    ToolListFailed,
    /// A previously connected transport closed.
    ConnectionLost,
}

impl McpFailureReason {
    /// Stable `snake_case` reason code safe for model context and clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingExecutable => "missing_executable",
            Self::SpawnFailed => "spawn_failed",
            Self::InitializeTimeout => "initialize_timeout",
            Self::InitializeFailed => "initialize_failed",
            Self::ProtocolUnsupported => "protocol_unsupported",
            Self::ProtocolFailed => "protocol_failed",
            Self::ToolListFailed => "tool_list_failed",
            Self::ConnectionLost => "connection_lost",
        }
    }
}

/// One observed stdio connection failure with its preserved definition.
#[derive(Clone)]
pub struct McpConnectionFailure {
    /// Server definition, preserved for a later reconnect attempt.
    pub config: Box<McpServerConfig>,
    /// Stage where the attempt failed.
    pub stage: McpFailureStage,
    /// Bounded reason code.
    pub reason: McpFailureReason,
    /// Cake-authored safe detail without server-supplied text.
    pub detail: String,
}

impl McpConnectionFailure {
    /// Configured server name.
    #[must_use]
    pub fn server(&self) -> &str {
        &self.config.name
    }

    /// Configured display-only hint, when present.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.config.hint.as_deref()
    }

    /// Stable reason code safe for `ToolSearch` and clients.
    #[must_use]
    pub const fn reason_code(&self) -> &'static str {
        self.reason.as_str()
    }

    pub(super) fn connection_lost(config: &McpServerConfig) -> Self {
        Self {
            config: Box::new(config.clone()),
            stage: McpFailureStage::Connection,
            reason: McpFailureReason::ConnectionLost,
            detail: "server closed the connection".to_string(),
        }
    }

    /// Safe detail followed by the configured hint, when present.
    #[must_use]
    pub fn detail_with_hint(&self) -> String {
        self.hint().map_or_else(
            || self.detail.clone(),
            |hint| format!("{}. Hint: {hint}", self.detail.trim_end_matches('.')),
        )
    }
}

impl fmt::Display for McpConnectionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "MCP server '{}' failed during {}: {}",
            self.server(),
            self.stage.human(),
            self.detail
        )
    }
}

impl fmt::Debug for McpConnectionFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpConnectionFailure")
            .field("server", &self.config.name)
            .field("stage", &self.stage)
            .field("reason", &self.reason)
            .field("detail", &self.detail)
            .field("hint", &self.config.hint)
            .finish()
    }
}

/// Internal failure before the definition and hint are attached.
#[derive(Debug)]
pub(super) struct ConnectFailure {
    stage: McpFailureStage,
    reason: McpFailureReason,
    pub(super) detail: String,
}

impl ConnectFailure {
    pub(super) fn spawn(reason: McpFailureReason, detail: impl Into<String>) -> Self {
        Self {
            stage: McpFailureStage::Spawn,
            reason,
            detail: detail.into(),
        }
    }

    pub(super) fn initialize(reason: McpFailureReason, detail: impl Into<String>) -> Self {
        Self {
            stage: McpFailureStage::Initialize,
            reason,
            detail: detail.into(),
        }
    }

    pub(super) fn protocol(reason: McpFailureReason, detail: impl Into<String>) -> Self {
        Self {
            stage: McpFailureStage::Protocol,
            reason,
            detail: detail.into(),
        }
    }

    pub(super) fn tool_list(reason: McpFailureReason, detail: impl Into<String>) -> Self {
        Self {
            stage: McpFailureStage::ToolList,
            reason,
            detail: detail.into(),
        }
    }

    pub(super) fn into_failure(self, config: &McpServerConfig) -> McpConnectionFailure {
        McpConnectionFailure {
            config: Box::new(config.clone()),
            stage: self.stage,
            reason: self.reason,
            detail: self.detail,
        }
    }
}
