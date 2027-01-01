//! cake - AI coding assistant CLI

#![recursion_limit = "256"]

mod build_info;
mod cli;
mod clients;
mod concurrency;
mod config;
mod exit_code;
mod gates;
mod hooks;
mod logger;
mod program_status;
mod prompts;
mod session_telemetry;
mod supervisor;
mod text;
mod time_format;
mod types;

use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use futures::StreamExt;

use crate::cli::context_identity::{
    self, ContextDrift, ContextIdentityCheck, ContextIdentityInputs, ContextPreflightInputs,
};
use crate::cli::{
    CliOutputSink, CmdRunner, CommandRunOptions, Commands, FinalText, ProjectFlags, RunInputs,
    RunMode, SessionPersistencePlan, TurnResult, execute_persistence_plan, prepare_user_skills_dir,
};
use crate::clients::compaction::CompactionCancellation;
use crate::clients::mcp::{McpRuntime, McpRuntimeEntry};
use crate::clients::resolve_linked_worktree_dirs;
use crate::clients::tool_search_enabled;
use crate::clients::{
    Agent, AgentBlueprint, AgentBlueprintParts, PromptEnvironment, ResolvedCompaction,
    SandboxPolicy, SharedHookConfig, SubagentRuntime, ToolContext, resolve_gated_tool_context,
    resolve_sandbox_policy,
};
use crate::concurrency::MAX_CONCURRENT_AGENT_OPERATIONS;
use crate::config::ResolvedModelConfig;
use crate::config::settings::{
    CompactionSummaryInstructionsSource, LoadedSettings, SettingsOrigin,
};
use crate::config::trust::{
    HookFileSource, ProjectConfigMode, ProjectConfigSnapshot, ProjectConfigUse, ProjectManifest,
    ProjectPromptError, ProjectTrustReport, TrustState,
};
use crate::config::{
    AgentsFile, DataDir, DiagnosticLevel, HookSource, ModelConfig, ModelDefinition,
    ReasoningEffort, Session, SessionResumeConfig, SettingsLoader, SkillCatalog, discover_skills,
    discover_skills_with_paths, parse_skill_path_list, read_agents_files, user_skills_dir,
    worktree,
};
use crate::hooks::{HookContext, HookRunner, SessionEndReason, StopHookOutcome};
use crate::program_status::{BlockedKind, State};
use crate::prompts::resolve_system_prompt_source;
use crate::types::Timestamp;

use crate::session_telemetry::{
    ContextRebindTelemetry, PromptPrefixTelemetry, SessionTelemetryRecord, SessionTelemetryWriter,
};

use crate::types::{
    ContextIdentity, ConversationItem, CutOffError, ImagePart, LimitExceededError, Role,
    SessionRecord, SessionRunConfig, StreamRecord, TaskOutcome, prompt_prefix_hash,
};

use clap::{ArgGroup, Parser, ValueEnum};

use serde::Serialize;
#[cfg(unix)]
use tokio::signal::unix::Signal;
use tracing::info;

/// Output format for the response
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Plain text output
    #[default]
    Text,
    /// Stream newline-delimited task records as the response arrives
    StreamJson,
    /// Output a single JSON object with result metadata at completion
    Json,
}

/// AI coding assistant CLI
#[derive(Clone, Parser)]
#[command(author, version, about, long_about = None)]
#[command(after_help = "\
Examples:
  cake init --global
  cake \"summarize the uncommitted changes\"
  cake --output-format json \"summarize the failing build\" | jq -r '.result'
  cake --model zen --sandbox read-only \"explain src/main.rs\"
  cake sessions list --json | jq -r '.data.sessions[0].session_id'
  cake debug config --json | jq '.data.model'
  cake debug session 550e8400-e29b-41d4-a716-446655440000 --json | jq '.data.tasks'
  cake debug blobs --json | jq '.data.blobs.totals'
  cake debug models --json | jq -r '.data.models[].name'
  cake debug skills --json | jq -r '.data.skills[].name'
  cake debug grants --json | jq '.data.read_write[]'
  cake doctor --json | jq '.checks'
  cake debug tools --json | jq '.data.builtins[] | select(.status == \"filtered\")'
  cake serve --session new --stdio

`cake <COMMAND> --help` documents the diagnostic commands and their machine-readable output.")]
#[command(group(
    ArgGroup::new("session_mode")
        .args(["resume", "fork", "no_session"])
        .multiple(false)
))]
#[expect(
    clippy::struct_excessive_bools,
    reason = "command-line flags are inherently boolean"
)]
pub(crate) struct CodingAssistant {
    /// The prompt to send to the AI (use `-` to read from stdin)
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Sets the max tokens value
    #[arg(long)]
    pub max_tokens: Option<u32>,

    /// Output format for the response (text, json, or stream-json)
    #[arg(long, value_enum, default_value = "text")]
    pub output_format: OutputFormat,

    /// Exit nonzero when the run fails
    ///
    /// Only meaningful for `--output-format stream-json`, which reports a
    /// failed task in its final `task_complete` record and exits `0` by
    /// default. With this flag the exit code carries the failure class: `1`
    /// for an agent, tool, or limit failure, `2` for an authentication,
    /// rate-limit, or network failure, and `3` for an input error. A consumer
    /// that closes stdout early still exits `0`, and an interruption still
    /// exits `130`. Text and JSON output already exit nonzero on failure, so
    /// this flag changes nothing there.
    #[arg(long)]
    pub fail_on_error: bool,

    /// Constrain the final response to a JSON document valid against
    /// this JSON Schema file (draft 2020-12). Only the final response
    /// is constrained; tool use and intermediate output are unchanged.
    #[arg(long, value_name = "PATH")]
    pub output_schema: Option<String>,

    /// Resume a specific session by UUID.
    #[arg(long, value_name = "UUID")]
    pub resume: Option<String>,

    /// Resume a session without persisting this invocation
    ///
    /// Appends no session records, writes no telemetry, and does not run hooks;
    /// hooks can inject Developer context and have side effects outside the
    /// session. The session file, its blobs, and the original transcript are
    /// left untouched. Requires `--resume`. Tool execution is unchanged; pair
    /// with `--tool-choice none` for a generation-only call.
    #[arg(long)]
    pub read_only: bool,

    /// Reuse the session's last main-agent request exactly
    ///
    /// Sends the captured request body with the prompt appended as a new user
    /// message and preserves the captured tool choice. Requires `--resume`,
    /// does not accept `--tool-choice`, and implies `--read-only`. The request
    /// is sent once, plus one semantic continuation when the first response
    /// has no final assistant message and one schema-correction follow-up
    /// when a final message fails the output schema; a missing, stale, or
    /// incompatible capture is an error, and the caller owns any fallback. A
    /// returned tool call is an error, not an execution.
    #[arg(long)]
    pub reuse_last_request: bool,

    /// Fork a session: copy its history into a new session with a fresh ID.
    /// Use without a value to fork the latest session, or provide a UUID.
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "UUID")]
    pub fork: Option<String>,

    /// Accept a changed provider identity when resuming or forking.
    ///
    /// The stored session snapshot is not rewritten; this invocation only
    /// proceeds against the current configuration and records the override in
    /// telemetry. Start a new session for a permanent model change.
    #[arg(long)]
    pub allow_session_model_change: bool,

    /// Use the current directory when it differs from the resumed session's
    /// working directory
    ///
    /// A resumed session normally rebuilds project context and runs tools from
    /// the directory recorded at creation. This flag accepts the current
    /// directory for one run. The stored working directory is not rewritten;
    /// start a new session for a permanent move. Requires `--resume`.
    #[arg(long)]
    pub allow_session_cwd_change: bool,

    /// Fail instead of warn when a resumed session's rebuilt context differs
    ///
    /// AGENTS.md, skill, MCP, and system-prompt content changes warn by
    /// default. This flag makes them errors. Requires `--resume` and cannot be
    /// combined with `--reuse-last-request`, which preserves the captured
    /// context.
    #[arg(long)]
    pub strict_context_drift: bool,

    /// Rebuild the leading prompt from current sources instead of reusing the
    /// stored prefix
    ///
    /// A resume or fork reuses the stored System and stable Developer prompt
    /// bytes when the full context identity and provider identity match.
    /// This flag forces the normal rebuild for one invocation. Requires
    /// `--resume` or `--fork`.
    #[arg(long)]
    pub refresh_context: bool,

    /// Do not save the session to disk
    #[arg(long)]
    pub no_session: bool,

    /// Run in an isolated git worktree (optionally provide a name).
    ///
    /// When creating a worktree, a `.worktreeinclude` file in the project
    /// root can list glob patterns of files (e.g. `.env`, `secrets.json`) to
    /// copy into the new worktree automatically.
    #[arg(short, long, num_args = 0..=1, default_missing_value = "", value_name = "NAME")]
    pub worktree: Option<String>,

    /// Select a model by name from settings.toml
    #[arg(long)]
    pub model: Option<String>,

    /// Apply a named behavior profile from settings.toml
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    /// Override reasoning effort level (none, low, medium, high, xhigh, max)
    #[arg(long, value_name = "EFFORT")]
    pub reasoning_effort: Option<ReasoningEffort>,

    /// Override reasoning token budget
    #[arg(long, value_name = "TOKENS")]
    pub reasoning_budget: Option<u32>,

    /// Add a directory to the sandbox config (read-only access). Can be repeated.
    #[arg(long, value_name = "DIR")]
    pub add_dir: Vec<String>,

    /// Add a directory of user-defined toolbox tools. Can be repeated;
    /// appended after `CAKE_TOOLBOX` directories and before project-local
    /// `.cake/tools` discovery.
    #[arg(long, value_name = "DIR")]
    pub toolbox: Vec<PathBuf>,

    /// Load MCP server definitions from an `mcpServers` JSON file. Can be
    /// repeated; later files override servers with the same name.
    ///
    /// The default sources are `<config>/cake/mcp.json` and, for a trusted
    /// project, `.cake/mcp.json`. See `cake debug mcp`.
    #[arg(long, value_name = "PATH")]
    pub mcp_config: Vec<PathBuf>,

    /// Select the sandbox policy for model-generated shell commands
    /// (read-only, workspace-write, workspace-write-interactive,
    /// danger-full-access). Default: workspace-write.
    /// `workspace-write-interactive` adds the macOS capabilities that let a
    /// command launch and automate other applications. Takes precedence over
    /// `CAKE_SANDBOX`.
    #[arg(short, long, value_enum, value_name = "POLICY")]
    pub sandbox: Option<SandboxPolicy>,

    /// Only expose specific tools for this session (comma-separated list of
    /// registered names). Replaces `[tools].enabled` and profile selections.
    #[arg(long, value_name = "NAMES")]
    pub tools: Option<String>,

    /// Expose no tools for this session
    #[arg(long)]
    pub no_tools: bool,

    /// Set the provider's tool choice for this session
    ///
    /// `auto` lets the model decide, `none` forbids tool calls, and `required`
    /// forces one. The tool set is unchanged, so the request keeps its tool
    /// schemas. Ignored when the run exposes no tools.
    #[arg(long, value_enum, value_name = "MODE")]
    pub tool_choice: Option<crate::clients::ToolChoice>,

    /// Disable all skills for this session
    #[arg(long)]
    pub no_skills: bool,

    /// Only load specific skills (comma-separated list of skill names)
    #[arg(long, value_name = "NAMES")]
    pub skills: Option<String>,

    /// Path to a custom system prompt file (highest precedence)
    #[arg(long, value_name = "PATH")]
    pub system_prompt: Option<String>,

    /// Omit the runtime-context Developer message from the prompt
    ///
    /// The omitted message reports the working directory, effective sandbox
    /// policy, date, platform, architecture, shell, and terminal. Intended for
    /// tool-less or transcript-only subcalls; it is not a sandbox or security
    /// control.
    #[arg(long)]
    pub no_runtime_context: bool,

    /// Explicitly bypass command-policy gates for this invocation
    #[arg(long)]
    pub no_gate: bool,

    /// Trust the current project `.cake/` snapshot for this invocation only
    ///
    /// Authority-bearing project configuration (sandbox grants, gates, hooks,
    /// toolbox tools, `system_prompt`, `skills.path`) requires an explicit trust
    /// record. This flag accepts the current snapshot without writing one. The
    /// equivalent environment variable is `CAKE_TRUST_PROJECT=1`.
    #[arg(long)]
    pub trust_project: bool,

    /// Ignore project `.cake/` configuration for this invocation
    ///
    /// Settings, hooks, toolbox tools, and the project system prompt are not
    /// read. Repository content such as `AGENTS.md` remains untrusted model
    /// input. The equivalent environment variable is `CAKE_PROJECT_CONFIG=off`.
    #[arg(long)]
    pub no_project_config: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

struct RunContext {
    run_mode: RunMode,
    effective: Option<CodingAssistant>,
    invocation_dir: PathBuf,
    session_working_dir: Option<PathBuf>,
    stored_context_identity: Option<ContextIdentity>,
    project_config_mode: ProjectConfigMode,
}

struct PreparedRun {
    current_dir: PathBuf,
    additional_dirs: Vec<PathBuf>,
    toolbox_dirs: Vec<PathBuf>,
    mcp_config_paths: Vec<PathBuf>,
    force_eager_mcp_servers: HashSet<String>,
    _worktree: WorktreeGuard,
    content: String,
    output_schema: Option<Arc<crate::config::OutputSchema>>,
}

struct ReusePlan {
    session_id: uuid::Uuid,
    settings_dir: PathBuf,
    request: Vec<u8>,
    resolved: ResolvedModelConfig,
    model_config_name: String,
    output_schema: Option<Arc<crate::config::OutputSchema>>,
}

struct RunContent {
    content: String,
    output_schema: Option<Arc<crate::config::OutputSchema>>,
}

struct RunResources {
    loaded: LoadedSettings,
    trust: ProjectTrustReport,
    project_config_mode: ProjectConfigMode,
    project_hook_files: Vec<HookFileSource>,
    project_mcp_bytes: Option<Vec<u8>>,
    project_manifest: ProjectManifest,
    agents_files: Vec<AgentsFile>,
    skill_catalog: SkillCatalog,
    tool_context: Arc<ToolContext>,
    toolbox_tools: Vec<crate::config::toolbox::ToolboxTool>,
    mcp_servers: Vec<crate::clients::mcp::McpServer>,
    mcp_runtime: Option<Arc<McpRuntime>>,
    tools_enabled: Option<Vec<String>>,
}

struct McpPlannedServer {
    config: crate::config::mcp::McpServerConfig,
    deferred: bool,
}

struct McpStartup {
    servers: Vec<crate::clients::mcp::McpServer>,
    runtime: Option<Arc<McpRuntime>>,
    failed: Vec<crate::clients::mcp::McpConnectionFailure>,
}

impl CodingAssistant {
    /// Maximum size in bytes for stdin input before it is rejected.
    const MAX_STDIN_SIZE: u64 = 10 * 1024 * 1024;

    /// Maximum size in bytes for a compaction summary instructions file.
    const MAX_COMPACTION_SUMMARY_INSTRUCTIONS_BYTES: u64 =
        crate::clients::compaction::MAX_SUMMARY_PROMPT_BYTES as u64;

    /// Read content from stdin if available (non-terminal).
    ///
    /// If stdin is a pipe or redirected file, the user explicitly connected
    /// input to cake, so read until EOF and let Ctrl-C handle stuck producers.
    ///
    /// Returns an error if stdin content exceeds [`Self::MAX_STDIN_SIZE`] to
    /// prevent unbounded memory consumption on large inputs.
    fn read_stdin_content() -> anyhow::Result<Option<String>> {
        use std::io::{IsTerminal, Read};

        if std::io::stdin().is_terminal() {
            return Ok(None);
        }

        program_status::report(
            State::Blocked(BlockedKind::Question),
            Some("Waiting for prompt input on stdin"),
        );

        let mut stdin = std::io::stdin().take(Self::MAX_STDIN_SIZE + 1);
        let mut buf = String::new();
        stdin.read_to_string(&mut buf)?;

        if buf.len() as u64 > Self::MAX_STDIN_SIZE {
            anyhow::bail!(
                "stdin input exceeds the maximum allowed size ({} MB). \
                 Pipe the content to a file first and reference the file path instead.",
                Self::MAX_STDIN_SIZE / (1024 * 1024)
            );
        }

        program_status::report(State::Working, None);

        if buf.is_empty() {
            Ok(None)
        } else {
            Ok(Some(buf))
        }
    }

    /// Build the final content from the prompt and piped stdin.
    fn build_content(
        prompt: Option<&str>,
        stdin_content: Option<String>,
    ) -> anyhow::Result<String> {
        let stdin_content = stdin_content.filter(|s| !s.is_empty());

        match (prompt, stdin_content) {
            (Some("-"), None) => Err(anyhow::anyhow!("No input provided via stdin")),
            (Some("-") | None, Some(stdin)) => Ok(stdin),
            (Some(prompt), Some(stdin)) => {
                Ok(format!("User request:\n{prompt}\n\nStdin:\n{stdin}"))
            },
            (Some(prompt), None) => Ok(prompt.to_string()),
            (None, None) => Err(anyhow::anyhow!(
                "No input provided. Provide a prompt as an argument, use 'cake -' for stdin, or pipe input to cake."
            )),
        }
    }

    /// Resolve the configured `[[models]]` entry without CLI overrides.
    ///
    /// Provider identity is a property of the settings entry, so the snapshot
    /// and its comparison use this resolution. Per-invocation flags are applied
    /// afterward and never rewrite the stored identity.
    fn resolve_configured_model(
        &self,
        models: &HashMap<String, ModelDefinition>,
        default_model: Option<&str>,
    ) -> anyhow::Result<(ModelConfig, String)> {
        let model_name = match self.model.as_deref() {
            Some(name) => name,
            None => match default_model {
                Some(name) => name,
                None => {
                    anyhow::bail!(
                        "No model specified. cake needs a model configuration to run.\n\n\
                        Create the global settings file with 'cake init --global', or add a model \
                        to ~/.config/cake/settings.toml:\n\n\
                          default_model = \"zen\"\n\n\
                          [[models]]\n\
                          name = \"zen\"\n\
                          model = \"glm-5.1\"\n\
                          base_url = \"https://opencode.ai/zen/go/v1/\"\n\
                          api_key_env = \"OPENCODE_ZEN_API_TOKEN\"\n\n\
                        Then run 'cake <prompt>' or 'cake --model zen <prompt>'."
                    );
                },
            },
        };

        if let Err(e) = ModelDefinition::validate_name(model_name) {
            anyhow::bail!(
                "Invalid model name '{model_name}': {e}. Model names must contain only lowercase letters, numbers, and hyphens."
            );
        }

        let Some(def) = models.get(model_name) else {
            let available: Vec<_> = models.keys().cloned().collect();
            let available_str = if available.is_empty() {
                String::new()
            } else {
                format!(": {}", available.join(", "))
            };
            anyhow::bail!(
                "Unknown model '{model_name}'{available_str}. Use a model name from settings.toml, or set default_model and omit --model."
            );
        };
        Ok((def.to_model_config(), model_name.to_string()))
    }

