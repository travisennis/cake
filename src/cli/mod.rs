//! CLI command runner interface and output/run-mode abstractions.
//!
//! This module defines:
//! - The [`CmdRunner`] trait for CLI commands.
//! - [`CliOutputSink`] for rendering responses.
//! - [`RunMode`] / [`SessionPersistencePlan`] for session lifecycle.
//! - [`session_factory::RunInputs`] and [`session_factory::RunSession`] for session construction.

mod bash;
mod cmd_runner;
pub mod context_identity;
mod debug;
mod diagnostic;
mod doctor;
mod gates;
mod generate_titles;
mod init;
mod mcp;
mod output;
mod persistence;
mod replay;
pub mod report;
pub mod request_reuse;
mod run_mode;
mod sandbox_grants;
mod schema;
pub mod serve;
mod session_discovery;
mod session_factory;
pub use session_factory::RunInputs;
pub use session_factory::RunSession;
mod sessions;
mod settings;
mod trust;
mod usage;

#[doc(inline)]
pub use bash::BashCommand;
pub use cmd_runner::{CmdRunner, CommandRunOptions};
pub use debug::{CompactionDiagnosticError, DebugCommand, SessionDiagnosticError};
pub use diagnostic::{
    CHECK_BLOBS_DIRECTORY, CHECK_BLOBS_ORPHANED_STORE, CHECK_BLOBS_REFERENCE_CORRUPT,
    CHECK_BLOBS_REFERENCE_MISSING, CHECK_BLOBS_SESSION, CHECK_BLOBS_TEMPORARY,
    CHECK_BLOBS_UNREFERENCED, CHECK_COMPACTION_INCOMPLETE_OPERATION, CHECK_COMPACTION_POLICY,
    CHECK_COMPACTION_PROJECTION, CHECK_COMPACTION_SESSION_HYDRATION, CHECK_COMPACTION_WINDOW,
    CHECK_CONFIG_CREDENTIAL, CHECK_CONFIG_HOOKS, CHECK_CONFIG_MODEL, CHECK_CONFIG_MODEL_CONFIGURED,
    CHECK_CONFIG_MODEL_MISSING, CHECK_CONFIG_PROJECT_TRUST, CHECK_CONFIG_SUBAGENTS,
    CHECK_GRANTS_NONE, CHECK_GRANTS_PATH, CHECK_GRANTS_PATH_OK, CHECK_GRANTS_POLICY,
    CHECK_GRANTS_SSH_AGENT, CHECK_MCP_CONFIG, CHECK_MCP_NOT_FOUND, CHECK_MCP_SERVER,
    CHECK_SESSION_CONFIG_UNAVAILABLE, CHECK_SESSION_INCOMPLETE_TASK, CHECK_SESSION_INPUT,
    CHECK_SESSION_INVOCATION_UNMATCHED, CHECK_SESSION_LIVENESS_UNKNOWN,
    CHECK_SESSION_LOGS_UNREADABLE, CHECK_SESSION_PARTIAL_TAIL, CHECK_SESSION_TELEMETRY_CORRUPT,
    CHECK_SESSION_TELEMETRY_MISSING, CHECK_SESSION_TELEMETRY_UNREADABLE,
    CHECK_SESSION_TRANSCRIPT_CORRUPT, CHECK_SESSION_TRANSCRIPT_UNREADABLE,
    CHECK_SESSIONS_DIRECTORY, CHECK_SESSIONS_DISCOVERY, CHECK_SESSIONS_TITLE_FAILED,
    CHECK_SETTINGS_GLOBAL, CHECK_SETTINGS_LOAD_FAILED, CHECK_SETTINGS_PROFILE,
    CHECK_SETTINGS_PROJECT, CHECK_SETTINGS_UNKNOWN_KEY, CHECK_SKILLS_DISCOVERY,
    CHECK_SKILLS_PROJECT_TRUST, CHECK_TOOLS_SELECTION, CHECK_USAGE_NO_READABLE_SESSIONS,
    DiagnosticCheck, DiagnosticDocument, DiagnosticFix, DiagnosticStatus, report_failure,
    settings_warnings,
};
pub use doctor::DoctorCommand;
pub use gates::GatesCommand;
pub use init::{InitCommand, InitError};
#[doc(inline)]
pub use mcp::McpCommand;
pub use output::{CliOutputSink, FinalText, TurnResult};
pub use persistence::execute_persistence_plan;
pub use replay::{ReplayCommand, ReplayError};
pub use schema::SchemaCommand;
pub use serve::ServeCommand;
pub use sessions::{SessionListError, SessionsCommand};
pub use trust::TrustCommand;
pub use usage::{UsageCommand, UsageError};

pub use run_mode::{RunMode, SessionPersistencePlan};
pub use sandbox_grants::{SandboxGrantError, prepare_user_skills_dir, prepare_writable_dirs};

/// A root agent-run option was supplied alongside a subcommand.
#[derive(Debug, thiserror::Error)]
#[error(
    "invalid usage: {options} cannot be used with subcommand '{command}'; these are agent-run options and require no subcommand"
)]
pub struct InvalidSubcommandOptions {
    command: &'static str,
    options: String,
}

impl InvalidSubcommandOptions {
    /// Build an input error with the rejected options in CLI order.
    pub(crate) fn new(command: &'static str, options: &[&'static str]) -> Self {
        Self {
            command,
            options: options.join(", "),
        }
    }
}

/// A CLI flag combination rejected before dispatch.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct CliUsageError {
    message: String,
}

impl CliUsageError {
    /// Build a usage error with the command-line guidance shown to the user.
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// One-run gate flag accepted by a command that loads settings without
/// accepting the project-trust flags.
#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct NoGateFlag {
    /// Explicitly bypass command-policy gates for this invocation
    #[arg(long)]
    pub no_gate: bool,
}

/// One-run gate and project-configuration flags accepted by a command tree.
///
/// These match the root agent-run flags. The flags propagate to the command's
/// own subcommands so each position the root accepted stays valid.
#[derive(Clone, Copy, Debug, Default, clap::Args)]
pub struct ProjectFlags {
    /// Explicitly bypass command-policy gates for this invocation
    #[arg(long, global = true)]
    pub no_gate: bool,
    /// Trust the current project `.cake/` snapshot for this invocation only
    ///
    /// Authority-bearing project configuration (sandbox grants, gates, hooks,
    /// toolbox tools, `system_prompt`, `skills.path`) requires an explicit trust
    /// record. This flag accepts the current snapshot without writing one. The
    /// equivalent environment variable is `CAKE_TRUST_PROJECT=1`.
    #[arg(long, global = true)]
    pub trust_project: bool,
    /// Ignore project `.cake/` configuration for this invocation
    ///
    /// Settings, hooks, toolbox tools, and the project system prompt are not
    /// read. Repository content such as `AGENTS.md` remains untrusted model
    /// input. The equivalent environment variable is `CAKE_PROJECT_CONFIG=off`.
    #[arg(long, global = true)]
    pub no_project_config: bool,
}

impl ProjectFlags {
    /// No flags set.
    pub const NONE: Self = Self {
        no_gate: false,
        trust_project: false,
        no_project_config: false,
    };

    /// Add a subcommand's flags to a root invocation's flags.
    pub const fn merge(&mut self, other: Self) {
        self.no_gate |= other.no_gate;
        self.trust_project |= other.trust_project;
        self.no_project_config |= other.no_project_config;
    }
}

/// Top-level CLI subcommands.
#[derive(Clone, Debug, clap::Subcommand)]
pub enum Commands {
    /// Inspect grouped local settings, model, sandbox, and project health
    Doctor(DoctorCommand),
    /// Debug and introspection commands
    Debug(DebugCommand),
    /// Session browsing commands
    Sessions(SessionsCommand),
    /// Report cached session token usage
    Usage(UsageCommand),
    /// Inspect and explain Bash command-safety decisions
    Bash(BashCommand),
    /// Inspect and validate configured policy gates
    Gates(GatesCommand),
    /// Create project scaffolding or the global settings file
    Init(InitCommand),
    /// Manage configured MCP server definitions
    Mcp(McpCommand),
    /// Replay an existing session transcript as stream-json events
    Replay(ReplayCommand),
    /// Print published protocol schemas and validate stream records
    Schema(SchemaCommand),
    /// Own one session and accept prompts over a newline-delimited JSON control channel
    Serve(ServeCommand),
    /// Review, inspect, and revoke project configuration trust
    Trust(TrustCommand),
}