    /// Read the run choices and origin directory stored with the session being
    /// resumed.
    ///
    /// The header is read before settings load so a stored profile can shape
    /// the ordinary precedence chain instead of being applied after it. The
    /// header UUID is checked here, before extension discovery or MCP startup,
    /// so a misnamed session cannot apply another session's choices.
    fn restored_resume_config(
        run_mode: &RunMode,
        data_dir: &DataDir,
    ) -> anyhow::Result<Option<SessionResumeConfig>> {
        match run_mode {
            RunMode::Resume { session_id, .. } => data_dir.load_session_resume_config(*session_id),
            RunMode::NewSession
            | RunMode::Ephemeral
            | RunMode::ForkLatest
            | RunMode::Fork { .. } => Ok(None),
        }
    }

    /// Apply stored run choices where this invocation did not set a flag.
    ///
    /// An explicit CLI flag always wins. Repeatable directory flags replace
    /// the stored list rather than unioning, so one invocation cannot inherit a
    /// grant it did not name.
    fn with_restored_resume_config(
        &self,
        restored: Option<&SessionResumeConfig>,
        invocation_dir: &Path,
        project_config_mode: ProjectConfigMode,
    ) -> anyhow::Result<Option<Self>> {
        let Some(restored) = restored else {
            return Ok(None);
        };
        let Some(config) = restored.run_config.as_ref() else {
            return Ok(None);
        };
        let mut effective = self.clone();
        effective.apply_restored_identity(config)?;
        effective.apply_restored_paths(config, invocation_dir, project_config_mode);
        effective.apply_restored_choices(config);
        Ok(Some(effective))
    }

    fn apply_restored_identity(&mut self, config: &SessionRunConfig) -> anyhow::Result<()> {
        if self.profile.is_none() {
            self.profile.clone_from(&config.profile);
        }
        if let Some(label) = config.sandbox.as_deref() {
            let policy = SandboxPolicy::from_str(label, true).map_err(|error| {
                anyhow::anyhow!("Session run config has invalid sandbox policy '{label}': {error}")
            })?;
            if self.sandbox.is_none() {
                self.sandbox = Some(policy);
            }
        }
        Ok(())
    }

    fn apply_restored_paths(
        &mut self,
        config: &SessionRunConfig,
        invocation_dir: &Path,
        project_config_mode: ProjectConfigMode,
    ) {
        if self.add_dir.is_empty() {
            self.add_dir = config
                .add_dirs
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
        }

        let mut origins = HashMap::new();
        let mut dropped = false;
        if self.toolbox.is_empty() {
            let (paths, untrusted) = restored_extension_paths(
                &config.toolbox_dirs,
                invocation_dir,
                project_config_mode,
                &mut origins,
            );
            self.toolbox = paths;
            dropped |= untrusted;
        }
        if self.mcp_config.is_empty() {
            let (paths, untrusted) = restored_extension_paths(
                &config.mcp_config,
                invocation_dir,
                project_config_mode,
                &mut origins,
            );
            self.mcp_config = paths;
            dropped |= untrusted;
        }
        if dropped {
            eprintln!(
                "warning: ignoring resumed toolbox or MCP paths under a project .cake directory that is not trusted or does not have a matching trust record; run `cake trust` there when it reports authority, or resume from that project with --trust-project"
            );
        }
    }

    fn apply_restored_choices(&mut self, config: &SessionRunConfig) {
        self.apply_restored_tool_selection(config);
        self.apply_restored_skill_selection(config);
        if self.system_prompt.is_none() {
            self.system_prompt.clone_from(&config.system_prompt);
        }
        if !self.no_runtime_context {
            self.no_runtime_context = config.no_runtime_context;
        }
    }

    fn apply_restored_tool_selection(&mut self, config: &SessionRunConfig) {
        if self.no_tools || self.tools.is_some() {
            return;
        }
        if config.no_tools {
            self.no_tools = true;
        } else {
            self.tools.clone_from(&config.tools);
        }
    }

    fn apply_restored_skill_selection(&mut self, config: &SessionRunConfig) {
        if self.no_skills || self.skills.is_some() {
            return;
        }
        if config.no_skills {
            self.no_skills = true;
        } else {
            self.skills.clone_from(&config.skills);
        }
    }

    /// Build the run choices to store with a newly created session.
    fn session_run_config(
        &self,
        prepared: &PreparedRun,
        resources: &RunResources,
        invocation_dir: &Path,
    ) -> SessionRunConfig {
        SessionRunConfig {
            profile: self.profile.clone(),
            sandbox: Some(resources.tool_context.sandbox_policy().label().to_string()),
            add_dirs: prepared.additional_dirs.clone(),
            toolbox_dirs: self
                .toolbox
                .iter()
                .map(|path| resolve_run_path(path, invocation_dir))
                .collect(),
            mcp_config: prepared.mcp_config_paths.clone(),
            tools: if self.no_tools {
                None
            } else {
                self.tools.clone()
            },
            no_tools: self.no_tools,
            skills: if self.no_skills {
                None
            } else {
                self.skills.clone()
            },
            no_skills: self.no_skills,
            system_prompt: self.system_prompt.as_deref().map(|path| {
                resolve_system_prompt_path(path, &prepared.current_dir)
                    .to_string_lossy()
                    .into_owned()
            }),
            no_runtime_context: self.no_runtime_context,
        }
    }

    /// Resolve the model for a session restore (--resume or --fork).
    ///
    /// Returns the configured resolution before CLI overrides and before any
    /// credential is read, so the caller can compare the stored provider
    /// identity first. Sessions persist both the provider model ID and the
    /// entry name; the name is the preferred identity because the ID alone is
    /// ambiguous when several entries share one ID.
    ///
    /// Policy:
    /// - Explicit `--model` naming a different stored entry errors, even when
    ///   both entries share one provider model ID.
    /// - Without `--model`, a stored entry name resolves deterministically.
    /// - Legacy sessions with only a model ID resolve it when it matches
    ///   exactly one entry and error with candidates when it is ambiguous.
    /// - With neither, fall back to default model resolution.
    fn resolve_model_selection(
        &self,
        models: &HashMap<String, ModelDefinition>,
        default_model: Option<&str>,
        session_model: Option<&str>,
        session_config: Option<&str>,
    ) -> anyhow::Result<(ModelConfig, String)> {
        if self.model.is_some() {
            self.resolve_explicit_session_model(
                models,
                default_model,
                session_model,
                session_config,
            )
        } else if let Some(stored_config) = session_config {
            Self::resolve_stored_config_model(models, stored_config)
        } else if let Some(model_id) = session_model {
            Self::resolve_legacy_session_model(models, model_id)
        } else {
            self.resolve_configured_model(models, default_model)
        }
    }

    /// Resolve a restore when `--model` names an entry explicitly.
    ///
    /// A stored entry name that differs from the requested one errors, even
    /// when both entries share one provider model ID: silently switching
    /// would flip the backend or reasoning effort mid-session.
    fn resolve_explicit_session_model(
        &self,
        models: &HashMap<String, ModelDefinition>,
        default_model: Option<&str>,
        session_model: Option<&str>,
        session_config: Option<&str>,
    ) -> anyhow::Result<(ModelConfig, String)> {
        let (config, config_name) = self.resolve_configured_model(models, default_model)?;
        if let Some(stored_config) = session_config
            && stored_config != config_name
        {
            anyhow::bail!(
                "Session model mismatch: session uses config '{stored_config}' but --model '{config_name}' was given. \
                 Use --model {stored_config} to continue with the session's model, or start a new session."
            );
        }
        if session_config.is_none()
            && let Some(stored_id) = session_model
            && stored_id != config.model
        {
            anyhow::bail!(
                "Session model mismatch: session uses '{stored_id}' but --model resolves to '{}'. \
                 Use --model {stored_id} to continue with the session's model, or start a new session.",
                config.model
            );
        }
        Ok((config, config_name))
    }

    /// Resolve a restore when the session names its `[[models]]` entry.
    ///
    /// Deterministic by construction: the name indexes one entry.
    fn resolve_stored_config_model(
        models: &HashMap<String, ModelDefinition>,
        stored_config: &str,
    ) -> anyhow::Result<(ModelConfig, String)> {
        let Some(def) = models.get(stored_config) else {
            anyhow::bail!(
                "Session model config '{stored_config}' is not configured in settings.toml. \
                 Add a [[models]] entry with name = \"{stored_config}\" to continue this session, \
                 or start a new session."
            );
        };
        Ok((def.to_model_config(), def.name.clone()))
    }