impl CmdRunner for Commands {
    async fn run(
        &self,
        data_dir: &crate::config::DataDir,
        options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        self.dispatch(data_dir, options).await
    }
}

impl Commands {
    /// Return the command name used in user-facing validation errors.
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::Doctor(_) => "doctor",
            Self::Debug(_) => "debug",
            Self::Sessions(_) => "sessions",
            Self::Usage(_) => "usage",
            Self::Bash(_) => "bash",
            Self::Gates(_) => "gates",
            Self::Init(_) => "init",
            Self::Mcp(_) => "mcp",
            Self::Replay(_) => "replay",
            Self::Schema(_) => "schema",
            Self::Serve(_) => "serve",
            Self::Trust(_) => "trust",
        }
    }

    /// The project-configuration surface this command uses.
    pub(crate) const fn project_config_use(&self) -> crate::config::trust::ProjectConfigUse {
        use crate::config::trust::ProjectConfigUse;
        match self {
            Self::Doctor(_) | Self::Debug(_) | Self::Mcp(_) => ProjectConfigUse::Inspect,
            Self::Bash(_) | Self::Serve(_) => ProjectConfigUse::Enforce,
            Self::Gates(command) => command.project_config_use(),
            Self::Sessions(_)
            | Self::Usage(_)
            | Self::Init(_)
            | Self::Replay(_)
            | Self::Schema(_)
            | Self::Trust(_) => ProjectConfigUse::Unused,
        }
    }

    /// Whether the command refuses the one-run project-trust flags.
    pub(crate) const fn rejects_project_trust_flags(&self) -> bool {
        matches!(
            self,
            Self::Sessions(_)
                | Self::Usage(_)
                | Self::Init(_)
                | Self::Replay(_)
                | Self::Schema(_)
                | Self::Trust(_)
        )
    }

    /// The one-run gate and project-configuration flags the selected command accepts.
    pub(crate) const fn project_flags(&self) -> ProjectFlags {
        match self {
            Self::Doctor(command) => command.flags,
            Self::Debug(command) => command.flags,
            Self::Sessions(command) => command.project_flags(),
            Self::Bash(command) => command.flags,
            Self::Gates(command) => command.flags,
            Self::Mcp(command) => command.flags,
            Self::Serve(command) => command.flags,
            Self::Usage(_) | Self::Init(_) | Self::Replay(_) | Self::Schema(_) | Self::Trust(_) => {
                ProjectFlags::NONE
            },
        }
    }

    /// Whether the command honors a root `--no-gate` flag.
    pub(crate) const fn accepts_no_gate(&self) -> bool {
        match self {
            Self::Doctor(_)
            | Self::Debug(_)
            | Self::Bash(_)
            | Self::Gates(_)
            | Self::Mcp(_)
            | Self::Serve(_) => true,
            Self::Sessions(command) => command.accepts_no_gate(),
            Self::Usage(_) | Self::Init(_) | Self::Replay(_) | Self::Schema(_) | Self::Trust(_) => {
                false
            },
        }
    }

    /// Dispatch to the selected subcommand's [`CmdRunner`].
    ///
    /// Extracted so [`CmdRunner::run`] stays at baseline complexity as
    /// subcommands are added.
    async fn dispatch(
        &self,
        data_dir: &crate::config::DataDir,
        options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Doctor(command) => command.run(data_dir, options).await,
            Self::Debug(command) => command.run(data_dir, options).await,
            Self::Sessions(command) => command.run(data_dir, options).await,
            Self::Usage(command) => command.run(data_dir, options).await,
            Self::Bash(command) => command.run(data_dir, options).await,
            Self::Gates(command) => command.run(data_dir, options).await,
            Self::Init(command) => command.run(data_dir, options).await,
            Self::Mcp(command) => command.run(data_dir, options).await,
            Self::Replay(command) => command.run(data_dir, options).await,
            Self::Schema(command) => command.run(data_dir, options).await,
            Self::Serve(_) => anyhow::bail!("serve requires the agent run context"),
            Self::Trust(command) => command.run(data_dir, options).await,
        }
    }
}