    /// Resolve a legacy restore carrying only a provider model ID.
    ///
    /// A unique ID resolves to its entry; a shared ID errors with the
    /// sorted candidate entry names instead of picking nondeterministically.
    fn resolve_legacy_session_model(
        models: &HashMap<String, ModelDefinition>,
        model_id: &str,
    ) -> anyhow::Result<(ModelConfig, String)> {
        let mut candidates: Vec<&ModelDefinition> = models
            .values()
            .filter(|def| def.model == model_id)
            .collect();
        candidates.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        match candidates.as_slice() {
            [] => {
                anyhow::bail!(
                    "Session model '{model_id}' is not configured in settings.toml. \
                     Add a [[models]] entry for '{model_id}' to continue this session, \
                     or start a new session."
                );
            },
            [only] => Ok((only.to_model_config(), only.name.clone())),
            _ => {
                let candidate_names = candidates
                    .iter()
                    .map(|def| def.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!(
                    "Session model '{model_id}' is ambiguous: matches {} model configs [{}]. \
                     Re-run with explicit --model <name> to continue this session, \
                     or start a new session.",
                    candidates.len(),
                    candidate_names
                );
            },
        }
    }

    /// Apply CLI overrides (`max_tokens`, `reasoning_effort`, `reasoning_budget`) to a
    /// configured model config.
    const fn apply_cli_overrides_to_config(&self, mut config: ModelConfig) -> ModelConfig {
        if let Some(max_tokens) = self.max_tokens {
            config.max_output_tokens = Some(max_tokens);
        }
        if let Some(effort) = self.reasoning_effort {
            config.reasoning_effort = Some(effort);
        }
        if let Some(budget) = self.reasoning_budget {
            config.reasoning_max_tokens = Some(budget);
        }
        config
    }

    /// Set up a worktree if `--worktree` was provided.
    fn setup_worktree(
        &self,
        original_dir: &std::path::Path,
    ) -> anyhow::Result<Option<worktree::Worktree>> {
        let Some(ref wt_name) = self.worktree else {
            return Ok(None);
        };

        let name = if wt_name.is_empty() {
            None
        } else {
            Some(wt_name.as_str())
        };

        let wt = worktree::create(original_dir, name)?;
        eprintln!("Working in worktree '{}' ({})", wt.name, wt.path.display());
        std::env::set_current_dir(&wt.path)
            .map_err(|e| anyhow::anyhow!("Failed to cd into worktree: {e}"))?;
        Ok(Some(wt))
    }

    /// Resolve `--add-dir` values against the startup directory.
    ///
    /// Returns absolute, canonical paths that remain valid even when the
    /// process cwd changes later (e.g., via `--worktree`).
    fn resolve_additional_dirs(&self, base_dir: &Path) -> Vec<PathBuf> {
        self.add_dir
            .iter()
            .filter_map(|dir| {
                let path = PathBuf::from(dir);
                let path_to_check = if path.is_absolute() {
                    path
                } else {
                    base_dir.join(&path)
                };
                if path_to_check.exists() && path_to_check.is_dir() {
                    Some(std::fs::canonicalize(&path_to_check).unwrap_or(path_to_check))
                } else {
                    tracing::warn!(
                        "--add-dir path '{dir}' does not exist or is not a directory, ignoring"
                    );
                    None
                }
            })
            .collect()
    }

    fn prepare_run(
        &self,
        project_config_mode: ProjectConfigMode,
        session_working_dir: Option<&Path>,
        content: RunContent,
    ) -> anyhow::Result<PreparedRun> {
        let original_dir = std::env::current_dir()?;
        let additional_dirs = self.resolve_additional_dirs(&original_dir);

        self.check_resume_worktree_rebind(session_working_dir)?;

        let worktree = self.setup_worktree(&original_dir)?;
        let invocation_dir = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {e}"))?;
        let current_dir = self.bind_session_working_dir(session_working_dir, &invocation_dir)?;
        let mut toolbox_dirs = crate::config::toolbox::toolbox_directories(
            std::env::var(crate::config::toolbox::TOOLBOX_ENV_VAR)
                .ok()
                .as_deref(),
            &self.toolbox,
            &crate::config::config_dir().join("cake").join("tools"),
            &original_dir,
            &current_dir,
        );
        if project_config_mode == ProjectConfigMode::Ignore {
            toolbox_dirs = crate::config::toolbox::filter_project_toolbox_dirs(
                toolbox_dirs,
                &[&original_dir, &current_dir],
            );
        }

        let mut mcp_config_paths: Vec<PathBuf> = self
            .mcp_config
            .iter()
            .map(|path| {
                if path.is_absolute() {
                    path.clone()
                } else {
                    original_dir.join(path)
                }
            })
            .collect();
        if project_config_mode == ProjectConfigMode::Ignore {
            mcp_config_paths = crate::config::mcp::filter_project_mcp_paths(
                mcp_config_paths,
                &[&original_dir, &current_dir],
            );
        }

        Ok(PreparedRun {
            current_dir,
            additional_dirs,
            toolbox_dirs,
            mcp_config_paths,
            force_eager_mcp_servers: HashSet::new(),
            _worktree: WorktreeGuard::new(worktree, original_dir),
            content: content.content,
            output_schema: content.output_schema,
        })
    }

    fn validate_run_content(&self, original_dir: &Path) -> anyhow::Result<RunContent> {
        let stdin_content = Self::read_stdin_content()?;
        let content = Self::build_content(self.prompt.as_deref(), stdin_content)?;
        let output_schema = self.load_output_schema(original_dir)?;
        Ok(RunContent {
            content,
            output_schema,
        })
    }

    /// One-run gate and project-configuration flags for this invocation.
    const fn project_flags(&self) -> ProjectFlags {
        let mut flags = ProjectFlags {
            no_gate: self.no_gate,
            trust_project: self.trust_project,
            no_project_config: self.no_project_config,
        };
        if let Some(command) = &self.command {
            flags.merge(command.project_flags());
        }
        flags
    }

    /// Resolve the project-configuration mode for this invocation.
    fn resolve_project_config_mode(
        &self,
        flags: ProjectFlags,
    ) -> Result<ProjectConfigMode, crate::config::trust::ProjectConfigModeError> {
        let surface = self
            .command
            .as_ref()
            .map_or(ProjectConfigUse::Enforce, Commands::project_config_use);
        ProjectConfigMode::resolve(surface, flags.trust_project, flags.no_project_config)
    }

    fn load_settings(
        &self,
        current_dir: &Path,
        mode: ProjectConfigMode,
    ) -> anyhow::Result<crate::config::settings::SettingsLoad> {
        Ok(SettingsLoader::load_with_project_config(
            current_dir,
            self.profile.as_deref(),
            self.no_gate,
            mode,
        )?)
    }

    /// Reject a worktree rebind before creating the worktree.
    fn check_resume_worktree_rebind(
        &self,
        session_working_dir: Option<&Path>,
    ) -> anyhow::Result<()> {
        if session_working_dir.is_some()
            && self.worktree.is_some()
            && !self.allow_session_cwd_change
        {
            anyhow::bail!(
                "Session working directory mismatch: --worktree changes the working directory. Pass --allow-session-cwd-change to resume in a worktree."
            );
        }
        Ok(())
    }

    /// Resolve the directory a resumed session reads project context from and
    /// runs tools in.
    ///
    /// A resume is bound to the session's recorded working directory unless
    /// the caller explicitly accepts a different directory for this run.
    fn bind_session_working_dir(
        &self,
        session_working_dir: Option<&Path>,
        invocation_dir: &Path,
    ) -> anyhow::Result<PathBuf> {
        let Some(session_dir) = session_working_dir else {
            return Ok(invocation_dir.to_path_buf());
        };
        if same_canonical_path(session_dir, invocation_dir) {
            return Ok(session_dir.to_path_buf());
        }
        if !self.allow_session_cwd_change {
            anyhow::bail!(
                "Session working directory mismatch: the session was created in '{}' but this run started in '{}'. Resume from the session's working directory or pass --allow-session-cwd-change to use the current directory for one run.",
                session_dir.display(),
                invocation_dir.display()
            );
        }
        eprintln!(
            "warning: using '{}' instead of the session's working directory '{}' for this run",
            invocation_dir.display(),
            session_dir.display()
        );
        Ok(invocation_dir.to_path_buf())
    }

    /// Prepare the invocation directory, preflight resumed context, and load
    /// every run resource.
    async fn prepare_run_context(
        &self,
        data_dir: &DataDir,
        project_config_mode: ProjectConfigMode,
        session_working_dir: Option<&Path>,
        run_mode: &RunMode,
        stored_context_identity: Option<&ContextIdentity>,
        content: RunContent,
    ) -> anyhow::Result<(PreparedRun, RunResources)> {
        let mut prepared = self.prepare_run(project_config_mode, session_working_dir, content)?;
        prepared.force_eager_mcp_servers = stored_context_identity
            .map(|identity| {
                identity
                    .mcp
                    .servers
                    .iter()
                    .map(|server| server.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut resources = self.load_run_context(
            &prepared.current_dir,
            data_dir,
            prepared.additional_dirs.clone(),
            project_config_mode,
        )?;
        self.check_context_drift_before_extensions(
            run_mode,
            stored_context_identity,
            &prepared,
            &resources,
        )?;
        self.load_run_extensions(&prepared, &mut resources).await?;
        Ok((prepared, resources))
    }

    /// Load resources that do not start toolbox or MCP processes.
    fn load_run_context(
        &self,
        current_dir: &Path,
        data_dir: &DataDir,
        additional_dirs: Vec<PathBuf>,
        project_config_mode: ProjectConfigMode,
    ) -> anyhow::Result<RunResources> {
        let load = self.load_settings(current_dir, project_config_mode)?;
        let loaded = load.settings;
        let trust = load.trust;
        let project_hook_files = load.hook_files;
        let project_mcp_bytes = load.mcp_config_bytes;
        let project_manifest = load.project_manifest;
        loaded.print_warnings();
        let agents_files = read_agents_files(current_dir);

        let skill_config = SettingsLoader::resolve_skill_config(
            self.no_skills,
            self.skills.as_deref(),
            &loaded.skills,
        );

        let tools_enabled = SettingsLoader::resolve_tools_config(
            self.no_tools,
            self.tools.as_deref(),
            loaded.tools_enabled.as_deref(),
        );

        let configured_skill_dirs = loaded
            .skills
            .path
            .as_deref()
            .map(parse_skill_path_list)
            .unwrap_or_default();
        let mut skill_catalog = if configured_skill_dirs.is_empty() {
            discover_skills(current_dir)
        } else {
            discover_skills_with_paths(current_dir, &configured_skill_dirs)
        };
        skill_catalog = skill_config.apply(skill_catalog);

        let skill_base_dirs: Vec<PathBuf> = skill_catalog
            .skills
            .iter()
            .map(|s| s.base_directory.clone())
            .collect();

        let sandbox_policy = resolve_sandbox_policy(self.sandbox);
        let settings_dirs = Self::writable_dirs(&loaded, sandbox_policy)?;
        let additional_dirs = Self::read_only_dirs(
            additional_dirs,
            Self::valid_sandbox_read_only_dirs(&loaded),
            data_dir,
            &crate::config::config_dir().join("cake"),
        );
        let tool_context = ToolContext::new(
            current_dir.to_path_buf(),
            &additional_dirs,
            &skill_base_dirs,
            &settings_dirs,
            sandbox_policy,
        )
        .with_limits(loaded.limits.tool_limits);

        let linked_dirs = resolve_linked_worktree_dirs(current_dir);
        if linked_dirs.is_empty() && current_dir.join(".git").is_file() {
            eprintln!(
                "warning: workspace is a linked git worktree but the worktree gitdir \
                 could not be resolved. Git commands (status, add, commit) may fail \
                 under the sandbox. See the cake log file for details."
            );
        }

        Self::log_skill_diagnostics(&skill_catalog);

        Ok(RunResources {
            loaded,
            trust,
            project_config_mode,
            project_hook_files,
            project_mcp_bytes,
            project_manifest,
            agents_files,
            skill_catalog,
            tool_context: Arc::new(tool_context),
            toolbox_tools: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_runtime: None,
            tools_enabled,
        })
    }

    /// Start toolbox and MCP resources after the resumed context preflight.
    async fn load_run_extensions(
        &self,
        prepared: &PreparedRun,
        resources: &mut RunResources,
    ) -> anyhow::Result<()> {
        if resources.tool_context.sandbox_policy() == SandboxPolicy::ReadOnly {
            if !prepared.mcp_config_paths.is_empty() {
                eprintln!("note: MCP servers are not started under the read-only sandbox policy");
            }
            return Ok(());
        }
        let toolbox = crate::config::toolbox::load_toolbox_tools(&prepared.toolbox_dirs);
        let mcp = Self::start_mcp_servers(
            &prepared.current_dir,
            &prepared.mcp_config_paths,
            &resources.trust,
            resources.project_config_mode,
            resources.project_mcp_bytes.as_deref(),
            resources.tools_enabled.as_deref(),
            &prepared.force_eager_mcp_servers,
        );
        let (toolbox_tools, mcp_result) = tokio::join!(toolbox, mcp);
        let McpStartup {
            servers,
            runtime,
            failed,
        } = mcp_result?;
        resources.toolbox_tools = toolbox_tools;
        resources.mcp_servers = servers;
        resources.mcp_runtime = runtime;
        for failure in &failed {
            eprintln!(
                "warning: skipping MCP server '{}': {}",
                failure.server(),
                failure.detail_with_hint()
            );
        }
        Ok(())
    }

    /// Discover configured MCP servers and connect the ones needed before the
    /// first request. Deferred servers that the model reaches through
    /// `ToolSearch` are returned unstarted and connect on demand.
    ///
    /// A broken eager server is skipped with a warning; it never stops the run.
    async fn start_mcp_servers(
        current_dir: &Path,
        mcp_config_paths: &[PathBuf],
        trust: &ProjectTrustReport,
        project_config_mode: ProjectConfigMode,
        project_mcp_bytes: Option<&[u8]>,
        enabled_tools: Option<&[String]>,
        force_eager: &HashSet<String>,
    ) -> anyhow::Result<McpStartup> {
        let discovery = crate::config::mcp::discover_mcp_servers(
            mcp_config_paths,
            current_dir,
            &crate::config::config_dir(),
            current_dir,
            trust,
            project_config_mode,
            project_mcp_bytes,
        )?;
        for warning in &discovery.warnings {
            eprintln!("warning: {warning}");
        }
        let planned = Self::partition_mcp_servers(
            discovery.servers,
            tool_search_enabled(enabled_tools),
            enabled_tools.is_none_or(|names| {
                names
                    .iter()
                    .any(|name| name.starts_with(crate::config::mcp::MCP_TOOL_PREFIX))
            }),
            force_eager,
        );
        let connections = futures::stream::iter(
            planned
                .iter()
                .enumerate()
                .filter(|(_, server)| !server.deferred)
                .map(|(index, plan)| {
                    let config = plan.config.clone();
                    async move {
                        (
                            index,
                            crate::clients::mcp::connect_server(&config, current_dir).await,
                        )
                    }
                }),
        )
        .buffered(MAX_CONCURRENT_AGENT_OPERATIONS)
        .collect::<Vec<_>>()
        .await;
        let mut eager_results = vec![None; planned.len()];
        for (index, result) in connections {
            eager_results[index] = Some(result);
        }
        let mut failed = Vec::new();
        let mut entries = Vec::with_capacity(planned.len());
        for (plan, result) in planned.into_iter().zip(eager_results) {
            if plan.deferred {
                entries.push(McpRuntimeEntry::deferred(plan.config));
                continue;
            }
            let Some(result) = result else {
                continue;
            };
            match result {
                Ok(server) => entries.push(McpRuntimeEntry::connected(plan.config, server)),
                Err(failure) => {
                    failed.push(failure.clone());
                    entries.push(McpRuntimeEntry::failed(plan.config, failure));
                },
            }
        }
        if entries.is_empty() {
            return Ok(McpStartup {
                servers: Vec::new(),
                runtime: None,
                failed,
            });
        }
        let runtime = McpRuntime::new(current_dir.to_path_buf(), entries, enabled_tools);
        let servers = runtime.connected_servers();
        Ok(McpStartup {
            servers,
            runtime: Some(Arc::new(runtime)),
            failed,
        })
    }

    fn partition_mcp_servers(
        servers: Vec<crate::config::mcp::McpServerConfig>,
        tool_search: bool,
        mcp_selected: bool,
        force_eager: &HashSet<String>,
    ) -> Vec<McpPlannedServer> {
        let mut planned = Vec::new();
        for config in servers {
            if config.exposure == crate::config::mcp::McpExposure::Hidden {
                continue;
            }
            if config.exposure == crate::config::mcp::McpExposure::Deferred {
                if !mcp_selected {
                    continue;
                }
                let deferred = tool_search && !force_eager.contains(&config.name);
                planned.push(McpPlannedServer { config, deferred });
            } else {
                planned.push(McpPlannedServer {
                    config,
                    deferred: false,
                });
            }
        }
        planned
    }

    /// Resolve `[sandbox].read_only` paths for read-only sandbox access.
    ///
    /// Unlike writable grants, entries may be individual executable files
    /// (e.g. `~/.local/bin/claude`) as well as directories. Nonexistent paths
    /// are ignored with a file-only log warning.
    fn valid_sandbox_read_only_dirs(loaded: &LoadedSettings) -> Vec<PathBuf> {
        loaded
            .sandbox
            .read_only
            .iter()
            .map(PathBuf::from)
            .filter(|p| {
                if p.exists() {
                    true
                } else {
                    tracing::warn!(
                        "settings.toml [sandbox].read_only path '{}' does not exist, ignoring",
                        p.display()
                    );
                    false
                }
            })
            .collect()
    }

    /// Build the writable path grant list for a run.
    ///
    /// Configured `directories` and `[sandbox].writable` targets are provisioned
    /// first. The user skill root is a built-in writable default for writable
    /// policies and a read-only grant under `read-only`; it is granted even
    /// when `--no-skills` disables discovery.
    fn writable_dirs(
        loaded: &LoadedSettings,
        sandbox_policy: SandboxPolicy,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let mut dirs = crate::cli::prepare_writable_dirs(
            &loaded.directories,
            &loaded.sandbox.writable,
            sandbox_policy,
        )?;
        if let Some(user_skills) = user_skills_dir()
            && let Some(dir) = prepare_user_skills_dir(&user_skills, sandbox_policy)
        {
            dirs.push(dir);
        }
        Ok(dirs)
    }

    /// Build the read-only path grant list for a run.
    ///
    /// `--add-dir` entries and `[sandbox].read_only` settings grants join
    /// Cake's own config directory and state roots (session files, telemetry,
    /// and logs) so the configuration and debugging skills can read their
    /// inputs without a manual grant. The list feeds both the OS sandbox and
    /// the in-process Read/ReadImage/Edit/Write path checks. See
    /// [`DataDir::sandbox_read_dirs`] as well.
    fn read_only_dirs(
        additional_dirs: Vec<PathBuf>,
        settings_read_only: Vec<PathBuf>,
        data_dir: &DataDir,
        config_dir: &Path,
    ) -> Vec<PathBuf> {
        let mut dirs = additional_dirs;
        dirs.extend(settings_read_only);
        dirs.extend(data_dir.sandbox_read_dirs());
        dirs.push(config_dir.to_path_buf());
        dirs
    }

    fn log_skill_diagnostics(skill_catalog: &SkillCatalog) {
        for diagnostic in &skill_catalog.diagnostics {
            match diagnostic.level {
                DiagnosticLevel::Warning => {
                    if diagnostic.file.as_os_str().is_empty() {
                        tracing::warn!("{}", diagnostic.message);
                    } else {
                        tracing::warn!(
                            "Skill diagnostic ({}): {}",
                            diagnostic.file.display(),
                            diagnostic.message
                        );
                    }
                },
                DiagnosticLevel::Error => {
                    if diagnostic.file.as_os_str().is_empty() {
                        tracing::error!("{}", diagnostic.message);
                    } else {
                        tracing::error!(
                            "Skill diagnostic ({}): {}",
                            diagnostic.file.display(),
                            diagnostic.message
                        );
                    }
                },
            }
        }

        if !skill_catalog.skills.is_empty() {
            tracing::info!(
                "Discovered {} skill(s): {}",
                skill_catalog.skills.len(),
                skill_catalog
                    .skills
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    fn unavailable_tool_names(requested: Option<&[String]>, available: &[String]) -> Vec<String> {
        let Some(requested) = requested else {
            return Vec::new();
        };
        let mut seen = HashSet::with_capacity(requested.len());
        requested
            .iter()
            .filter(|name| {
                !available
                    .iter()
                    .any(|available_name| available_name == *name)
            })
            .filter(|name| seen.insert(name.as_str()))
            .cloned()
            .collect()
    }

    fn warn_unavailable_tools(requested: Option<&[String]>, available: &[String]) {
        for name in Self::unavailable_tool_names(requested, available) {
            eprintln!("warning: configured tool '{name}' is not available in this session");
        }
    }

    /// Apply the automatic compaction policy to an agent.
    ///
    /// Default-enabled creation runs only for persisted sessions whose model
    /// declares a context window and whose summary backend validates; other
    /// default cases stay restoration-only. An explicit `enabled = true`
    /// keeps the fail-before-start errors. A disabled policy resolves no
    /// summarizer credentials, so a configured summarizer model stays inert
    /// until compaction is enabled. An enabled policy resolves the separate
    /// summarizer configuration once and validates that backend before the
    /// run starts.
    fn resolve_compaction_environment(
        loaded: &LoadedSettings,
        conversation: &ResolvedModelConfig,
        persisted: bool,
        project_manifest: &ProjectManifest,
    ) -> anyhow::Result<ResolvedCompaction> {
        let mut policy = loaded.compaction;
        let summarizer =
            Self::resolve_active_compaction(loaded, conversation, persisted, &mut policy)?;
        let summary_instructions = if policy.enabled {
            Self::load_compaction_summary_instructions(loaded, project_manifest)?
        } else {
            None
        };
        Ok(ResolvedCompaction {
            policy,
            summarizer,
            summary_instructions,
        })
    }

    const fn compaction_policy_applies(
        loaded: &LoadedSettings,
        conversation: &ResolvedModelConfig,
        persisted: bool,
    ) -> bool {
        loaded.compaction.enabled
            && (loaded.compaction_enabled_explicit
                || (persisted && conversation.model_config.context_window.is_some()))
    }

    fn resolve_active_compaction(
        loaded: &LoadedSettings,
        conversation: &ResolvedModelConfig,
        persisted: bool,
        policy: &mut crate::config::settings::CompactionPolicy,
    ) -> anyhow::Result<Option<ResolvedModelConfig>> {
        if !Self::compaction_policy_applies(loaded, conversation, persisted) {
            policy.enabled = false;
            return Ok(None);
        }
        let explicit = loaded.compaction_enabled_explicit;
        let summarizer = match loaded.resolve_compaction_summarizer(conversation) {
            Ok(summarizer) => summarizer,
            Err(_) if !explicit => {
                policy.enabled = false;
                return Ok(None);
            },
            Err(error) => return Err(error),
        };
        if !explicit && !Self::summary_backend_valid(conversation, summarizer.as_ref()) {
            policy.enabled = false;
            return Ok(None);
        }
        Ok(summarizer)
    }

    fn summary_backend_valid(
        conversation: &ResolvedModelConfig,
        summarizer: Option<&ResolvedModelConfig>,
    ) -> bool {
        crate::clients::compaction::validate_summary_backend(summarizer.unwrap_or(conversation))
            .is_ok()
    }

    fn load_compaction_summary_instructions(
        loaded: &LoadedSettings,
        project_manifest: &ProjectManifest,
    ) -> anyhow::Result<Option<String>> {
        let Some(configured) = loaded.compaction_summary_instructions_file.as_deref() else {
            return Ok(None);
        };
        let source = loaded
            .compaction_summary_instructions_source
            .as_ref()
            .ok_or_else(|| {
                anyhow::Error::new(ProjectPromptError::Invalid {
                    message: format!(
                        "compaction summary_instructions_file '{configured}' has no recorded settings origin"
                    ),
                })
            })?;
        Self::ensure_compaction_summary_instructions_path(configured, source)?;
        let (path, bytes) = match source.origin {
            SettingsOrigin::Global => {
                Self::load_global_compaction_summary_instructions(configured, source)?
            },
            SettingsOrigin::Project => Self::load_project_compaction_summary_instructions(
                configured,
                source,
                project_manifest,
            )?,
        };
        decode_compaction_summary_instructions(configured, &path, source.origin, bytes).map(Some)
    }

    fn ensure_compaction_summary_instructions_path(
        configured: &str,
        source: &CompactionSummaryInstructionsSource,
    ) -> anyhow::Result<()> {
        if !configured.trim().is_empty() {
            return Ok(());
        }
        let message = "compaction summary_instructions_file must not be empty".to_string();
        Err(if source.origin == SettingsOrigin::Project {
            anyhow::Error::new(ProjectPromptError::Invalid { message })
        } else {
            anyhow::anyhow!(message)
        })
    }

    fn load_global_compaction_summary_instructions(
        configured: &str,
        source: &CompactionSummaryInstructionsSource,
    ) -> anyhow::Result<(PathBuf, Vec<u8>)> {
        let Some(base) = source.base_dir() else {
            anyhow::bail!(
                "compaction summary_instructions_file '{configured}' cannot be resolved because its settings file {} has no parent directory",
                source.settings_path.display()
            );
        };
        let path = resolve_run_path(Path::new(configured), base);
        let bytes = Self::read_user_prompt_file(&path)?;
        Ok((path, bytes))
    }

    fn load_project_compaction_summary_instructions(
        configured: &str,
        source: &CompactionSummaryInstructionsSource,
        project_manifest: &ProjectManifest,
    ) -> Result<(PathBuf, Vec<u8>), ProjectPromptError> {
        let resolved = resolve_project_prompt_path(configured, source)?;
        let bytes = project_manifest
            .read_reviewed_file(
                &resolved.project_root,
                &resolved.manifest_path,
                Self::MAX_COMPACTION_SUMMARY_INSTRUCTIONS_BYTES,
            )
            .map_err(|source| ProjectPromptError::Read {
                configured: configured.to_string(),
                path: resolved.path.clone(),
                source,
            })?;
        Ok((resolved.path, bytes))
    }

    fn read_user_prompt_file(path: &Path) -> anyhow::Result<Vec<u8>> {
        let max_bytes = Self::MAX_COMPACTION_SUMMARY_INSTRUCTIONS_BYTES;
        let metadata = std::fs::metadata(path).map_err(|error| {
            anyhow::anyhow!(
                "Failed to read compaction summary instructions file at {}: {error}",
                path.display()
            )
        })?;
        Self::ensure_prompt_file_metadata(path, &metadata, max_bytes)?;
        let file = std::fs::File::open(path).map_err(|error| {
            anyhow::anyhow!(
                "Failed to read compaction summary instructions file at {}: {error}",
                path.display()
            )
        })?;
        let metadata = file.metadata().map_err(|error| {
            anyhow::anyhow!(
                "Failed to inspect compaction summary instructions file at {}: {error}",
                path.display()
            )
        })?;
        Self::ensure_prompt_file_metadata(path, &metadata, max_bytes)?;
        let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to read compaction summary instructions file at {}: {error}",
                    path.display()
                )
            })?;
        anyhow::ensure!(
            bytes.len() as u64 <= max_bytes,
            "compaction summary instructions file at {} is {} bytes, exceeding the {max_bytes}-byte limit",
            path.display(),
            bytes.len()
        );
        Ok(bytes)
    }

    fn ensure_prompt_file_metadata(
        path: &Path,
        metadata: &std::fs::Metadata,
        max_bytes: u64,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            metadata.is_file(),
            "compaction summary instructions file at {} is not a regular file",
            path.display()
        );
        anyhow::ensure!(
            metadata.len() <= max_bytes,
            "compaction summary instructions file at {} is {} bytes, exceeding the {max_bytes}-byte limit",
            path.display(),
            metadata.len()
        );
        Ok(())
    }

    fn attach_persistence(
        mut client: Agent,
        data_dir: &DataDir,
        session: &Session,
        plan: Option<SessionPersistencePlan>,
    ) -> anyhow::Result<(Agent, Option<crate::config::SessionWriter>)> {
        let Some((file, state)) =
            execute_persistence_plan(plan, data_dir, session, client.tool_names())?
        else {
            return Ok((client, None));
        };

        let writer = crate::config::SessionWriter::new(
            file,
            Arc::new(data_dir.session_blob_store(session.id)),
            state,
        );
        let writer_for_callback = writer.clone();
        let writer_for_health = writer.clone();
        client = client
            .with_persist_callback(move |record| writer_for_callback.append_record(record))
            .with_health_callback(move || writer_for_health.ensure_healthy());
        Ok((client, Some(writer)))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "telemetry setup threads session identity, mode, and override state through one call"
    )]
    fn attach_session_telemetry(
        client: &mut Agent,
        data_dir: &DataDir,
        session: &Session,
        run_mode: &RunMode,
        output_format: OutputFormat,
        project_trust: &ProjectTrustReport,
        effective_provider_identity: Option<&crate::types::ProviderIdentity>,
        session_model_change_override: bool,
        context_rebind: Option<crate::session_telemetry::ContextRebindTelemetry>,
        prompt_prefix: Option<PromptPrefixTelemetry>,
    ) {
        if !run_mode.persists_session() {
            return;
        }
        client.clear_session_telemetry();

        let path = data_dir.session_telemetry_path(session.id);
        let mut writer = match SessionTelemetryWriter::open(&path) {
            Ok(writer) => writer,
            Err(error) => {
                tracing::warn!(
                    target: "cake",
                    "Disabling session telemetry; failed to open {}: {error}",
                    path.display()
                );
                return;
            },
        };

        let invocation_id = uuid::Uuid::new_v4();
        let settings =
            client.session_telemetry_settings(output_format, session.model_config.clone());
        let project_trust = crate::session_telemetry::ProjectTrustTelemetry {
            mode: project_trust.telemetry_mode(),
            project_key: (!matches!(
                project_trust.state,
                crate::config::trust::TrustState::NotRequired
            ))
            .then(|| project_trust.project_key.clone()),
            authority_files: project_trust.authority_file_count(),
        };
        let record = SessionTelemetryRecord::TelemetryInit {
            session_id: session.id.to_string(),
            invocation_id: invocation_id.to_string(),
            timestamp: Timestamp::now(),
            mode: run_mode.telemetry_mode(),
            model: client.model_name().to_string(),
            api_type: settings.api_type,
            output_format,
            tools: client.tool_names(),
            settings,
            build_commit: crate::build_info::commit(),
            build_dirty: crate::build_info::dirty(),
            project_trust: Some(project_trust),
            provider_identity: effective_provider_identity
                .map(crate::session_telemetry::ProviderIdentityTelemetry::from)
                .map(Box::new),
            session_model_change_override,
            context_rebind: context_rebind.map(Box::new),
            prompt_prefix,
        };

        if let Err(error) = writer.append(&record) {
            tracing::warn!(
                target: "cake",
                "Disabling session telemetry; failed to write init record to {}: {error}",
                path.display()
            );
            return;
        }

        client.set_session_telemetry(writer, invocation_id);
    }

    /// Build the sole owner of hook-event emission.
    ///
    /// The returned closure fans each hook record out to session persistence
    /// (when a writer exists) and, for stream-json runs, to stdout. Because it
    /// is the only emission path, `HookContext` carries no separate writer and
    /// there is no sink-versus-writer precedence to reason about.
    fn hook_event_sink(
        session_writer: Option<crate::config::SessionWriter>,
        output_format: OutputFormat,
    ) -> Option<Arc<dyn Fn(StreamRecord) -> anyhow::Result<()> + Send + Sync>> {
        if session_writer.is_none() && output_format != OutputFormat::StreamJson {
            return None;
        }

        Some(Arc::new(move |record| {
            if let Some(writer) = &session_writer {
                let session_record = SessionRecord::from(record.clone());
                if let Err(error) = writer.append_record(&session_record) {
                    tracing::warn!(
                        target: "cake::hooks",
                        error = %error,
                        "Failed to append hook transcript record"
                    );
                }
            }

            if output_format == OutputFormat::StreamJson {
                match serde_json::to_string(&record) {
                    Ok(json) => CliOutputSink::write_stream_record(&json)?,
                    Err(error) => tracing::warn!("Stream serialization failed: {error}"),
                }
            }
            Ok(())
        }))
    }

    /// Reject options that belong only to the root agent run when a
    /// subcommand is selected. Model, profile, and output format are omitted
    /// because command runners receive those through `CommandRunOptions`.
    fn validate_subcommand_options(&self) -> anyhow::Result<()> {
        let Some(command) = self.command.as_ref() else {
            return Ok(());
        };
        let rejects_project_trust = command.rejects_project_trust_flags();

        let invalid = [
            (self.prompt.is_some(), "prompt"),
            (self.fail_on_error, "--fail-on-error"),
            (self.max_tokens.is_some(), "--max-tokens"),
            (self.output_schema.is_some(), "--output-schema"),
            (self.resume.is_some(), "--resume"),
            (self.read_only, "--read-only"),
            (self.reuse_last_request, "--reuse-last-request"),
            (self.fork.is_some(), "--fork"),
            (
                self.allow_session_model_change,
                "--allow-session-model-change",
            ),
            (self.allow_session_cwd_change, "--allow-session-cwd-change"),
            (self.strict_context_drift, "--strict-context-drift"),
            (self.refresh_context, "--refresh-context"),
            (self.no_session, "--no-session"),
            (self.worktree.is_some(), "--worktree"),
            (self.reasoning_effort.is_some(), "--reasoning-effort"),
            (self.reasoning_budget.is_some(), "--reasoning-budget"),
            (!self.add_dir.is_empty(), "--add-dir"),
            (!self.toolbox.is_empty(), "--toolbox"),
            (!self.mcp_config.is_empty(), "--mcp-config"),
            (self.sandbox.is_some(), "--sandbox"),
            (self.no_tools, "--no-tools"),
            (self.tool_choice.is_some(), "--tool-choice"),
            (self.tools.is_some(), "--tools"),
            (self.no_skills, "--no-skills"),
            (self.skills.is_some(), "--skills"),
            (self.system_prompt.is_some(), "--system-prompt"),
            (self.no_runtime_context, "--no-runtime-context"),
            (self.no_gate && !command.accepts_no_gate(), "--no-gate"),
            (
                self.trust_project && rejects_project_trust,
                "--trust-project",
            ),
            (
                self.no_project_config && rejects_project_trust,
                "--no-project-config",
            ),
        ]
        .into_iter()
        .filter_map(|(present, option)| present.then_some(option))
        .collect::<Vec<_>>();

        if invalid.is_empty() {
            return Ok(());
        }

        Err(crate::cli::InvalidSubcommandOptions::new(command.name(), &invalid).into())
    }

    const fn output_sink(&self) -> CliOutputSink {
        CliOutputSink::new(self.output_format, self.fail_on_error)
    }

    /// Load and compile the `--output-schema` file, if given.
    ///
    /// Runs before any run state is created (worktrees, sessions, task
    /// records) so bad input fails fast with exit code 3 and no `task_start`
    /// is emitted. The path resolves against the startup directory.
    fn load_output_schema(
        &self,
        base_dir: &Path,
    ) -> anyhow::Result<Option<Arc<crate::config::OutputSchema>>> {
        match self.output_schema.as_deref() {
            Some(path) => {
                let resolved = base_dir.join(path);
                Ok(Some(Arc::new(crate::config::OutputSchema::load(
                    &resolved,
                )?)))
            },
            None => Ok(None),
        }
    }

    async fn run_agent_turns(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        output: CliOutputSink,
        content: &str,
        follow_ups_allowed: bool,
    ) -> anyhow::Result<TurnResult> {
        Self::run_agent_turns_with_images(
            client,
            hook_runner,
            output,
            content,
            Vec::new(),
            follow_ups_allowed,
        )
        .await
    }

    async fn run_agent_turns_with_images(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        output: CliOutputSink,
        content: &str,
        images: Vec<ImagePart>,
        follow_ups_allowed: bool,
    ) -> anyhow::Result<TurnResult> {
        let start = Instant::now();

        let mut follow_ups = StopFollowUpState::new(content, follow_ups_allowed);
        let mut pending_images = images;

        let result = loop {
            let prompt = follow_ups.prompt().to_owned();
            let result = if pending_images.is_empty() {
                client.send(prompt).await
            } else {
                client
                    .send_with_images(prompt, std::mem::take(&mut pending_images))
                    .await
            };
            let Ok(text) = &result else {
                break result;
            };

            let outcome = run_stop_hook(
                hook_runner,
                text,
                follow_ups.follow_up_index(),
                follow_ups.max_follow_ups(),
            )
            .await;
            let Some(follow_up) = follow_ups.pending_follow_up(&outcome) else {
                break result;
            };

            if let Err(error) = output.render_intermediate(text, StopFollowUpState::MARKER) {
                if CliOutputSink::is_closed_output(&error) {
                    break result;
                }
                return Err(error);
            }
            let follow_up_index = follow_up.record(text);
            tracing::info!(
                target: "cake::hooks",
                follow_up_index,
                "Stop hook requested a follow-up turn"
            );
        };

        let duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);

        Ok(TurnResult {
            result,
            duration_ms,
            intermediate: follow_ups.into_intermediate(),
            final_text: FinalText::Pending,
        })
    }

    /// Race one turn and its finalization against the first interrupt.
    ///
    /// Preparation, provider turns, and `Stop` follow-ups stay inside the
    /// first interrupt select. A successful final answer is then written and
    /// flushed in text mode, before optional task-end compaction, which a
    /// single interrupt cancels before commit without discarding the answer.
    /// A failed text write skips optional compaction and is reported at
    /// rendering. Finalization stays inside a second select so an interrupt
    /// during a hook dispatch resumes the same lifecycle with an `Interrupted`
    /// outcome.
    #[expect(
        clippy::too_many_arguments,
        reason = "the turn entry threads session, lifecycle, output, prompt, and compaction policy"
    )]
    async fn run_turn_and_finalize(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        lifecycle: &mut InvocationLifecycle,
        output: CliOutputSink,
        subagent_runtime: &Arc<SubagentRuntime>,
        session_start_source: HookSource,
        content: &str,
        follow_ups_allowed: bool,
        optional_compaction_allowed: bool,
    ) -> anyhow::Result<TurnResult> {
        let mut interrupts = InterruptListeners::install();
        let turn_start = Instant::now();

        let prepared: Option<InvocationOutcome> = tokio::select! {
            biased;
            outcome = async {
                match Self::prepare_agent_turn(
                    client,
                    hook_runner,
                    lifecycle,
                    &session_start_source,
                    content,
                )
                .await
                {
                    Ok(()) => match Self::run_agent_turns(
                        client,
                        hook_runner,
                        output,
                        content,
                        follow_ups_allowed,
                    )
                    .await
                    {
                        Ok(turn) => InvocationOutcome::Turn(turn),
                        Err(error) => InvocationOutcome::SetupFailure {
                            error,
                            duration_ms: elapsed_ms(turn_start),
                        },
                    },
                    Err(error) => InvocationOutcome::SetupFailure {
                        error,
                        duration_ms: elapsed_ms(turn_start),
                    },
                }
            } => Some(outcome),
            () = interrupts.wait() => None,
        };
        let Some(outcome) = prepared else {
            subagent_runtime.cancel_all_and_wait().await;
            return Self::handle_interrupt(lifecycle, client, hook_runner, turn_start).await;
        };

        let outcome = Self::finish_turn_outcome(
            outcome,
            output,
            client,
            &mut interrupts,
            turn_start,
            optional_compaction_allowed,
            lifecycle,
        )
        .await;

        subagent_runtime.cancel_all_and_wait().await;

        let finalized: Option<anyhow::Result<TurnResult>> = tokio::select! {
            biased;
            result = lifecycle.finish(client, hook_runner, outcome) => Some(result),
            () = interrupts.wait() => None,
        };
        let Some(finalized) = finalized else {
            subagent_runtime.cancel_all_and_wait().await;
            return Self::handle_interrupt(lifecycle, client, hook_runner, turn_start).await;
        };

        Self::restore_post_turn_signal_state();

        finalized.inspect_err(|error| {
            program_status::report(State::Error, Some(&sink_safe_error_text(error)));
        })
    }

    async fn run_optional_task_end_compaction(
        client: &mut Agent,
        interrupts: &mut InterruptListeners,
    ) -> anyhow::Result<()> {
        let (cancellation, watcher) = CompactionCancellation::new();
        let compact = client.compact_after_task(watcher);
        tokio::pin!(compact);
        let result = tokio::select! {
            biased;
            result = &mut compact => result,
            () = interrupts.wait() => {
                cancellation.cancel();
                compact.await
            },
        };
        Self::optional_compaction_result(result)
    }

    /// Deliver final text and apply optional task-end compaction before
    /// finalization, preserving a produced answer.
    async fn finish_turn_outcome(
        mut outcome: InvocationOutcome,
        output: CliOutputSink,
        client: &mut Agent,
        interrupts: &mut InterruptListeners,
        turn_start: Instant,
        optional_compaction_allowed: bool,
        lifecycle: &InvocationLifecycle,
    ) -> InvocationOutcome {
        let InvocationOutcome::Turn(turn) = &mut outcome else {
            return outcome;
        };
        let text_delivered = output.deliver_final_text(turn);
        if !(optional_compaction_allowed
            && text_delivered
            && turn.result.is_ok()
            && lifecycle.task_started())
        {
            return outcome;
        }
        match Self::run_optional_task_end_compaction(client, interrupts).await {
            Ok(()) => outcome,
            Err(error) => InvocationOutcome::SetupFailure {
                error,
                duration_ms: elapsed_ms(turn_start),
            },
        }
    }

    fn optional_compaction_result(result: anyhow::Result<()>) -> anyhow::Result<()> {
        match result {
            Ok(()) => Ok(()),
            Err(error) if CliOutputSink::is_closed_output(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Run everything that precedes `client.send()`: the session-start and
    /// prompt-submit hooks, the output-schema and prompt-context records, the
    /// task-start record, and history repair.
    ///
    /// The lifecycle opens the task boundary itself so a setup failure before
    /// `task_start` leaves it closed for the finalizer.
    async fn prepare_agent_turn(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        lifecycle: &mut InvocationLifecycle,
        session_start_source: &HookSource,
        content: &str,
    ) -> anyhow::Result<()> {
        let history_repairs =
            Self::start_session(client, hook_runner, session_start_source, content).await?;
        Self::prepare_task(
            client,
            hook_runner,
            lifecycle,
            content,
            &history_repairs,
            true,
        )
        .await?;
        Ok(())
    }

    /// Run the process-scoped session start once, before the first task.
    ///
    /// Persists the stable prompt context, then any restore repairs, then the
    /// `SessionStart` hook context. The returned repairs stream after the first
    /// task's `task_start` so the session file keeps the live order without
    /// sending conversation items before the task boundary.
    async fn start_session(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        session_start_source: &HookSource,
        content: &str,
    ) -> anyhow::Result<Vec<ConversationItem>> {
        client.emit_stable_prompt_context_records()?;
        let history_repairs = client.persist_history_repair_records()?;
        if let Some(runner) = hook_runner {
            let contexts = runner.session_start(session_start_source, content).await?;
            let items = client.append_developer_context(contexts);
            client.persist_prompt_context_records(&items)?;
        }
        Ok(history_repairs)
    }

    /// Run the per-task setup: unfinished tool-call repair, the prompt-submit
    /// hook, the first task's output schema context, its context records, the
    /// task-start record, and restored-history repair.
    async fn prepare_task(
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        lifecycle: &mut InvocationLifecycle,
        content: &str,
        history_repairs: &[ConversationItem],
        append_output_schema: bool,
    ) -> anyhow::Result<()> {
        client.repair_unfinished_tool_calls()?;
        if let Some(runner) = hook_runner {
            let contexts = runner.user_prompt_submit(content).await?;
            let items = client.append_developer_context(contexts);
            client.persist_prompt_context_records(&items)?;
        }
        if append_output_schema {
            let items = client.append_output_schema_context();
            client.persist_prompt_context_records(&items)?;
        }
        lifecycle.start_task(client)?;
        client.stream_history_repair_records(history_repairs)?;
        Ok(())
    }

    /// Report the turn's result as the run's final terminal state.
    ///
    /// The turn result, not the process exit code, is the authority: JSON runs
    /// and stream-json runs without `--fail-on-error` report a failed turn in
    /// their own output and still exit `0`, and a terminal showing `done` for
    /// them would be wrong. `msg` carries the same sink-safe error text the run
    /// prints on stderr.
    fn report_turn_outcome(result: &Result<String, anyhow::Error>) {
        match result {
            Ok(_) => program_status::report(State::Done, None),
            Err(error) => {
                program_status::report(State::Error, Some(&sink_safe_error_text(error)));
            },
        }
    }
}

/// One root invocation's `Stop`-hook follow-up sequence.
///
/// The sequence owns the current prompt, the follow-up counter, the
/// output-schema suppression, and the earlier responses a follow-up
/// superseded. It starts with the human prompt and advances only after a
/// successful turn: [`Self::pending_follow_up`] permits at most one follow-up,
/// and recording it spends the budget, keeps the response as an intermediate
/// result, and replaces the prompt with the synthetic message carrying the
/// hook's context. A failed send, a closed output sink, or a terminal turn
/// error ends the sequence without advancing it.
///
/// The cap lives here and is reported to the hook, never trusted to it. Each
/// follow-up is a fresh `Agent::send`, so per-send recovery budgets reset;
/// run-scoped counters and latches on `Agent` persist.
#[derive(Debug)]
struct StopFollowUpState {
    prompt: String,
    intermediate: Vec<String>,
    follow_ups_run: u32,
    follow_ups_allowed: bool,
}

impl StopFollowUpState {
    /// Maximum number of `Stop`-hook follow-up turns one invocation may run.
    const MAX_FOLLOW_UPS: u32 = 1;

    /// Marker identifying the synthetic user message that carries `Stop` hook
    /// follow-up context. It is not human input.
    const MARKER: &str = "[Stop hook follow-up]";

    /// Start the sequence. `follow_ups_allowed` is false when
    /// `--output-schema` makes the final answer strict, so no later turn may
    /// run outside that schema.
    fn new(content: &str, follow_ups_allowed: bool) -> Self {
        Self {
            prompt: content.to_owned(),
            intermediate: Vec::new(),
            follow_ups_run: 0,
            follow_ups_allowed,
        }
    }

    fn prompt(&self) -> &str {
        &self.prompt
    }

    /// Follow-ups already run, for the `Stop` payload.
    const fn follow_up_index(&self) -> u32 {
        self.follow_ups_run
    }

    /// Total follow-up budget, for the `Stop` payload.
    const fn max_follow_ups(&self) -> u32 {
        if self.follow_ups_allowed {
            Self::MAX_FOLLOW_UPS
        } else {
            0
        }
    }

    /// The follow-up this completed turn may take, or `None` when the hook did
    /// not ask, the context is empty, or the budget is spent.
    ///
    /// The permit borrows the sequence until it is recorded. Render the
    /// intermediate response first; dropping the permit, for example because
    /// stdout closed, completes the invocation without spending the budget.
    fn pending_follow_up(&mut self, outcome: &StopHookOutcome) -> Option<PendingStopFollowUp<'_>> {
        if !self.follow_ups_allowed
            || self.follow_ups_run >= Self::MAX_FOLLOW_UPS
            || !outcome.follow_up
        {
            return None;
        }
        let context = outcome
            .context
            .as_deref()
            .filter(|context| !context.is_empty())?;
        Some(PendingStopFollowUp {
            state: self,
            context: context.to_owned(),
        })
    }

    fn into_intermediate(self) -> Vec<String> {
        self.intermediate
    }
}

/// A permitted follow-up that has not been recorded yet.
struct PendingStopFollowUp<'a> {
    state: &'a mut StopFollowUpState,
    context: String,
}

impl PendingStopFollowUp<'_> {
    /// Spend the one follow-up and build its synthetic prompt. Returns the
    /// follow-up index for logging.
    fn record(self, response: &str) -> u32 {
        let Self { state, context } = self;
        state.intermediate.push(response.to_owned());
        state.follow_ups_run += 1;
        state.prompt = format!("{}\n{}", StopFollowUpState::MARKER, context);
        state.follow_up_index()
    }
}

/// Run the `Stop` hooks for one completed turn.
///
/// The follow-up loop reports its live budget. The cut-off path dispatches a
/// notification with a zero budget instead, because no turn can follow a
/// cut-off.
async fn run_stop_hook(
    hook_runner: Option<&Arc<HookRunner>>,
    response_text: &str,
    follow_up_index: u32,
    max_follow_ups: u32,
) -> StopHookOutcome {
    let Some(runner) = hook_runner else {
        return StopHookOutcome::default();
    };
    match runner
        .stop(response_text, follow_up_index, max_follow_ups)
        .await
    {
        Ok(outcome) => {
            if let Some(context) = outcome.context.as_ref() {
                tracing::info!(
                    target: "cake::hooks",
                    additional_context = %context,
                    follow_up = outcome.follow_up,
                    "Stop hook returned additional context"
                );
            }
            outcome
        },
        Err(error) => {
            tracing::warn!(target: "cake::hooks", error = %error, "Stop hook failed (best-effort)");
            StopHookOutcome::default()
        },
    }
}

async fn run_error_hook(hook_runner: Option<&Arc<HookRunner>>, error: &anyhow::Error) {
    let Some(runner) = hook_runner else {
        return;
    };
    if let Err(hook_error) = runner.error_occurred(&sink_safe_error_text(error)).await {
        tracing::warn!(target: "cake::hooks", error = %hook_error, "error_occurred hook failed (best-effort)");
    }
}

fn task_outcome_for_error(error: &anyhow::Error) -> TaskOutcome {
    if let Some(cutoff) = error.downcast_ref::<CutOffError>() {
        return TaskOutcome::CutOff {
            detail: cutoff.detail.clone(),
        };
    }
    if let Some(limit_exceeded) = error.downcast_ref::<LimitExceededError>() {
        return TaskOutcome::LimitExceeded {
            limit: limit_exceeded.limit.clone(),
            detail: limit_exceeded.detail.clone(),
            result: limit_exceeded.result.clone(),
        };
    }
    if is_output_schema_exhaustion(error) {
        TaskOutcome::ErrorOutputSchema {
            error: format!("{error:#}"),
        }
    } else {
        TaskOutcome::ErrorDuringExecution {
            error: format!("{error:#}"),
        }
    }
}

/// The terminal class selected for one root agent invocation.
enum InvocationOutcome {
    Turn(TurnResult),
    SetupFailure {
        error: anyhow::Error,
        duration_ms: u64,
    },
    Interrupted {
        duration_ms: u64,
    },
}

/// How far one invocation has advanced through its task lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecyclePhase {
    Setup,
    Running,
    Finalizing(FinalOutcome),
    Complete,
}

/// The terminal outcome selected by finalization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinalOutcome {
    Turn,
    SetupFailure,
    Interrupted,
}

/// Whether the one `SessionEnd` dispatch has started and finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEndPhase {
    NotRun,
    Running,
    Completed,
}

/// Whether a one-shot lifecycle record has been written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Checkpoint {
    Pending,
    Done,
}

/// One-shot owner of an invocation's task boundary.
///
/// The lifecycle opens `task_start`, closes it with one terminal
/// `task_complete`, dispatches `SessionEnd` at most once after a completed
/// dispatch, writes the telemetry summary, and records the render step. All
/// terminal paths go through [`Self::finish`], so a new return path cannot
/// omit the task pair or the summary without leaving the lifecycle
/// incomplete; [`Drop`] reports that case.
struct InvocationLifecycle {
    phase: LifecyclePhase,
    task_started: bool,
    session_end: SessionEndPhase,
    task_complete: Checkpoint,
    summary: Checkpoint,
    render: Checkpoint,
}

impl InvocationLifecycle {
    const fn new() -> Self {
        Self {
            phase: LifecyclePhase::Setup,
            task_started: false,
            session_end: SessionEndPhase::NotRun,
            task_complete: Checkpoint::Pending,
            summary: Checkpoint::Pending,
            render: Checkpoint::Pending,
        }
    }

    /// A serve task lifecycle: the process owns the one `SessionEnd` dispatch.
    const fn new_for_task() -> Self {
        Self {
            phase: LifecyclePhase::Setup,
            task_started: false,
            session_end: SessionEndPhase::Completed,
            task_complete: Checkpoint::Pending,
            summary: Checkpoint::Pending,
            render: Checkpoint::Pending,
        }
    }

    /// The idle lifecycle a serve owner holds between tasks.
    const fn idle() -> Self {
        Self {
            phase: LifecyclePhase::Complete,
            task_started: false,
            session_end: SessionEndPhase::Completed,
            task_complete: Checkpoint::Pending,
            summary: Checkpoint::Pending,
            render: Checkpoint::Pending,
        }
    }

    /// Whether this task reached its durable `task_start` boundary.
    const fn task_started(&self) -> bool {
        self.task_started
    }

    /// Open the task boundary.
    ///
    /// The task opens once the start record reaches a sink, or when no sink is
    /// configured. A stream failure after a successful append still opens it,
    /// so finalization closes the durable task despite the output error. A
    /// failed append leaves the lifecycle in `Setup`, so finalization does not
    /// emit a `task_complete` without its `task_start`.
    fn start_task(&mut self, client: &mut Agent) -> anyhow::Result<()> {
        if self.phase != LifecyclePhase::Setup {
            anyhow::bail!("task_start requested outside invocation setup");
        }
        let emit = client.emit_task_start_record();
        if emit.recorded {
            self.task_started = true;
            self.phase = LifecyclePhase::Running;
        }
        emit.result?;
        Ok(())
    }

    /// Drive an invocation to its terminal records and return the turn for
    /// rendering, or the error that ends the process.
    ///
    /// The `SessionEnd` dispatch is the only await after the send result. An
    /// interrupt that wins that await drops this future and leaves
    /// [`SessionEndPhase::Running`], so re-entering with `Interrupted` retries
    /// the killed dispatch and then closes the task as interrupted. A
    /// completed dispatch is never repeated.
    async fn finish(
        &mut self,
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        outcome: InvocationOutcome,
    ) -> anyhow::Result<TurnResult> {
        if self.phase == LifecyclePhase::Complete {
            anyhow::bail!("invocation lifecycle already complete");
        }
        let terminal = match &outcome {
            InvocationOutcome::Turn(_) => FinalOutcome::Turn,
            InvocationOutcome::SetupFailure { .. } => FinalOutcome::SetupFailure,
            InvocationOutcome::Interrupted { .. } => FinalOutcome::Interrupted,
        };
        self.phase = LifecyclePhase::Finalizing(terminal);
        match outcome {
            InvocationOutcome::Turn(turn) => self.finish_turn(client, hook_runner, turn).await,
            InvocationOutcome::SetupFailure { error, duration_ms } => {
                self.finish_setup_failure(client, hook_runner, error, duration_ms)
                    .await
            },
            InvocationOutcome::Interrupted { duration_ms } => {
                self.finish_interrupted(client, hook_runner, duration_ms)
                    .await
            },
        }
    }

    async fn finish_turn(
        &mut self,
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        turn: TurnResult,
    ) -> anyhow::Result<TurnResult> {
        if !self.task_started {
            let error = anyhow::anyhow!("agent turn completed before task_start");
            return self
                .finish_setup_failure(client, hook_runner, error, turn.duration_ms)
                .await;
        }
        match &turn.result {
            Ok(response_text) => {
                self.dispatch_session_end(hook_runner, SessionEndReason::Success)
                    .await;
                let outcome = TaskOutcome::Success {
                    result: Some(response_text.clone()),
                };
                if let Err(error) = self.commit_task_complete(client, outcome, turn.duration_ms) {
                    self.commit_summary(client, true, turn.duration_ms, None);
                    self.skip_render();
                    return Err(error);
                }
                self.commit_summary(client, true, turn.duration_ms, None);
            },
            Err(error) => {
                if let Some(cutoff) = error.downcast_ref::<CutOffError>() {
                    run_stop_hook(hook_runner, &cutoff.detail, 0, 0).await;
                } else {
                    run_error_hook(hook_runner, error).await;
                }
                self.dispatch_session_end(hook_runner, SessionEndReason::Error)
                    .await;
                self.commit_task_complete_best_effort(
                    client,
                    task_outcome_for_error(error),
                    turn.duration_ms,
                );
                self.commit_summary(
                    client,
                    false,
                    turn.duration_ms,
                    Some(sink_safe_error_text(error)),
                );
            },
        }
        Ok(turn)
    }

    async fn finish_setup_failure(
        &mut self,
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        error: anyhow::Error,
        duration_ms: u64,
    ) -> anyhow::Result<TurnResult> {
        self.dispatch_session_end(hook_runner, SessionEndReason::Error)
            .await;
        if self.task_started {
            self.commit_task_complete_best_effort(
                client,
                task_outcome_for_error(&error),
                duration_ms,
            );
            self.commit_summary(
                client,
                false,
                duration_ms,
                Some(sink_safe_error_text(&error)),
            );
        }
        self.skip_render();
        Err(error)
    }

    /// Close an interrupted invocation.
    ///
    /// The task pair is written only when `task_start` was committed. An
    /// interrupt during setup leaves the session with a telemetry summary and
    /// no task records, matching a pre-`task_start` setup failure.
    async fn finish_interrupted(
        &mut self,
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        duration_ms: u64,
    ) -> anyhow::Result<TurnResult> {
        self.dispatch_session_end(hook_runner, SessionEndReason::Interrupted)
            .await;
        if self.task_started {
            self.commit_task_complete_best_effort(client, TaskOutcome::Interrupted, duration_ms);
        }
        self.commit_summary(
            client,
            false,
            duration_ms,
            Some("Interrupted by user".to_string()),
        );
        self.skip_render();
        Err(Interrupted.into())
    }

    /// Dispatch `SessionEnd` unless a previous dispatch completed.
    ///
    /// `Running` is intentionally retryable: a future dropped at the await
    /// killed the hook subprocess, and only a successful return proves the
    /// dispatch completed.
    async fn dispatch_session_end(
        &mut self,
        hook_runner: Option<&Arc<HookRunner>>,
        reason: SessionEndReason,
    ) {
        if self.session_end == SessionEndPhase::Completed {
            return;
        }
        let Some(runner) = hook_runner else {
            self.session_end = SessionEndPhase::Completed;
            return;
        };
        self.session_end = SessionEndPhase::Running;
        if let Err(error) = runner.session_end(reason).await {
            tracing::warn!(
                target: "cake::hooks",
                reason = reason.as_str(),
                error = %error,
                "SessionEnd hook failed (best-effort)"
            );
        }
        self.session_end = SessionEndPhase::Completed;
    }

    fn commit_task_complete(
        &mut self,
        client: &mut Agent,
        outcome: TaskOutcome,
        duration_ms: u64,
    ) -> anyhow::Result<()> {
        if self.task_complete == Checkpoint::Done {
            return Ok(());
        }
        client.emit_task_complete_record(outcome, duration_ms)?;
        self.task_complete = Checkpoint::Done;
        Ok(())
    }

    /// Append a completion record without masking the failure it describes.
    fn commit_task_complete_best_effort(
        &mut self,
        client: &mut Agent,
        outcome: TaskOutcome,
        duration_ms: u64,
    ) {
        if let Err(error) = self.commit_task_complete(client, outcome, duration_ms) {
            tracing::warn!(
                target: "cake",
                error = %error,
                "Failed to append task completion record"
            );
        }
    }

    fn commit_summary(
        &mut self,
        client: &mut Agent,
        success: bool,
        duration_ms: u64,
        error: Option<String>,
    ) {
        if self.summary == Checkpoint::Done {
            return;
        }
        client.emit_session_summary_telemetry(success, duration_ms, error);
        self.summary = Checkpoint::Done;
    }

    const fn skip_render(&mut self) {
        self.render = Checkpoint::Done;
        self.phase = LifecyclePhase::Complete;
    }

    const fn render_complete(&mut self) {
        self.render = Checkpoint::Done;
        self.phase = LifecyclePhase::Complete;
    }
}

impl Drop for InvocationLifecycle {
    fn drop(&mut self) {
        if self.phase != LifecyclePhase::Complete {
            tracing::error!(
                target: "cake",
                phase = ?self.phase,
                task_started = self.task_started,
                "Invocation lifecycle dropped before finalization"
            );
        }
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn is_output_schema_exhaustion(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<crate::config::OutputSchemaError>(),
        Some(crate::config::OutputSchemaError::Unsatisfied { .. })
    )
}

/// Error text safe for out-of-band sinks (telemetry summary, error hooks).
///
/// A [`LimitExceededError`]'s `Display` embeds the partial assistant message
/// so text mode can surface it, but these sinks must not carry assistant
/// text; they get the concise detail instead. Typed provider errors keep a
/// bounded response preview for human diagnostics but are reduced to their
/// preview-free detail. Other errors retain their full cause chain.
fn sink_safe_error_text(error: &anyhow::Error) -> String {
    if let Some(limit_exceeded) = error.downcast_ref::<LimitExceededError>() {
        return limit_exceeded.detail.clone();
    }
    if let Some(detail) = crate::clients::telemetry_safe_provider_error_detail(error) {
        return detail;
    }
    format!("{error:#}")
}

fn resolve_run_path(path: &Path, base: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

struct ResolvedProjectPromptPath {
    project_root: PathBuf,
    path: PathBuf,
    manifest_path: String,
}

fn resolve_project_prompt_path(
    configured: &str,
    source: &CompactionSummaryInstructionsSource,
) -> Result<ResolvedProjectPromptPath, ProjectPromptError> {
    let invalid = |message: String| ProjectPromptError::Invalid { message };
    let Some(cake_dir) = source.base_dir() else {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' cannot be resolved because its settings file {} has no parent directory",
            source.settings_path.display()
        )));
    };
    let Some(project_root) = cake_dir.parent() else {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' cannot be resolved because {} has no project root",
            cake_dir.display()
        )));
    };
    let raw = Path::new(configured);
    let Some(relative_to_cake) = project_prompt_relative_path(cake_dir, raw) else {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' from project settings must resolve inside the trusted project directory {}; parent traversal and absolute paths outside it are rejected",
            cake_dir.display()
        )));
    };
    if relative_to_cake.as_os_str().is_empty() {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' from project settings must name a file inside {}",
            cake_dir.display()
        )));
    }
    let Ok(cake_prefix) = cake_dir.strip_prefix(project_root) else {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' cannot resolve the project root for {}",
            cake_dir.display()
        )));
    };
    let Some(manifest_path) = cake_prefix
        .join(&relative_to_cake)
        .to_str()
        .map(str::to_owned)
    else {
        return Err(invalid(format!(
            "compaction summary_instructions_file '{configured}' resolves to a path that is not valid UTF-8"
        )));
    };
    Ok(ResolvedProjectPromptPath {
        project_root: project_root.to_path_buf(),
        path: cake_dir.join(relative_to_cake),
        manifest_path: manifest_path.replace('\\', "/"),
    })
}

fn decode_compaction_summary_instructions(
    configured: &str,
    path: &Path,
    origin: SettingsOrigin,
    bytes: Vec<u8>,
) -> anyhow::Result<String> {
    match String::from_utf8(bytes) {
        Ok(content) => Ok(content.trim().to_string()),
        Err(error) if origin == SettingsOrigin::Project => {
            Err(anyhow::Error::new(ProjectPromptError::InvalidUtf8 {
                configured: configured.to_string(),
                path: path.to_path_buf(),
                message: error.utf8_error().to_string(),
            }))
        },
        Err(error) => Err(anyhow::anyhow!(
            "compaction summary_instructions_file '{configured}' at {} is not valid UTF-8: {}",
            path.display(),
            error.utf8_error()
        )),
    }
}

fn project_prompt_relative_path(cake_dir: &Path, raw: &Path) -> Option<PathBuf> {
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cake_dir.join(raw)
    };
    let normalized = normalize_lexical_path(&candidate);
    if let Ok(relative) = normalized.strip_prefix(cake_dir) {
        return Some(relative.to_path_buf());
    }
    if !raw.is_absolute() {
        return None;
    }
    let canonical = std::fs::canonicalize(&normalized).ok()?;
    canonical.strip_prefix(cake_dir).ok()?;
    lexical_suffix_for_canonical_dir(cake_dir, &normalized)
}

fn lexical_suffix_for_canonical_dir(cake_dir: &Path, normalized: &Path) -> Option<PathBuf> {
    let mut prefix = normalized;
    let mut suffix_parts = Vec::new();
    loop {
        if std::fs::canonicalize(prefix).ok().as_deref() == Some(cake_dir) {
            let mut suffix = PathBuf::new();
            for part in suffix_parts.iter().rev() {
                suffix.push(part);
            }
            return Some(suffix);
        }
        let name = prefix.file_name()?.to_os_string();
        suffix_parts.push(name);
        prefix = prefix.parent()?;
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {},
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            },
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Resolve the CLI system prompt against the directory the run will read it
/// from. An explicit empty value stays empty so it keeps its override meaning.
fn resolve_system_prompt_path(path: &str, base: &Path) -> PathBuf {
    if path.is_empty() {
        PathBuf::new()
    } else {
        resolve_run_path(Path::new(path), base)
    }
}

/// Keep stored extension paths whose project `.cake/` origins are trusted.
///
/// Each path carries its own origin. A worktree session can name an extension
/// in the checkout that created it, and a custom MCP or toolbox path may not be
/// one of the filenames the trust scanner classifies as authority. Both still
/// need the origin's matching manifest, or fresh one-run authorization for that
/// exact origin. Paths outside any `.cake/` tree are explicit user selections
/// and pass through.
fn restored_extension_paths(
    stored: &[PathBuf],
    invocation_dir: &Path,
    mode: ProjectConfigMode,
    cache: &mut HashMap<PathBuf, bool>,
) -> (Vec<PathBuf>, bool) {
    let mut kept = Vec::new();
    let mut dropped = false;
    for path in stored {
        let origins = extension_origins(path);
        let trusted = origins.iter().all(|origin| {
            *cache
                .entry(origin.clone())
                .or_insert_with(|| restored_extension_origin_trusted(origin, invocation_dir, mode))
        });
        if trusted {
            kept.push(path.clone());
        } else {
            dropped = true;
        }
    }
    (kept, dropped)
}

/// Whether one project `.cake/` origin may supply a restored extension.
///
/// A one-run trust flag authorizes only the invocation directory, matching the
/// project-config filter. Every other origin needs a persistent record whose
/// manifest matches the current tree, including a tree with no recognized
/// authority files. `evaluate_manifest` deliberately skips the `NotRequired`
/// shortcut that `evaluate` uses for an empty authority list.
fn restored_extension_origin_trusted(
    origin: &Path,
    invocation_dir: &Path,
    mode: ProjectConfigMode,
) -> bool {
    if !mode.loads_project_config() {
        return false;
    }
    if mode.one_run() && same_canonical_path(origin, invocation_dir) {
        return true;
    }
    ProjectConfigSnapshot::load(origin, ProjectConfigMode::Inspect)
        .ok()
        .and_then(|snapshot| snapshot.evaluate_manifest().ok())
        .is_some_and(|report| report.state == TrustState::Trusted)
}

/// Every project root whose `.cake/` tree contains `path`.
///
/// Both the lexical path and its canonical target are checked, so a symlink
/// cannot hide an extension in a second, untrusted checkout.
fn extension_origins(path: &Path) -> Vec<PathBuf> {
    let mut origins = Vec::new();
    collect_extension_origin(path, &mut origins);
    if let Ok(canonical) = std::fs::canonicalize(path) {
        collect_extension_origin(&canonical, &mut origins);
    }
    origins
}

fn collect_extension_origin(path: &Path, origins: &mut Vec<PathBuf>) {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        if component.as_os_str() == std::ffi::OsStr::new(".cake") {
            if let Some(origin) = prefix.parent()
                && !origins
                    .iter()
                    .any(|existing| same_canonical_path(existing, origin))
            {
                origins.push(origin.to_path_buf());
            }
            return;
        }
    }
}

fn same_canonical_path(left: &Path, right: &Path) -> bool {
    std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf())
        == std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf())
}

const TASK_STAGE_RUNNING: u8 = 0;
const TASK_STAGE_OPTIONAL_COMPACTION: u8 = 1;

/// Shared serve-task stage and optional-compaction cancellation signal.
///
/// The serve loop checks the stage when an interrupt, shutdown, signal, or
/// input failure arrives. During the optional task-end stage it cancels that
/// work instead of dropping the task, so an answer already produced stays a
/// successful task.
#[derive(Debug)]
pub(crate) struct ActiveTaskControl {
    stage: AtomicU8,
    cancellation: CompactionCancellation,
}

impl ActiveTaskControl {
    pub(crate) fn new() -> Self {
        let (cancellation, _watcher) = CompactionCancellation::new();
        Self {
            stage: AtomicU8::new(TASK_STAGE_RUNNING),
            cancellation,
        }
    }

    pub(crate) fn watcher(&self) -> crate::clients::compaction::CompactionCancellationWatcher {
        self.cancellation.watcher()
    }

    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub(crate) fn enter_optional(&self) {
        self.stage
            .store(TASK_STAGE_OPTIONAL_COMPACTION, Ordering::Release);
    }

    pub(crate) fn leave_optional(&self) {
        self.stage.store(TASK_STAGE_RUNNING, Ordering::Release);
    }

    pub(crate) fn in_optional(&self) -> bool {
        self.stage.load(Ordering::Acquire) == TASK_STAGE_OPTIONAL_COMPACTION
    }
}

/// The process-scoped resources and per-task execution of one agent session.
///
/// One-shot runs use this for a single task. `cake serve` keeps it alive and
/// calls [`Self::run_task`] once per accepted prompt so the session lock,
/// tools, MCP processes, hooks, and conversation state are built once.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the runtime mirrors independent run choices and lifecycle flags"
)]
struct SessionRuntime {
    data_dir: DataDir,
    prepared: PreparedRun,
    agent: Agent,
    session: Session,
    session_writer: Option<crate::config::SessionWriter>,
    subagent_runtime: Arc<SubagentRuntime>,
    base_hook_runner: Option<Arc<HookRunner>>,
    hook_runner: Option<Arc<HookRunner>>,
    output: CliOutputSink,
    lifecycle: InvocationLifecycle,
    run_mode: RunMode,
    session_start_source: HookSource,
    task_id: uuid::Uuid,
    task_started_at: Instant,
    session_started: bool,
    session_ended: bool,
    follow_ups_allowed: bool,
    profile: Option<String>,
    provider_identity: Option<crate::types::ProviderIdentity>,
    backend: String,
    project_trust: ProjectTrustReport,
    context_rebind: Option<ContextRebindTelemetry>,
    prompt_prefix: Option<PromptPrefixTelemetry>,
    session_model_change_override: bool,
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        self.subagent_runtime.shutdown();
    }
}

/// The terminal state of one serve task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServeTaskOutcome {
    Success,
    Error,
    Interrupted,
}

/// What the serve loop must report after one task attempt.
#[derive(Debug)]
pub(crate) enum TaskRunState {
    /// The task reached `task_start` and closed with this outcome.
    Completed(ServeTaskOutcome),
    /// Setup failed before `task_start`; the prompt has no task outcome.
    NeverStarted(anyhow::Error),
    /// A writer or unrecoverable I/O failure ends the owner.
    Fatal(anyhow::Error),
    /// The stdout consumer closed; no further frame can be delivered.
    TransportClosed,
}

impl SessionRuntime {
    /// Run one one-shot task and render its configured output format.
    async fn run_one_shot(&mut self) -> anyhow::Result<()> {
        program_status::report(State::Working, None);
        let content = std::mem::take(&mut self.prepared.content);
        let turn = CodingAssistant::run_turn_and_finalize(
            &mut self.agent,
            self.hook_runner.as_ref(),
            &mut self.lifecycle,
            self.output,
            &self.subagent_runtime,
            self.session_start_source.clone(),
            &content,
            self.follow_ups_allowed,
            self.run_mode.persists_session(),
        )
        .await?;

        CodingAssistant::write_request_capture(
            &self.data_dir,
            &self.session,
            self.task_id,
            &self.run_mode,
            turn.result.is_ok(),
            &mut self.agent,
            self.provider_identity.clone(),
            self.backend.clone(),
            self.profile.clone(),
        );
        CodingAssistant::report_turn_outcome(&turn.result);
        let rendered = self.output.render_turn(
            turn,
            &self.agent,
            &self.prepared.current_dir,
            &self.data_dir,
            &self.session,
            self.run_mode.persists_session(),
        );
        self.lifecycle.render_complete();
        rendered
    }

    /// Run one serve task (one prompt) and return its outcome.
    async fn run_task(
        &mut self,
        prompt_id: &str,
        content: String,
        images: Vec<ImagePart>,
        control: Arc<ActiveTaskControl>,
    ) -> TaskRunState {
        self.begin_task(prompt_id);
        let setup = self.start_and_prepare(&content).await;
        let outcome = if let Err(error) = setup {
            InvocationOutcome::SetupFailure {
                error,
                duration_ms: elapsed_ms(self.task_started_at),
            }
        } else {
            match CodingAssistant::run_agent_turns_with_images(
                &mut self.agent,
                self.hook_runner.as_ref(),
                self.output,
                &content,
                images,
                self.follow_ups_allowed,
            )
            .await
            {
                Ok(turn) => {
                    if self.run_mode.persists_session()
                        && turn.result.is_ok()
                        && self.lifecycle.task_started()
                    {
                        control.enter_optional();
                        let result = self.agent.compact_after_task(control.watcher()).await;
                        control.leave_optional();
                        match CodingAssistant::optional_compaction_result(result) {
                            Ok(()) => InvocationOutcome::Turn(turn),
                            Err(error) => InvocationOutcome::SetupFailure {
                                error,
                                duration_ms: elapsed_ms(self.task_started_at),
                            },
                        }
                    } else {
                        InvocationOutcome::Turn(turn)
                    }
                },
                Err(error) => InvocationOutcome::SetupFailure {
                    error,
                    duration_ms: elapsed_ms(self.task_started_at),
                },
            }
        };

        let repair = self.agent.repair_unfinished_tool_calls();
        let task_started = self.lifecycle.task_started();
        let finished = self
            .lifecycle
            .finish(&mut self.agent, self.hook_runner.as_ref(), outcome)
            .await;
        self.lifecycle.render_complete();
        self.finish_task_result(finished, task_started, repair)
    }

    /// Build the prompt-attachment validator for this owner.
    pub(crate) fn prompt_image_validator(&self) -> crate::clients::PromptImageValidator {
        self.agent
            .prompt_image_validator(self.data_dir.session_blob_store(self.session.id))
    }

    /// The image sequence in this owner's next normal request projection.
    pub(crate) fn request_image_parts(&self) -> Vec<crate::types::ImagePart> {
        self.agent.request_image_parts()
    }

    /// The shared MCP runtime for this owner, when servers are configured.
    pub(crate) fn mcp_runtime(&self) -> Option<Arc<McpRuntime>> {
        self.agent.mcp_runtime()
    }

    /// Apply MCP connection and inventory changes at a safe owner boundary.
    pub(crate) fn sync_mcp_inventory(&mut self) {
        self.agent.sync_mcp_inventory();
    }

    fn finish_task_result(
        &mut self,
        finished: anyhow::Result<TurnResult>,
        task_started: bool,
        repair: anyhow::Result<()>,
    ) -> TaskRunState {
        if let Some(error) = self.writer_failure() {
            return TaskRunState::Fatal(error);
        }
        if let Some(error) = Self::repair_failure(repair) {
            return TaskRunState::Fatal(error);
        }
        match finished {
            Ok(turn) => {
                let succeeded = turn.result.is_ok();
                CodingAssistant::write_request_capture(
                    &self.data_dir,
                    &self.session,
                    self.task_id,
                    &self.run_mode,
                    succeeded,
                    &mut self.agent,
                    self.provider_identity.clone(),
                    self.backend.clone(),
                    self.profile.clone(),
                );
                match &turn.result {
                    Ok(_) => TaskRunState::Completed(ServeTaskOutcome::Success),
                    Err(error) if CliOutputSink::is_closed_output(error) => {
                        TaskRunState::TransportClosed
                    },
                    Err(_) => TaskRunState::Completed(ServeTaskOutcome::Error),
                }
            },
            Err(error) if CliOutputSink::is_closed_output(&error) => TaskRunState::TransportClosed,
            Err(error) if !task_started => TaskRunState::NeverStarted(error),
            Err(error) => TaskRunState::Fatal(error),
        }
    }

    /// Close the active task after the serve loop cancels it.
    async fn finish_interrupted(&mut self) -> TaskRunState {
        self.subagent_runtime.cancel_all_and_wait().await;
        let repair = self.agent.repair_unfinished_tool_calls();
        let task_started = self.lifecycle.task_started();
        let finished = self
            .lifecycle
            .finish(
                &mut self.agent,
                self.hook_runner.as_ref(),
                InvocationOutcome::Interrupted {
                    duration_ms: elapsed_ms(self.task_started_at),
                },
            )
            .await;
        self.lifecycle.render_complete();
        if let Some(error) = self.writer_failure() {
            return TaskRunState::Fatal(error);
        }
        if let Some(error) = Self::repair_failure(repair) {
            return TaskRunState::Fatal(error);
        }

        match finished {
            Ok(_) => TaskRunState::Completed(ServeTaskOutcome::Interrupted),
            Err(error) if CliOutputSink::is_closed_output(&error) => TaskRunState::TransportClosed,
            Err(error) if error.is::<Interrupted>() => {
                if task_started {
                    TaskRunState::Completed(ServeTaskOutcome::Interrupted)
                } else {
                    TaskRunState::NeverStarted(error)
                }
            },
            Err(error) => TaskRunState::Fatal(error),
        }
    }

    /// Dispatch the process-scoped `SessionEnd` at most once.
    async fn shutdown(&mut self, reason: SessionEndReason) {
        self.subagent_runtime.cancel_all_and_wait().await;
        if self.session_ended || !self.session_started {
            return;
        }
        self.session_ended = true;
        if let Some(runner) = &self.hook_runner
            && let Err(error) = runner.session_end(reason).await
        {
            tracing::warn!(
                target: "cake::hooks",
                reason = reason.as_str(),
                error = %error,
                "SessionEnd hook failed (best-effort)"
            );
        }
    }

    async fn shutdown_success(&mut self) {
        self.shutdown(SessionEndReason::Success).await;
    }

    async fn shutdown_interrupted(&mut self) {
        self.shutdown(SessionEndReason::Interrupted).await;
    }

    async fn shutdown_error(&mut self) {
        self.shutdown(SessionEndReason::Error).await;
    }

    fn writer_failure(&self) -> Option<anyhow::Error> {
        self.session_writer
            .as_ref()
            .and_then(|writer| writer.ensure_healthy().err())
    }

    /// A repair error that must stop the owner.
    ///
    /// A closed stdout means the client is gone; the repair was still appended
    /// to the conversation and persisted, and the transport ends the owner.
    fn repair_failure(repair: anyhow::Result<()>) -> Option<anyhow::Error> {
        match repair {
            Ok(()) => None,
            Err(error) if CliOutputSink::is_closed_output(&error) => None,
            Err(error) => Some(error),
        }
    }

    fn begin_task(&mut self, prompt_id: &str) {
        let task_id = uuid::Uuid::new_v4();
        self.task_id = task_id;
        self.task_started_at = Instant::now();
        self.agent.begin_task(task_id, Some(prompt_id));
        CodingAssistant::clear_request_capture(&self.data_dir, &self.run_mode, self.session.id);
        if let Some(base) = &self.base_hook_runner {
            let runner = Arc::new(base.with_task_id(task_id));
            self.agent.set_hook_runner(Arc::clone(&runner));
            self.hook_runner = Some(runner);
        }
        CodingAssistant::attach_session_telemetry(
            &mut self.agent,
            &self.data_dir,
            &self.session,
            &self.run_mode,
            self.output.format(),
            &self.project_trust,
            self.provider_identity.as_ref(),
            self.session_model_change_override,
            self.context_rebind.take(),
            self.prompt_prefix.clone(),
        );
        self.subagent_runtime
            .set_telemetry_handle(self.agent.telemetry_handle());
        self.lifecycle = InvocationLifecycle::new_for_task();
    }

    async fn start_and_prepare(&mut self, content: &str) -> anyhow::Result<()> {
        let first_task = !self.session_started;
        let history_repairs = if first_task {
            let repairs = CodingAssistant::start_session(
                &mut self.agent,
                self.hook_runner.as_ref(),
                &self.session_start_source,
                content,
            )
            .await?;
            self.session_started = true;
            repairs
        } else {
            Vec::new()
        };
        CodingAssistant::prepare_task(
            &mut self.agent,
            self.hook_runner.as_ref(),
            &mut self.lifecycle,
            content,
            &history_repairs,
            first_task,
        )
        .await?;
        Ok(())
    }
}

impl CmdRunner for CodingAssistant {
    async fn run(&self, data_dir: &DataDir, options: &CommandRunOptions<'_>) -> anyhow::Result<()> {
        if self.command.is_some() {
            return Box::pin(self.run_subcommand(data_dir, options)).await;
        }
        Box::pin(self.run_agent(data_dir, options)).await
    }
}

impl CodingAssistant {
    fn run_context(
        &self,
        data_dir: &DataDir,
        project_config_mode: ProjectConfigMode,
    ) -> anyhow::Result<RunContext> {
        let invocation_dir = std::env::current_dir()?;
        let run_mode = RunMode::from_cli(self)?;
        let restored = Self::restored_resume_config(&run_mode, data_dir)?;
        let session_working_dir = restored.as_ref().map(|config| config.working_dir.clone());
        let stored_context_identity = restored
            .as_ref()
            .and_then(|config| config.context_identity.clone());
        let effective = self.with_restored_resume_config(
            restored.as_ref(),
            &invocation_dir,
            project_config_mode,
        )?;
        Ok(RunContext {
            run_mode,
            effective,
            invocation_dir,
            session_working_dir,
            stored_context_identity,
            project_config_mode,
        })
    }

    /// Run one request from a session's captured main-agent body.
    ///
    /// This path deliberately skips project context, skills, MCP discovery,
    /// tools, hooks, records, telemetry, and the cwd guard. It validates the
    /// capture, sends it once, and leaves persistence to the caller.
    async fn run_reused_request(
        &self,
        data_dir: &DataDir,
        options: &CommandRunOptions<'_>,
        run_mode: &RunMode,
        invocation_dir: &Path,
        session_working_dir: Option<&Path>,
    ) -> anyhow::Result<()> {
        let plan = self.prepare_reuse_plan(
            data_dir,
            options,
            run_mode,
            invocation_dir,
            session_working_dir,
        )?;
        self.execute_reuse_plan(data_dir, plan).await
    }

    fn validate_reuse_options(&self) -> anyhow::Result<()> {
        if self.worktree.is_some() {
            anyhow::bail!("Invalid request reuse: cannot be combined with --worktree");
        }
        if self.output_format == OutputFormat::StreamJson {
            anyhow::bail!("Invalid request reuse: not supported with --output-format stream-json");
        }
        if self.max_tokens.is_some()
            || self.reasoning_effort.is_some()
            || self.reasoning_budget.is_some()
        {
            anyhow::bail!(
                "Invalid request reuse: cannot be combined with request-shaping overrides"
            );
        }
        Ok(())
    }

    fn prepare_reuse_plan(
        &self,
        data_dir: &DataDir,
        options: &CommandRunOptions<'_>,
        run_mode: &RunMode,
        invocation_dir: &Path,
        session_working_dir: Option<&Path>,
    ) -> anyhow::Result<ReusePlan> {
        self.validate_reuse_options()?;
        let session_id = Self::reuse_session_id(run_mode)?;
        let content = self.validate_run_content(invocation_dir)?;
        let capture = crate::cli::request_reuse::load_capture(data_dir, session_id)?;
        let settings_dir = session_working_dir.unwrap_or(invocation_dir).to_path_buf();
        let load = self.load_settings(&settings_dir, options.project_config_mode)?;
        let loaded = load.settings;
        loaded.print_warnings();
        let (config, model_config_name, current_identity) =
            self.resolve_reuse_identity(&loaded, &capture)?;
        Self::validate_reuse_capture(
            data_dir,
            session_id,
            &capture,
            &current_identity,
            self.profile.as_deref(),
        )?;
        let resolved = ResolvedModelConfig::resolve(config)?.with_proxy(loaded.proxy);
        let request =
            crate::cli::request_reuse::append_user_message(&capture, session_id, &content.content)?;
        Ok(ReusePlan {
            session_id,
            settings_dir,
            request,
            resolved,
            model_config_name,
            output_schema: content.output_schema,
        })
    }

    fn resolve_reuse_identity(
        &self,
        loaded: &LoadedSettings,
        capture: &crate::cli::request_reuse::SessionRequestCapture,
    ) -> anyhow::Result<(ModelConfig, String, crate::types::ProviderIdentity)> {
        let (config, model_config_name) = self.resolve_model_selection(
            &loaded.models,
            loaded.default_model.as_deref(),
            Some(&capture.provider_identity.model),
            Some(&capture.provider_identity.model_config),
        )?;
        let identity = crate::config::provider_identity::build(&config, &model_config_name)?;
        Ok((config, model_config_name, identity))
    }

    fn validate_reuse_capture(
        data_dir: &DataDir,
        session_id: uuid::Uuid,
        capture: &crate::cli::request_reuse::SessionRequestCapture,
        current_identity: &crate::types::ProviderIdentity,
        current_profile: Option<&str>,
    ) -> anyhow::Result<()> {
        let session_file_len = Self::reuse_session_file_len(data_dir, session_id)?;
        crate::cli::request_reuse::validate_capture(
            capture,
            session_id,
            session_file_len,
            current_identity,
            current_profile,
        )?;
        Ok(())
    }

    fn reuse_session_id(run_mode: &RunMode) -> anyhow::Result<uuid::Uuid> {
        let RunMode::Resume { session_id, .. } = run_mode else {
            anyhow::bail!("Invalid request reuse: --reuse-last-request requires --resume");
        };
        Ok(*session_id)
    }

    fn reuse_session_file_len(data_dir: &DataDir, session_id: uuid::Uuid) -> anyhow::Result<u64> {
        let metadata = std::fs::metadata(data_dir.session_path(session_id)).map_err(|_error| {
            crate::cli::request_reuse::RequestReuseError::Unavailable { session_id }
        })?;
        Ok(metadata.len())
    }

    fn build_context_preflight(
        &self,
        prepared: &PreparedRun,
        resources: &RunResources,
    ) -> ContextIdentity {
        let config_dir = crate::config::config_dir().join("cake");
        let cli_system_prompt = self
            .system_prompt
            .as_deref()
            .map(|path| resolve_system_prompt_path(path, &prepared.current_dir));
        let system_prompt_source = resolve_system_prompt_source(
            &prepared.current_dir,
            &config_dir,
            cli_system_prompt.as_deref(),
            resources.loaded.system_prompt.as_deref().map(Path::new),
            resources.project_config_mode.loads_project_config(),
        );
        let system_prompt = system_prompt_source
            .path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| text.trim().to_string());
        context_identity::build_preflight(ContextPreflightInputs {
            working_directory: &prepared.current_dir,
            config_dir: &config_dir,
            include_project_mcp: resources.project_config_mode.loads_project_config(),
            system_prompt_source,
            system_prompt: system_prompt.as_deref(),
            agents_files: &resources.agents_files,
            skill_catalog: &resources.skill_catalog,
            mcp_config_paths: &prepared.mcp_config_paths,
            sandbox: resources.tool_context.sandbox_policy().label(),
            profile_name: self.profile.as_deref(),
            loaded: &resources.loaded,
        })
    }

    fn resolve_context_identity_and_prefix(
        this: &Self,
        prepared: &PreparedRun,
        resources: &RunResources,
        run_session: &mut crate::cli::RunSession,
        cli_system_prompt: Option<&Path>,
        run_mode: &RunMode,
    ) -> anyhow::Result<Option<ContextRebindTelemetry>> {
        let current =
            Self::build_context_identity(prepared, resources, run_session, cli_system_prompt);
        let context_rebind = this.check_context_drift(
            run_mode,
            run_session.session.context_identity.as_ref(),
            &current,
            run_session.session.id,
            &resources.loaded,
        )?;
        let provider_identity_unchanged = !run_session.session_model_change_override
            && run_session.session.provider_identity.is_some();
        let reused = run_session.apply_prompt_prefix_reuse(
            this.refresh_context,
            &current,
            provider_identity_unchanged,
        )?;
        Self::warn_missing_prompt_prefix(run_session, run_mode, this.refresh_context, reused);
        run_session.session.context_identity = Some(current);
        Ok(context_rebind)
    }

    fn warn_missing_prompt_prefix(
        run_session: &crate::cli::RunSession,
        run_mode: &RunMode,
        refresh_context: bool,
        reused: bool,
    ) {
        if reused || refresh_context || !run_session.stored_prompt_prefixes.is_empty() {
            return;
        }
        let source = match run_mode {
            RunMode::Resume { session_id, .. } | RunMode::Fork { session_id } => {
                format!("session {session_id}")
            },
            RunMode::ForkLatest => "the latest session".to_string(),
            RunMode::NewSession | RunMode::Ephemeral => return,
        };
        eprintln!(
            "warning: {source} has no stored prompt prefix; rebuilding the leading prompt context for this run"
        );
    }

    fn prompt_prefix_telemetry(
        run_session: &crate::cli::RunSession,
    ) -> Option<PromptPrefixTelemetry> {
        let messages = run_session.agent.leading_prompt_messages();
        let (role, system_prompt) = messages.first()?;
        if *role != Role::System {
            return None;
        }
        let developer: Vec<String> = messages
            .iter()
            .filter(|(role, _)| matches!(role, Role::Developer))
            .map(|(_, content)| content.clone())
            .collect();
        let runtime_context = run_session.include_runtime_context && !developer.is_empty();
        let stable_len = if runtime_context {
            developer.len().saturating_sub(1)
        } else {
            developer.len()
        };
        Some(PromptPrefixTelemetry {
            decision: run_session.prompt_prefix_decision.label(),
            stable_prompt_hash: prompt_prefix_hash(system_prompt, &developer[..stable_len]),
            stable_developer_count: developer.len(),
            runtime_context,
        })
    }

    fn build_context_identity(
        prepared: &PreparedRun,
        resources: &RunResources,
        run_session: &crate::cli::RunSession,
        cli_system_prompt: Option<&Path>,
    ) -> ContextIdentity {
        let config_dir = crate::config::config_dir().join("cake");
        let system_prompt_source = resolve_system_prompt_source(
            &prepared.current_dir,
            &config_dir,
            cli_system_prompt,
            resources.loaded.system_prompt.as_deref().map(Path::new),
            resources.project_config_mode.loads_project_config(),
        );
        let tool_catalog_digest = run_session.agent.tool_catalog_digest();
        context_identity::build(ContextIdentityInputs {
            working_directory: &prepared.current_dir,
            config_dir: &config_dir,
            include_project_mcp: resources.project_config_mode.loads_project_config(),
            system_prompt_source,
            system_prompt: run_session.session.system_prompt.as_deref(),
            agents_files: &resources.agents_files,
            tool_catalog_digest: &tool_catalog_digest,
            skill_catalog: &resources.skill_catalog,
            mcp_config_paths: &prepared.mcp_config_paths,
            mcp_servers: &resources.mcp_servers,
            sandbox: resources.tool_context.sandbox_policy().label(),
            profile_name: run_session
                .session
                .run_config
                .as_ref()
                .and_then(|config| config.profile.as_deref()),
            loaded: &resources.loaded,
        })
    }

    fn check_context_drift_before_extensions(
        &self,
        run_mode: &RunMode,
        stored: Option<&ContextIdentity>,
        prepared: &PreparedRun,
        resources: &RunResources,
    ) -> anyhow::Result<()> {
        let RunMode::Resume { session_id, .. } = run_mode else {
            return Ok(());
        };
        let current = self.build_context_preflight(prepared, resources);
        let alternates = context_identity::alternate_profile_digests(&resources.loaded);
        match context_identity::check_preflight(
            stored,
            &current,
            self.allow_session_cwd_change,
            &alternates,
        ) {
            ContextIdentityCheck::Match => Ok(()),
            ContextIdentityCheck::UnknownBaseline => {
                if self.strict_context_drift {
                    self.unknown_context_baseline(*session_id)?;
                }
                Ok(())
            },
            ContextIdentityCheck::Drift(differences) => {
                self.context_drift_result(stored, &current, *session_id, &differences, false)?;
                Ok(())
            },
        }
    }

    fn check_context_drift(
        &self,
        run_mode: &RunMode,
        stored: Option<&ContextIdentity>,
        current: &ContextIdentity,
        session_id: uuid::Uuid,
        loaded: &LoadedSettings,
    ) -> anyhow::Result<Option<ContextRebindTelemetry>> {
        if !matches!(run_mode, RunMode::Resume { .. }) {
            return Ok(None);
        }
        let alternates = context_identity::alternate_profile_digests(loaded);
        match context_identity::check(stored, current, self.allow_session_cwd_change, &alternates) {
            ContextIdentityCheck::Match => Ok(None),
            ContextIdentityCheck::UnknownBaseline => self.unknown_context_baseline(session_id),
            ContextIdentityCheck::Drift(differences) => {
                self.context_drift_result(stored, current, session_id, &differences, true)
            },
        }
    }

    fn unknown_context_baseline(
        &self,
        session_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ContextRebindTelemetry>> {
        if self.strict_context_drift {
            anyhow::bail!(
                "Session context mismatch: session {session_id} has no context identity snapshot; --strict-context-drift cannot verify this resume. Resume without --strict-context-drift or start a new session."
            );
        }
        eprintln!(
            "warning: session {session_id} has no context identity snapshot; skipping the context drift check for this run"
        );
        Ok(None)
    }

    fn context_drift_result(
        &self,
        stored: Option<&ContextIdentity>,
        current: &ContextIdentity,
        session_id: uuid::Uuid,
        differences: &[ContextDrift],
        emit_warnings: bool,
    ) -> anyhow::Result<Option<ContextRebindTelemetry>> {
        let detail = differences
            .iter()
            .map(ContextDrift::describe)
            .collect::<Vec<_>>()
            .join("\n  ");
        if differences.iter().any(ContextDrift::is_fail) {
            let hint = if differences
                .iter()
                .any(|difference| matches!(difference.field, "working_directory" | "project_root"))
            {
                "Pass --allow-session-cwd-change to accept the current working directory for one run, or start a new session for a permanent context change."
            } else {
                "Start a new session for a permanent context change."
            };
            anyhow::bail!(
                "Session context mismatch: context for session {session_id} changed since it was created:\n  {detail}\n{hint}"
            );
        }
        let warnings = differences
            .iter()
            .filter(|difference| difference.is_warn())
            .collect::<Vec<_>>();
        if self.strict_context_drift && !warnings.is_empty() {
            anyhow::bail!(
                "Session context mismatch: context for session {session_id} changed since it was created and --strict-context-drift was given:\n  {detail}\nResume without --strict-context-drift to continue with warnings, or start a new session."
            );
        }
        if !warnings.is_empty() && emit_warnings {
            eprintln!(
                "warning: session {session_id} context changed since it was created; continuing:\n  {detail}"
            );
        }
        let rebind = differences.iter().any(ContextDrift::is_rebind).then(|| {
            let stored_path = stored.map_or_else(
                || current.working_directory.as_path(),
                |identity| identity.working_directory.as_path(),
            );
            ContextRebindTelemetry {
                stored_working_directory_digest: crate::session_telemetry::digest_identifier(
                    &stored_path.display().to_string(),
                ),
                current_working_directory_digest: crate::session_telemetry::digest_identifier(
                    &current.working_directory.display().to_string(),
                ),
                reason: "allow-session-cwd-change".to_string(),
            }
        });
        Ok(rebind)
    }

    async fn execute_reuse_plan(&self, data_dir: &DataDir, plan: ReusePlan) -> anyhow::Result<()> {
        let task_id = uuid::Uuid::new_v4();
        let mut agent = Agent::new(plan.resolved, &[])
            .with_session_id(plan.session_id)
            .with_task_id(task_id)
            .with_model_config_name(plan.model_config_name);
        if let Some(schema) = plan.output_schema {
            agent.set_output_schema(schema);
        }
        let output = self.output_sink();
        let mut client = output.attach_callbacks(agent);
        program_status::report(State::Working, None);
        let start = Instant::now();
        let result = client.send_reused(plan.request).await;
        let duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        let turn = TurnResult {
            result,
            duration_ms,
            intermediate: Vec::new(),
            final_text: FinalText::Pending,
        };
        Self::report_turn_outcome(&turn.result);
        let session = Session::new(plan.session_id, plan.settings_dir.clone());
        output.render_turn(turn, &client, &plan.settings_dir, data_dir, &session, false)?;
        Ok(())
    }

    async fn run_agent(
        &self,
        data_dir: &DataDir,
        options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        let context = self.run_context(data_dir, options.project_config_mode)?;
        let this = context.effective.as_ref().unwrap_or(self);
        if this.reuse_last_request {
            return this
                .run_reused_request(
                    data_dir,
                    options,
                    &context.run_mode,
                    &context.invocation_dir,
                    context.session_working_dir.as_deref(),
                )
                .await;
        }
        let run_content = this.validate_run_content(&context.invocation_dir)?;
        let mut runtime = this
            .prepare_session_runtime(data_dir, &context, run_content, this.output_format, false)
            .await?;
        runtime.run_one_shot().await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one preparation path wires every session resource for both one-shot and serve"
    )]
    async fn prepare_session_runtime(
        &self,
        data_dir: &DataDir,
        invocation: &RunContext,
        content: RunContent,
        output_format: OutputFormat,
        serve: bool,
    ) -> anyhow::Result<SessionRuntime> {
        let (prepared, resources) = self
            .prepare_run_context(
                data_dir,
                invocation.project_config_mode,
                invocation.session_working_dir.as_deref(),
                &invocation.run_mode,
                invocation.stored_context_identity.as_ref(),
                content,
            )
            .await?;
        let task_id = uuid::Uuid::new_v4();
        let config_dir = crate::config::config_dir().join("cake");
        let cli_system_prompt = self
            .system_prompt
            .as_deref()
            .map(|path| resolve_system_prompt_path(path, &prepared.current_dir));
        let plan = self.prepare_run_plan(
            &invocation.run_mode,
            data_dir,
            RunInputs {
                current_dir: prepared.current_dir.clone(),
                models: &resources.loaded.models,
                default_model: resources.loaded.default_model.as_deref(),
                proxy: resources.loaded.proxy.as_ref(),
                include_runtime_context: !self.no_runtime_context,
                task_id,
                spawn_scope: None,
                subagent: None,
            },
        )?;
        let tool_context = resolve_gated_tool_context(
            &resources.tool_context,
            &resources.loaded,
            &plan.resolved().model_config,
            self.no_gate,
        )
        .await;
        let compaction = Self::resolve_compaction_environment(
            &resources.loaded,
            plan.resolved(),
            plan.persists_session(),
            &resources.project_manifest,
        )?;
        let blueprint = Arc::new(AgentBlueprint::new(AgentBlueprintParts {
            resolved: plan.resolved().clone(),
            model_config_name: plan.model_config_name().to_owned(),
            prompt: PromptEnvironment {
                working_dir: prepared.current_dir.clone(),
                config_dir: config_dir.clone(),
                cli_system_prompt: cli_system_prompt.clone(),
                settings_system_prompt: resources
                    .loaded
                    .system_prompt
                    .as_deref()
                    .map(PathBuf::from),
                agents_files: resources.agents_files.clone(),
                skill_catalog: resources.skill_catalog.clone(),
                skill_settings: resources.loaded.skills.clone(),
                include_runtime_context: !self.no_runtime_context,
                include_project_prompt: resources.project_config_mode.loads_project_config(),
            },
            tool_context,
            limits: resources.loaded.limits,
            image_policy: resources.loaded.images,
            compaction,
            toolbox_tools: resources.toolbox_tools.clone(),
            mcp_servers: resources.mcp_servers.clone(),
            mcp_runtime: resources.mcp_runtime.clone(),
            tools_enabled: resources.tools_enabled.clone(),
            hooks: SharedHookConfig {
                project_sources: resources.project_hook_files.clone(),
                output_limit: resources.loaded.limits.tool_limits.hook_output_limit,
                enabled: !invocation.run_mode.is_read_only(),
            },
            data_dir: data_dir.clone(),
            persists_session: plan.persists_session(),
            subagents: resources.loaded.subagents.clone(),
            model_definitions: resources.loaded.models.clone(),
            proxy: resources.loaded.proxy.clone(),
        }));
        let subagent_runtime = SubagentRuntime::new(Arc::clone(&blueprint));
        let supervisor = subagent_runtime.handle(plan.session_id(), 0);
        let mut run_session = plan.assemble(&blueprint, Some(supervisor))?;
        run_session.session.run_config =
            Some(self.session_run_config(&prepared, &resources, &invocation.invocation_dir));

        Self::warn_unavailable_tools(
            resources.tools_enabled.as_deref(),
            &run_session.agent.tool_names(),
        );

        run_session.agent = run_session
            .agent
            .with_request_capture(invocation.run_mode.persists_session());
        run_session
            .agent
            .apply_compaction_recovery(run_session.compaction_recovery);
        run_session.attach_output_schema(prepared.output_schema.as_ref());
        run_session.attach_tool_choice(self.tool_choice);

        let context_rebind = Self::resolve_context_identity_and_prefix(
            self,
            &prepared,
            &resources,
            &mut run_session,
            cli_system_prompt.as_deref(),
            &invocation.run_mode,
        )?;

        let session_start_source =
            HookSource::SessionStart(invocation.run_mode.session_start_source().to_owned());
        let prompt_prefix = Self::prompt_prefix_telemetry(&run_session);
        let effective_provider_identity = run_session.effective_provider_identity;
        let capture_backend = run_session
            .resolved
            .model_config
            .api_type
            .as_str()
            .to_string();
        let session_model_change_override = run_session.session_model_change_override;
        let follow_ups_allowed = prepared.output_schema.is_none();
        let session = run_session.session;
        let (mut client, session_writer) = Self::attach_persistence(
            run_session.agent,
            data_dir,
            &session,
            run_session.persistence,
        )?;
        client.title_job = clients::session_title::Job::prepare(
            &resources.loaded,
            &run_session.resolved,
            matches!(
                invocation.run_mode,
                RunMode::NewSession | RunMode::ForkLatest | RunMode::Fork { .. }
            ),
            data_dir,
            session.id,
        );
        if !serve {
            Self::attach_session_telemetry(
                &mut client,
                data_dir,
                &session,
                &invocation.run_mode,
                output_format,
                &resources.trust,
                effective_provider_identity.as_ref(),
                session_model_change_override,
                context_rebind.clone(),
                prompt_prefix.clone(),
            );
        }
        let hook_context = HookContext {
            session_id: session.id,
            task_id,
            transcript_path: invocation
                .run_mode
                .persists_session()
                .then(|| data_dir.session_path(session.id)),
            hook_event_sink: Self::hook_event_sink(session_writer.clone(), output_format),
            cwd: prepared.current_dir.clone(),
            model: client.model_name().to_string(),
        };
        let hook_runner = blueprint.hook_runner(hook_context)?;
        client = Self::attach_hook_runner(client, hook_runner.as_ref());
        let output = CliOutputSink::new(output_format, self.fail_on_error);
        client = output.attach_callbacks(client);

        subagent_runtime.set_session_writer(session_writer.clone());
        subagent_runtime.set_stream_emitter(client.stream_record_sink());
        subagent_runtime.set_telemetry_handle(client.telemetry_handle());
        Self::reconcile_resumed_subagents(
            &subagent_runtime,
            &invocation.run_mode,
            &session,
            data_dir,
        );

        Self::clear_request_capture(data_dir, &invocation.run_mode, session.id);

        Ok(SessionRuntime {
            data_dir: data_dir.clone(),
            prepared,
            agent: client,
            session,
            session_writer,
            subagent_runtime,
            hook_runner: hook_runner.clone(),
            base_hook_runner: hook_runner,
            output,
            lifecycle: if serve {
                InvocationLifecycle::idle()
            } else {
                InvocationLifecycle::new()
            },
            run_mode: invocation.run_mode.clone(),
            session_start_source,
            task_id,
            task_started_at: Instant::now(),
            session_started: false,
            session_ended: false,
            follow_ups_allowed,
            profile: self.profile.clone(),
            provider_identity: effective_provider_identity,
            backend: capture_backend,
            project_trust: resources.trust.clone(),
            context_rebind,
            prompt_prefix,
            session_model_change_override,
        })
    }

    fn attach_hook_runner(mut client: Agent, hook_runner: Option<&Arc<HookRunner>>) -> Agent {
        if let Some(runner) = hook_runner {
            client = client.with_hook_runner(Arc::clone(runner));
        }
        client
    }

    /// Rebuild retained child-run outcomes and undelivered notifications when
    /// resuming a persisted parent session.
    fn reconcile_resumed_subagents(
        runtime: &Arc<SubagentRuntime>,
        run_mode: &RunMode,
        session: &Session,
        data_dir: &DataDir,
    ) {
        if !matches!(run_mode, RunMode::Resume { .. }) {
            return;
        }
        match crate::config::Session::load(&data_dir.session_path(session.id)) {
            Ok(restored) => runtime.reconcile_resumed(session.id, &restored.records, data_dir),
            Err(error) => tracing::warn!(
                target: "cake",
                error = %error,
                "Skipping subagent run reconciliation for the resumed session"
            ),
        }
    }

    fn clear_request_capture(data_dir: &DataDir, run_mode: &RunMode, session_id: uuid::Uuid) {
        if run_mode.persists_session()
            && let Err(error) = crate::cli::request_reuse::delete_capture(data_dir, session_id)
        {
            tracing::warn!(
                target: "cake",
                error = %error,
                "Failed to clear the previous request capture"
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "capture writing threads session, task, run mode, agent, identity, and backend"
    )]
    fn write_request_capture(
        data_dir: &DataDir,
        session: &Session,
        task_id: uuid::Uuid,
        run_mode: &RunMode,
        succeeded: bool,
        client: &mut Agent,
        provider_identity: Option<crate::types::ProviderIdentity>,
        backend: String,
        profile: Option<String>,
    ) {
        if !run_mode.persists_session() || !succeeded {
            return;
        }
        let Some(capture) = client.take_request_capture() else {
            return;
        };
        let Some(identity) = provider_identity else {
            return;
        };
        let Ok(body) = String::from_utf8(capture.body) else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(data_dir.session_path(session.id)) else {
            return;
        };
        let record = crate::cli::request_reuse::SessionRequestCapture::new(
            session.id,
            task_id,
            capture.turn,
            profile,
            identity,
            backend,
            body,
            metadata.len(),
        );
        if let Err(error) = crate::cli::request_reuse::write_capture(data_dir, session.id, &record)
        {
            tracing::warn!(
                target: "cake",
                error = %error,
                "Failed to write the request capture"
            );
        }
    }
}

impl CodingAssistant {
    async fn run_subcommand(
        &self,
        data_dir: &DataDir,
        options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        if let Some(Commands::Serve(command)) = &self.command {
            return Box::pin(self.run_serve_command(command, data_dir, options)).await;
        }
        self.validate_subcommand_options()?;
        let Some(command) = self.command.as_ref() else {
            return Ok(());
        };
        command.run(data_dir, options).await
    }

    async fn run_serve_command(
        &self,
        command: &crate::cli::ServeCommand,
        data_dir: &DataDir,
        options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        self.validate_serve_options()?;
        let args = self.serve_args(command)?;
        let context = args.run_context(data_dir, options.project_config_mode)?;
        let this = context.effective.as_ref().unwrap_or(&args);
        let output_schema = this.load_output_schema(&context.invocation_dir)?;
        let run_content = RunContent {
            content: String::new(),
            output_schema,
        };
        let mut runtime = match this
            .prepare_session_runtime(
                data_dir,
                &context,
                run_content,
                OutputFormat::StreamJson,
                true,
            )
            .await
        {
            Ok(runtime) => runtime,
            Err(error) => {
                drop(crate::cli::serve::emit_startup_error(&error));
                return Err(error);
            },
        };
        let resumed = matches!(context.run_mode, RunMode::Resume { .. });
        crate::cli::serve::run(&mut runtime, resumed).await
    }

    fn validate_serve_options(&self) -> anyhow::Result<()> {
        let invalid = [
            (self.prompt.is_some(), "prompt"),
            (self.fail_on_error, "--fail-on-error"),
            (self.resume.is_some(), "--resume"),
            (self.read_only, "--read-only"),
            (self.reuse_last_request, "--reuse-last-request"),
            (self.fork.is_some(), "--fork"),
            (self.no_session, "--no-session"),
        ]
        .into_iter()
        .filter_map(|(present, option)| present.then_some(option))
        .collect::<Vec<_>>();
        if invalid.is_empty() {
            return Ok(());
        }
        Err(crate::cli::CliUsageError::new(format!(
            "Invalid serve options: {} cannot be used with 'serve'; use --session <UUID|new>",
            invalid.join(", ")
        ))
        .into())
    }

    fn serve_args(&self, command: &crate::cli::ServeCommand) -> anyhow::Result<Self> {
        if !command.stdio {
            return Err(crate::cli::CliUsageError::new(
                "cake serve requires --stdio; only the stdio transport is supported in this version",
            )
            .into());
        }
        let mut args = self.clone();
        args.command = None;
        args.no_gate |= command.flags.no_gate;
        args.trust_project |= command.flags.trust_project;
        args.no_project_config |= command.flags.no_project_config;
        args.prompt = None;
        args.output_format = OutputFormat::StreamJson;
        args.fail_on_error = false;
        args.no_session = false;
        args.fork = None;
        args.read_only = false;
        args.reuse_last_request = false;
        match command.session.as_str() {
            "new" => args.resume = None,
            value => {
                uuid::Uuid::parse_str(value).map_err(|_error| {
                    crate::cli::CliUsageError::new(format!(
                        "Invalid serve session '{value}'. Expected 'new' or a session UUID."
                    ))
                })?;
                args.resume = Some(value.to_string());
            },
        }
        args.no_tools |= command.no_tools;
        args.no_skills |= command.no_skills;
        if let Some(path) = &command.output_schema {
            args.output_schema = Some(path.clone());
        }
        args.add_dir.extend(command.add_dir.iter().cloned());
        Ok(args)
    }

    /// Restore SIGTERM's default termination now that the agent turn is
    /// over and the graceful-interrupt listener is no longer needed.
    ///
    /// Tokio's SIGTERM handler stays registered for the process lifetime,
    /// so without this a SIGTERM arriving during output rendering or
    /// teardown would be swallowed instead of terminating the process. On
    /// non-Unix there is no SIGTERM to restore.
    fn restore_post_turn_signal_state() {
        #[cfg(unix)]
        {
            // SAFETY: setting our own process's SIGTERM disposition is a
            // single libc call with no shared-state or aliasing concerns.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
            }
        }
    }

    /// Handle a user interrupt (Ctrl-C or SIGTERM) during an agent turn.
    ///
    /// Reports `idle`, resumes the invocation lifecycle with an `Interrupted`
    /// outcome, and returns an `Interrupted` error that `main()` maps to exit
    /// code 130. Resuming rather than starting over lets an interrupt that
    /// lands during `SessionEnd` retry the killed dispatch. Worktree cleanup
    /// is handled by [`WorktreeGuard`]'s `Drop`.
    async fn handle_interrupt(
        lifecycle: &mut InvocationLifecycle,
        client: &mut Agent,
        hook_runner: Option<&Arc<HookRunner>>,
        turn_start: Instant,
    ) -> anyhow::Result<TurnResult> {
        let _second_interrupt = tokio::spawn(async {
            InterruptListeners::install().wait().await;
            std::process::exit(exit_code::code::INTERRUPTED.into());
        });

        program_status::report(State::Idle, Some("Interrupted by user"));

        match lifecycle
            .finish(
                client,
                hook_runner,
                InvocationOutcome::Interrupted {
                    duration_ms: elapsed_ms(turn_start),
                },
            )
            .await
        {
            Err(error) => Err(error),
            Ok(_) => Err(anyhow::anyhow!(
                "interrupted invocation produced a turn result"
            )),
        }
    }
}

/// Error returned when the user interrupts a run with Ctrl-C.
///
/// `main()` maps this to exit code 130 instead of classifying it through
/// the normal error pipeline.
#[derive(Debug)]
pub(crate) struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Interrupted by user")
    }
}

impl std::error::Error for Interrupted {}

/// The interruption listeners for an agent turn.
///
/// Tokio registers a signal's OS handler on the first poll of the listener it
/// returns, not when the future is created. Installing both listeners before
/// the turn starts keeps an interrupt that lands during the turn's startup on
/// the graceful path -- it closes the task with an interrupted `TaskComplete`
/// record -- instead of taking the default disposition, which exits without
/// one.
pub(crate) struct InterruptListeners {
    #[cfg(unix)]
    sigint: Option<Signal>,
    #[cfg(unix)]
    sigterm: Option<Signal>,
}

impl InterruptListeners {
    /// Install the OS handlers now, before the agent turn can start.
    pub(crate) fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                sigint: signal(SignalKind::interrupt()).ok(),
                sigterm: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// Wait for an interruption signal.
    ///
    /// Resolves on Ctrl-C (SIGINT) and, on Unix, also on SIGTERM, so
    /// supervisors that cancel cake with SIGTERM (such as the cake-repl
    /// runner) take the same graceful interruption path as Ctrl-C.
    pub(crate) async fn wait(&mut self) {
        #[cfg(unix)]
        {
            match (&mut self.sigint, &mut self.sigterm) {
                (Some(sigint), Some(sigterm)) => {
                    tokio::select! {
                        biased;
                        _ = sigint.recv() => {}
                        _ = sigterm.recv() => {}
                    }
                },
                (Some(sigint), None) => {
                    sigint.recv().await;
                },
                (None, Some(sigterm)) => {
                    sigterm.recv().await;
                },
                (None, None) => {
                    let _ = tokio::signal::ctrl_c().await.ok();
                },
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await.ok();
        }
    }
}

/// RAII guard that ensures a git worktree is cleaned up on early-exit paths.
///
/// `Active` owns the worktree and the directory to restore. On drop it
/// restores that directory, then removes the worktree if it has no changes.
/// `Inactive` is the no-worktree run. This covers early failures, Ctrl-C
/// interrupts, and normal completion, so callers never manually clean up.
enum WorktreeGuard {
    Inactive,
    Active {
        worktree: worktree::Worktree,
        original_dir: PathBuf,
    },
}

impl WorktreeGuard {
    fn new(inner: Option<worktree::Worktree>, original_dir: PathBuf) -> Self {
        inner.map_or(Self::Inactive, |worktree| Self::Active {
            worktree,
            original_dir,
        })
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let Self::Active {
            worktree,
            original_dir,
        } = self
        else {
            return;
        };

        if let Err(e) = std::env::set_current_dir(&original_dir) {
            tracing::warn!(
                "Failed to restore original directory '{}': {e}",
                original_dir.display()
            );
        }

        match worktree::has_changes(&worktree.path) {
            Ok(false) => {
                eprintln!("No changes in worktree '{}', removing.", worktree.name);
                if let Err(e) = worktree::remove(original_dir, &worktree.name, false) {
                    tracing::warn!("Failed to clean up worktree '{}': {e}", worktree.name);
                }
            },
            Ok(true) => {
                eprintln!(
                    "Worktree '{}' has changes, keeping at {}",
                    worktree.name,
                    worktree.path.display()
                );
            },
            Err(e) => {
                eprintln!(
                    "Could not determine state of worktree '{}', keeping at {}: {e}",
                    worktree.name,
                    worktree.path.display()
                );
            },
        }
    }
}

fn finish_run(result: anyhow::Result<()>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::from(exit_code::code::SUCCESS),
        Err(error) if CliOutputSink::is_closed_output(&error) => {
            std::process::ExitCode::from(exit_code::code::SUCCESS)
        },
        Err(error) if error.is::<Interrupted>() => {
            std::process::ExitCode::from(exit_code::code::INTERRUPTED)
        },
        Err(error) => {
            CliOutputSink::write_error(&error);
            exit_code::classify(&error)
        },
    }
}

fn tls_prompt_enabled(output_format: OutputFormat) -> bool {
    output_format == OutputFormat::Text
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
}

fn schema_command_exit(args: &CodingAssistant) -> Option<std::process::ExitCode> {
    let Commands::Schema(command) = args.command.as_ref()? else {
        return None;
    };
    let result = args
        .validate_subcommand_options()
        .and_then(|()| command.run_embedded());
    Some(finish_run(result))
}

async fn run_cli(args: CodingAssistant) -> std::process::ExitCode {
    crate::clients::set_interactive_trust(
        tls_prompt_enabled(args.output_format)
            && !matches!(args.command.as_ref(), Some(Commands::Serve(_))),
    );

    let data_dir = match DataDir::new() {
        Ok(d) => d,
        Err(e) => {
            CliOutputSink::write_error(&e);
            return exit_code::classify(&e);
        },
    };

    if let Err(error) = crate::clients::validate_tls_environment() {
        CliOutputSink::write_error(&error);
        return std::process::ExitCode::from(exit_code::code::INPUT_ERROR);
    }

    _ = logger::configure(&data_dir.get_cache_dir());

    info!("data dir: {}", data_dir.get_cache_dir().display());

    let flags = args.project_flags();
    let options = CommandRunOptions {
        no_gate: flags.no_gate,
        model: args.model.as_deref(),
        profile: args.profile.as_deref(),
        output_format: args.output_format,
        project_config_mode: match args.resolve_project_config_mode(flags) {
            Ok(mode) => mode,
            Err(error) => return finish_run(Err(error.into())),
        },
    };
    finish_run(Box::pin(args.run(&data_dir, &options)).await)
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args = match CodingAssistant::try_parse() {
        Ok(a) => a,
        Err(e) => {
            #[expect(
                clippy::unused_result_ok,
                reason = "best-effort error printing; we already exit non-zero"
            )]
            e.print().ok();
            let exit = if e.exit_code() == 0 {
                std::process::ExitCode::from(exit_code::code::SUCCESS)
            } else {
                std::process::ExitCode::from(exit_code::code::INPUT_ERROR)
            };
            return exit;
        },
    };

    if let Some(exit) = schema_command_exit(&args) {
        return exit;
    }
    Box::pin(run_cli(args)).await
}
