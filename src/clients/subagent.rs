//! Immutable agent environment blueprint and session-scoped subagent runtime.
//!
//! A session resolves its model, prompt inputs, tool context, extensions,
//! limits, compaction policy, hooks, and data directory once into an
//! [`AgentBlueprint`]. The blueprint constructs every agent in the session,
//! including in-process children, while [`SubagentRuntime`] owns the
//! session's live-run bookkeeping and teardown.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use uuid::Uuid;

use crate::OutputFormat;
use crate::clients::Agent;
use crate::clients::agent_observer::StreamSink;
use crate::clients::mcp::{McpRuntime, McpServer};
use crate::clients::tools::{
    SUBAGENT_NAME, SUBAGENT_SESSION_NAME, SandboxPolicy, ToolContext, ToolError, is_delegation_tool,
};
use crate::config::blob_store::ContentId;
use crate::config::session::SessionWriterState;
use crate::config::settings::{
    CompactionPolicy, LoadedSettings, ResolvedImagePolicy, ResolvedLimits, SkillSettings,
};
use crate::config::skills::Skill;
use crate::config::subagents::{
    ResolvedSubagentDefinition, ResolvedSubagentsSettings, SubagentSandbox, SubagentSelection,
};
use crate::config::toolbox::ToolboxTool;
use crate::config::trust::HookFileSource;
use crate::config::{
    AgentsFile, DataDir, ModelConfig, ModelDefinition, ProxyRoute, ResolvedModelConfig, Session,
    SessionWriter, SkillCatalog, SkillCatalogBudget,
};
use crate::hooks::{HookContext, HookRunner};
use crate::prompts::{SUBAGENT_PREAMBLE, build_initial_prompt_messages_with_mcp};
use crate::session_telemetry::{
    ProviderIdentityTelemetry, SessionTelemetryHandle, SessionTelemetryRecord,
    SessionTelemetryRunMode, SessionTelemetryWriter, SubagentFinishTelemetry, SubagentRunTelemetry,
};
use crate::text::utf8_head;
use crate::types::compaction::MessageOrigin;
use crate::types::session::{
    FunctionCallOutputData, MessageData, SubagentFinishData, SubagentStartData, TaskCompleteSubtype,
};
use crate::types::{
    CutOffError, LimitExceededError, ProviderIdentity, Role, SessionLineage, SessionRecord,
    StreamRecord, TaskOutcome, Timestamp,
};

/// Resolved prompt inputs for one session.
#[derive(Clone)]
pub struct PromptEnvironment {
    /// Working directory the prompt describes.
    pub working_dir: PathBuf,
    /// Cake configuration directory.
    pub config_dir: PathBuf,
    /// Explicit `--system-prompt` file, when given.
    pub cli_system_prompt: Option<PathBuf>,
    /// Settings-selected system prompt file, when configured.
    pub settings_system_prompt: Option<PathBuf>,
    /// Discovered `AGENTS.md` instruction files.
    pub agents_files: Vec<AgentsFile>,
    /// Discovered skill catalog.
    pub skill_catalog: SkillCatalog,
    /// Effective skill selection and budget settings.
    pub skill_settings: SkillSettings,
    /// Whether the runtime-context Developer message is included.
    pub include_runtime_context: bool,
    /// Whether project-provided prompt content is included.
    pub include_project_prompt: bool,
}

/// Resolved automatic compaction inputs applied to every agent in the session.
#[derive(Clone)]
pub struct ResolvedCompaction {
    /// Policy after model-window applicability is applied.
    pub policy: CompactionPolicy,
    /// Separate summarizer configuration, when resolved.
    pub summarizer: Option<ResolvedModelConfig>,
    /// Loaded custom summary instructions, when configured.
    pub summary_instructions: Option<String>,
}

/// Shared hook configuration reused for agents with their own hook contexts.
#[derive(Clone)]
pub struct SharedHookConfig {
    /// Project-scoped hook files captured from the trust snapshot.
    pub project_sources: Vec<HookFileSource>,
    /// Per-hook stdout/stderr byte cap.
    pub output_limit: Option<usize>,
    /// Whether hooks run for this session.
    pub enabled: bool,
}

impl SharedHookConfig {
    /// Load the configured hooks and bind them to one agent's hook context.
    ///
    /// # Errors
    ///
    /// Returns an error when a hooks file is unreadable or malformed.
    pub fn runner(&self, context: HookContext) -> anyhow::Result<Option<Arc<HookRunner>>> {
        if !self.enabled {
            return Ok(None);
        }
        let global_hooks = crate::config::config_dir().join("cake").join("hooks.json");
        let hooks = crate::config::HooksLoader::load_with_project_sources(
            Some(&global_hooks),
            &self.project_sources,
        )?;
        if hooks.is_empty() {
            return Ok(None);
        }
        Ok(Some(Arc::new(
            HookRunner::new(hooks, context).with_output_limit(self.output_limit),
        )))
    }
}

/// Immutable resolved environment shared by every agent in one session.
pub struct AgentBlueprint {
    resolved: ResolvedModelConfig,
    model_config_name: String,
    prompt: PromptEnvironment,
    tool_context: Arc<ToolContext>,
    limits: ResolvedLimits,
    image_policy: ResolvedImagePolicy,
    compaction: ResolvedCompaction,
    toolbox_tools: Vec<ToolboxTool>,
    mcp_servers: Vec<McpServer>,
    mcp_runtime: Option<Arc<McpRuntime>>,
    tools_enabled: Option<Vec<String>>,
    skill_locations: Arc<HashMap<PathBuf, Skill>>,
    hooks: SharedHookConfig,
    data_dir: DataDir,
    persists_session: bool,
    subagents: ResolvedSubagentsSettings,
    model_definitions: HashMap<String, ModelDefinition>,
    proxy: Option<ProxyRoute>,
}

/// Resolved inputs for [`AgentBlueprint::new`].
pub struct AgentBlueprintParts {
    /// Conversation model configuration and credential.
    pub resolved: ResolvedModelConfig,
    /// Resolved `[[models]]` entry name.
    pub model_config_name: String,
    /// Prompt construction inputs.
    pub prompt: PromptEnvironment,
    /// Source of truth for tool grants, sandbox policy, and gates.
    pub tool_context: Arc<ToolContext>,
    /// Agent-loop and tool limits.
    pub limits: ResolvedLimits,
    /// Per-request image budgets.
    pub image_policy: ResolvedImagePolicy,
    /// Resolved automatic compaction configuration.
    pub compaction: ResolvedCompaction,
    /// Discovered toolbox tools.
    pub toolbox_tools: Vec<ToolboxTool>,
    /// Connected MCP servers.
    pub mcp_servers: Vec<McpServer>,
    /// Shared MCP runtime for deferred servers.
    pub mcp_runtime: Option<Arc<McpRuntime>>,
    /// Exact registered tool selection, when narrowed.
    pub tools_enabled: Option<Vec<String>>,
    /// Shared hook configuration.
    pub hooks: SharedHookConfig,
    /// Session data directory.
    pub data_dir: DataDir,
    /// Whether the session owner persists sessions to disk.
    pub persists_session: bool,
    /// Resolved `[subagents]` policy and named definitions.
    pub subagents: ResolvedSubagentsSettings,
    /// Configured `[[models]]` entries, used to resolve child models on demand.
    pub model_definitions: HashMap<String, ModelDefinition>,
    /// Effective `[proxy]` route applied to resolved child models.
    pub proxy: Option<ProxyRoute>,
}

/// Per-agent identity and nesting state for [`AgentBlueprint::build_agent`].
pub struct AgentIdentity {
    /// Session UUID the agent reads and writes.
    pub session_id: Uuid,
    /// Initial task UUID.
    pub task_id: Uuid,
    /// Nesting depth; the session owner is depth zero.
    pub depth: u32,
    /// Supervisor handle bound to this agent's own session.
    pub supervisor: Option<SubagentSupervisor>,
}

impl AgentBlueprint {
    /// Assemble an immutable blueprint from resolved session inputs.
    #[must_use]
    pub fn new(parts: AgentBlueprintParts) -> Self {
        let skill_locations = Arc::new(skill_locations(&parts.prompt.skill_catalog));
        Self {
            resolved: parts.resolved,
            model_config_name: parts.model_config_name,
            prompt: parts.prompt,
            tool_context: parts.tool_context,
            limits: parts.limits,
            image_policy: parts.image_policy,
            compaction: parts.compaction,
            toolbox_tools: parts.toolbox_tools,
            mcp_servers: parts.mcp_servers,
            mcp_runtime: parts.mcp_runtime,
            tools_enabled: parts.tools_enabled,
            skill_locations,
            hooks: parts.hooks,
            data_dir: parts.data_dir,
            persists_session: parts.persists_session,
            subagents: parts.subagents,
            model_definitions: parts.model_definitions,
            proxy: parts.proxy,
        }
    }

    /// Whether the session owner persists sessions, blobs, and telemetry.
    #[must_use]
    pub const fn persists_session(&self) -> bool {
        self.persists_session
    }

    /// Build one agent from this blueprint.
    ///
    /// Root and child agents share the resolved model, prompt inputs, tool
    /// context source, extensions, limits, and compaction policy. A child at
    /// depth greater than zero receives a fresh tool context derived from the
    /// parent's grants, sandbox policy, and gates.
    ///
    /// # Errors
    ///
    /// Returns an error when the resolved compaction policy or summarizer
    /// backend is invalid for the conversation model.
    pub fn build_agent(&self, identity: AgentIdentity) -> anyhow::Result<Agent> {
        let is_root = identity.depth == 0;
        let initial_messages = self.initial_prompt_messages_for(
            &self.resolved,
            &self.prompt.skill_catalog,
            &self.tool_context,
            self.tools_enabled.as_deref(),
            (is_root && self.subagents.enabled).then_some(&self.subagents),
        );
        let tool_context = if is_root {
            Arc::clone(&self.tool_context)
        } else {
            Arc::new(self.tool_context.for_child())
        };
        let mut agent = Agent::new(self.resolved.clone(), &initial_messages);
        if is_root && self.subagents.enabled {
            agent = agent.with_subagent_tool(&self.subagents);
        }
        let mut agent = agent
            .with_session_id(identity.session_id)
            .with_task_id(identity.task_id)
            .with_depth(identity.depth)
            .with_request_capture(identity.depth == 0 && self.persists_session)
            .with_subagent_supervisor(identity.supervisor)
            .with_model_config_name(self.model_config_name.clone())
            .with_tool_context(tool_context)
            .with_toolbox_tools(self.toolbox_tools.clone())
            .with_mcp_servers(self.mcp_servers.clone())
            .with_mcp_runtime(self.mcp_runtime.clone())
            .with_enabled_tools(self.tools_enabled.as_deref())
            .with_skill_locations((*self.skill_locations).clone())
            .with_image_policy(&self.image_policy)
            .with_limits(&self.limits);
        if identity.depth == 0 || self.persists_session {
            agent =
                agent.with_session_transcript_path(self.data_dir.session_path(identity.session_id));
        }
        if self.tool_context.gates.is_none() {
            agent = agent.without_bash_tools();
        }
        let agent = agent
            .with_compaction(self.compaction.policy, self.compaction.summarizer.clone())?
            .with_compaction_summary_instructions(self.compaction.summary_instructions.clone());
        Ok(agent)
    }

    /// Load hooks for one agent's hook context.
    ///
    /// # Errors
    ///
    /// Returns an error when a hooks file is unreadable or malformed.
    pub fn hook_runner(&self, context: HookContext) -> anyhow::Result<Option<Arc<HookRunner>>> {
        self.hooks.runner(context)
    }

    fn initial_prompt_messages_for(
        &self,
        resolved: &ResolvedModelConfig,
        skill_catalog: &SkillCatalog,
        tool_context: &ToolContext,
        enabled_tools: Option<&[String]>,
        subagents: Option<&ResolvedSubagentsSettings>,
    ) -> Vec<(Role, String)> {
        let skill_budget = SkillCatalogBudget::resolve(
            resolved.model_config.context_window,
            self.prompt.skill_settings.catalog_budget(),
            self.prompt.skill_settings.description_budget(),
        );
        build_initial_prompt_messages_with_mcp(
            &self.prompt.working_dir,
            &self.prompt.config_dir,
            self.prompt.cli_system_prompt.as_deref(),
            self.prompt.settings_system_prompt.as_deref(),
            &self.prompt.agents_files,
            skill_catalog,
            skill_budget,
            tool_context.sandbox_policy(),
            &self.toolbox_tools,
            &self.mcp_servers,
            self.mcp_runtime.as_deref(),
            enabled_tools,
            resolved.model_config.supports_images,
            self.prompt.include_runtime_context,
            self.prompt.include_project_prompt,
            subagents,
        )
    }

    fn resolve_child_target(
        &self,
        selection: SubagentSelection<'_>,
    ) -> Result<ChildTarget, ToolError> {
        let (definition_name, definition) = match selection {
            SubagentSelection::Unnamed => (None, None),
            SubagentSelection::Named { name, definition } => {
                (Some(name.to_string()), Some(definition.clone()))
            },
        };
        let (resolved, model_config_name) = self.child_model(definition.as_ref())?;
        let mut compaction = self.compaction.clone();
        if let Some(strategy) = definition
            .as_ref()
            .and_then(|item| item.compaction_strategy)
        {
            compaction.policy.strategy = strategy;
        }
        Ok(ChildTarget {
            definition_name,
            definition,
            resolved,
            model_config_name,
            compaction,
        })
    }

    fn child_model(
        &self,
        definition: Option<&ResolvedSubagentDefinition>,
    ) -> Result<(ResolvedModelConfig, String), ToolError> {
        let Some(model_name) = definition.and_then(|item| item.model.as_deref()) else {
            return Ok((self.resolved.clone(), self.model_config_name.clone()));
        };
        let Some(model) = self.model_definitions.get(model_name) else {
            return Err(ToolError::new(format!(
                "Subagent definition selects model '{model_name}', which is not configured in [[models]]."
            )));
        };
        let resolved = ResolvedModelConfig::resolve(model.to_model_config()).map_err(|error| {
            ToolError::new(format!(
                "Subagent definition cannot use model '{model_name}': {error:#}"
            ))
        })?;
        Ok((
            resolved.with_proxy(self.proxy.clone()),
            model_name.to_string(),
        ))
    }

    fn provider_identity_for(&self, model_config_name: &str) -> Option<ProviderIdentity> {
        let definition = self.model_definitions.get(model_config_name)?;
        crate::config::provider_identity::build(&definition.to_model_config(), model_config_name)
            .ok()
    }

    fn build_child_agent(&self, request: &ChildAgentRequest<'_>) -> anyhow::Result<Agent> {
        let definition = request.target.definition.as_ref();
        let parent_policy = request.parent_context.sandbox_policy();
        let requested_policy = definition
            .and_then(|item| item.sandbox)
            .map_or(parent_policy, subagent_sandbox_policy);
        let child_context = request
            .parent_context
            .for_child_with_policy(requested_policy);
        let child_tools = child_tool_allowlist(request.parent_tools, definition);
        let skill_catalog = child_skill_catalog(&self.prompt.skill_catalog, definition);
        let mut messages = self.initial_prompt_messages_for(
            &request.target.resolved,
            &skill_catalog,
            &child_context,
            Some(&child_tools),
            None,
        );
        let insert_at = usize::from(!messages.is_empty());
        messages.insert(insert_at, (Role::Developer, child_preamble(definition)));
        let child_has_gates = child_context.gates.is_some();
        let mut agent = Agent::new(request.target.resolved.clone(), &messages)
            .with_session_id(request.run_id)
            .with_task_id(request.task_id)
            .with_depth(request.depth)
            .with_request_capture(false)
            .with_subagent_supervisor(None)
            .with_model_config_name(request.target.model_config_name.clone())
            .with_enabled_tools(Some(&child_tools))
            .with_tool_context(Arc::new(child_context))
            .with_toolbox_tools(self.toolbox_tools.clone())
            .with_mcp_servers(self.mcp_servers.clone())
            .with_mcp_runtime(self.mcp_runtime.clone())
            .with_skill_locations(skill_locations(&skill_catalog))
            .with_image_policy(&self.image_policy)
            .with_limits(&self.limits);
        if self.persists_session {
            agent = agent.with_session_transcript_path(self.data_dir.session_path(request.run_id));
        }
        if !child_has_gates {
            agent = agent.without_bash_tools();
        }
        let agent = agent
            .with_compaction(
                request.target.compaction.policy,
                request.target.compaction.summarizer.clone(),
            )?
            .with_compaction_summary_instructions(
                request.target.compaction.summary_instructions.clone(),
            );
        Ok(agent)
    }
}

struct ChildTarget {
    definition_name: Option<String>,
    definition: Option<ResolvedSubagentDefinition>,
    resolved: ResolvedModelConfig,
    model_config_name: String,
    compaction: ResolvedCompaction,
}

struct ChildAgentRequest<'a> {
    run_id: Uuid,
    task_id: Uuid,
    depth: u32,
    target: &'a ChildTarget,
    parent_context: &'a ToolContext,
    parent_tools: &'a [String],
}

const fn subagent_sandbox_policy(sandbox: SubagentSandbox) -> SandboxPolicy {
    match sandbox {
        SubagentSandbox::ReadOnly => SandboxPolicy::ReadOnly,
        SubagentSandbox::WorkspaceWrite => SandboxPolicy::WorkspaceWrite,
        SubagentSandbox::WorkspaceWriteInteractive => SandboxPolicy::WorkspaceWriteInteractive,
        SubagentSandbox::DangerFullAccess => SandboxPolicy::DangerFullAccess,
    }
}

fn child_tool_allowlist(
    parent_tools: &[String],
    definition: Option<&ResolvedSubagentDefinition>,
) -> Vec<String> {
    let allowlist = definition.and_then(|item| item.tools.as_deref());
    parent_tools
        .iter()
        .filter(|name| !is_delegation_tool(name))
        .filter(|name| {
            allowlist.is_none_or(|allowed| allowed.iter().any(|allowed| allowed == *name))
        })
        .cloned()
        .collect()
}

fn child_skill_catalog(
    parent_catalog: &SkillCatalog,
    definition: Option<&ResolvedSubagentDefinition>,
) -> SkillCatalog {
    let mut catalog = parent_catalog.clone();
    if let Some(skills) = definition.and_then(|item| item.skills.as_deref()) {
        catalog.filter_to(skills);
    }
    catalog
}

fn child_preamble(definition: Option<&ResolvedSubagentDefinition>) -> String {
    let mut preamble = String::from(SUBAGENT_PREAMBLE);
    if let Some(instructions) = definition
        .and_then(|item| item.instructions.as_deref())
        .filter(|instructions| !instructions.trim().is_empty())
    {
        preamble.push_str("\n\n");
        preamble.push_str(instructions);
    }
    preamble
}

fn skill_locations(skill_catalog: &SkillCatalog) -> HashMap<PathBuf, Skill> {
    crate::concurrency::map_ordered(&skill_catalog.skills, |skill| {
        let location = skill
            .location
            .canonicalize()
            .unwrap_or_else(|_| skill.location.clone());
        (location, skill.clone())
    })
    .into_iter()
    .collect()
}

/// Start configured command-policy gates and attach them to a cloned tool context.
pub async fn resolve_gated_tool_context(
    tool_context: &Arc<ToolContext>,
    loaded: &LoadedSettings,
    conversation: &ModelConfig,
    no_gate: bool,
) -> Arc<ToolContext> {
    let pipeline = crate::gates::runtime::start(
        &loaded.gates,
        &loaded.judge,
        &loaded.models,
        Some(conversation),
        &tool_context.cwd,
        no_gate,
    )
    .await;
    let gates = match pipeline {
        Ok(pipeline) => Some(Arc::new(pipeline)),
        Err(error) => {
            eprintln!(
                "Bash and BashSession disabled: {error}. Run cake gates doctor or configure cake-safety-judge."
            );
            None
        },
    };
    Arc::new((**tool_context).clone().with_gates(gates))
}

/// Maximum retained terminal runs per session runtime. Older terminal runs are
/// evicted first; their child session `task_complete` and parent lifecycle
/// records remain on disk for later inspection.
const MAX_RETAINED_RUNS: usize = 256;

/// Maximum bytes of completion detail in one automatic model notification.
/// Longer results stay available through `SubagentSession wait`.
const MAX_NOTIFICATION_BYTES: usize = 2048;

/// How long an orderly teardown waits for cancelled children to record their
/// own terminal state before force-finalizing the remainder.
const CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `SubagentSession cancel` waits for a cancelled child to finish
/// before force-finalizing its parent-side terminal state.
const CANCEL_FORCE_TIMEOUT: Duration = Duration::from_secs(10);

/// Session-scoped owner of the blueprint and live child-run state.
pub struct SubagentRuntime {
    blueprint: Arc<AgentBlueprint>,
    state: Mutex<RuntimeState>,
    sinks: Mutex<LifecycleSinks>,
    revision: watch::Sender<u64>,
}

#[derive(Default)]
struct RuntimeState {
    runs: HashMap<Uuid, RunEntry>,
    /// Creation order of retained runs; oldest entries are trimmed first.
    order: Vec<Uuid>,
    /// Terminal runs whose outcome has not been delivered to the model.
    pending: VecDeque<Uuid>,
}

enum RunEntry {
    Live(LiveRun),
    Terminal(TerminalRun),
}

#[derive(Clone)]
struct RunMeta {
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    parent_tool_call_id: String,
    definition: Option<String>,
    depth: u32,
    started_at: Timestamp,
    telemetry: Option<SessionTelemetryHandle>,
}

struct LiveRun {
    meta: RunMeta,
    cancel: watch::Sender<bool>,
    started: Instant,
}

#[derive(Clone)]
struct TerminalRun {
    meta: RunMeta,
    outcome: TaskOutcome,
    duration_ms: u64,
    finished_at: Timestamp,
}

#[derive(Default)]
struct LifecycleSinks {
    stream: Option<StreamSink>,
    persist: Option<SessionWriter>,
    telemetry: Option<SessionTelemetryHandle>,
}

#[derive(Clone, Default)]
struct SinkSnapshot {
    stream: Option<StreamSink>,
    persist: Option<SessionWriter>,
    telemetry: Option<SessionTelemetryHandle>,
}

impl SubagentRuntime {
    /// Build the runtime that owns one session's blueprint and run state.
    #[must_use]
    pub fn new(blueprint: Arc<AgentBlueprint>) -> Arc<Self> {
        let (revision, _watcher) = watch::channel(0_u64);
        Arc::new(Self {
            blueprint,
            state: Mutex::new(RuntimeState::default()),
            sinks: Mutex::new(LifecycleSinks::default()),
            revision,
        })
    }

    /// Create a narrow supervisor handle bound to one parent session.
    #[must_use]
    pub fn handle(self: &Arc<Self>, parent_session_id: Uuid, depth: u32) -> SubagentSupervisor {
        SubagentSupervisor {
            runtime: Arc::downgrade(self),
            parent_session_id,
            depth,
        }
    }

    /// Install the parent stream sink for lifecycle records.
    pub fn set_stream_emitter(&self, stream: Option<StreamSink>) {
        self.lock_sinks().stream = stream;
    }

    /// Install the parent session writer for persisted lifecycle records.
    pub fn set_session_writer(&self, writer: Option<SessionWriter>) {
        self.lock_sinks().persist = writer;
    }

    /// Install the current invocation's telemetry handle for newly spawned
    /// runs.
    pub fn set_telemetry_handle(&self, telemetry: Option<SessionTelemetryHandle>) {
        self.lock_sinks().telemetry = telemetry;
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_sinks(&self) -> std::sync::MutexGuard<'_, LifecycleSinks> {
        self.sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn sink_snapshot(&self) -> SinkSnapshot {
        let sinks = self.lock_sinks();
        SinkSnapshot {
            stream: sinks.stream.clone(),
            persist: sinks.persist.clone(),
            telemetry: sinks.telemetry.clone(),
        }
    }

    fn bump_revision(&self) {
        let next = self.revision.borrow().wrapping_add(1);
        self.revision.send_replace(next);
    }

    /// Register a live child run and return its ID and cancellation receiver.
    fn register_live(&self, meta: RunMeta) -> (Uuid, watch::Receiver<bool>) {
        let run_id = Uuid::new_v4();
        let (cancel, receiver) = watch::channel(false);
        {
            let mut state = self.lock_state();
            state.order.push(run_id);
            state.runs.insert(
                run_id,
                RunEntry::Live(LiveRun {
                    meta,
                    cancel,
                    started: Instant::now(),
                }),
            );
        }
        self.bump_revision();
        (run_id, receiver)
    }

    /// Record one finished child run. The first terminal outcome wins; a late
    /// finish after cancellation or forced teardown is ignored.
    fn finish_run(&self, run_id: Uuid, outcome: TaskOutcome, duration_ms: u64) {
        let terminal = {
            let mut state = self.lock_state();
            let Some(entry) = state.runs.remove(&run_id) else {
                return;
            };
            let RunEntry::Live(live) = entry else {
                state.runs.insert(run_id, entry);
                return;
            };
            let terminal = TerminalRun {
                meta: live.meta,
                outcome,
                duration_ms,
                finished_at: Timestamp::now(),
            };
            state
                .runs
                .insert(run_id, RunEntry::Terminal(terminal.clone()));
            if !state.pending.contains(&run_id) {
                state.pending.push_back(run_id);
            }
            trim_retained_runs(&mut state);
            drop(state);
            terminal
        };
        self.bump_revision();
        self.emit_finish(run_id, &terminal);
        tracing::debug!(
            target: "cake::subagent",
            run_id = %run_id,
            parent_session_id = %terminal.meta.parent_session_id,
            parent_task_id = %terminal.meta.parent_task_id,
            depth = terminal.meta.depth,
            outcome = terminal.outcome.status_label(),
            "recorded subagent run completion"
        );
    }

    /// Cancel every live run and record its terminal state without waiting.
    ///
    /// Used only as the synchronous fallback when the owning runtime is
    /// dropped; orderly teardown awaits [`Self::cancel_all_and_wait`].
    pub fn shutdown(&self) {
        for (run_id, started) in self.live_runs() {
            self.signal_cancel(run_id);
            self.finish_run(run_id, TaskOutcome::Interrupted, duration_ms(started));
        }
    }

    /// Cancel every live child and wait for its terminal records.
    ///
    /// Children that do not stop within the drain window are force-finalized
    /// as interrupted so teardown always terminates.
    pub async fn cancel_all_and_wait(&self) {
        let live = self.live_runs();
        if live.is_empty() {
            return;
        }
        let mut receiver = self.revision.subscribe();
        for (run_id, _started) in &live {
            self.signal_cancel(*run_id);
        }
        let deadline = Instant::now() + CANCEL_DRAIN_TIMEOUT;
        loop {
            if self.live_runs().is_empty() {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if !matches!(
                tokio::time::timeout(remaining, receiver.changed()).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        for (run_id, started) in self.live_runs() {
            self.finish_run(run_id, TaskOutcome::Interrupted, duration_ms(started));
        }
    }

    fn signal_cancel(&self, run_id: Uuid) -> bool {
        let state = self.lock_state();
        match state.runs.get(&run_id) {
            Some(RunEntry::Live(live)) => {
                live.cancel.send_replace(true);
                true
            },
            _ => false,
        }
    }

    fn live_runs(&self) -> Vec<(Uuid, Instant)> {
        let mut live: Vec<(Uuid, Instant)> = self
            .lock_state()
            .runs
            .iter()
            .filter_map(|(run_id, entry)| match entry {
                RunEntry::Live(run) => Some((*run_id, run.started)),
                RunEntry::Terminal(_) => None,
            })
            .collect();
        live.sort_by_key(|(_, started)| *started);
        live
    }

    fn live_started(&self, run_id: Uuid) -> Option<Instant> {
        match self.lock_state().runs.get(&run_id) {
            Some(RunEntry::Live(run)) => Some(run.started),
            _ => None,
        }
    }

    fn terminal_snapshot(&self, run_id: Uuid) -> Option<TerminalRun> {
        match self.lock_state().runs.get(&run_id) {
            Some(RunEntry::Terminal(terminal)) => Some(terminal.clone()),
            _ => None,
        }
    }

    fn run_status(&self, parent_session_id: Uuid, run_id: Uuid) -> Option<RunStatus> {
        let state = self.lock_state();
        match state.runs.get(&run_id)? {
            RunEntry::Live(live) if live.meta.parent_session_id == parent_session_id => {
                Some(RunStatus::Live {
                    started: live.started,
                    definition: live.meta.definition.clone(),
                })
            },
            RunEntry::Terminal(terminal)
                if terminal.meta.parent_session_id == parent_session_id =>
            {
                Some(RunStatus::Terminal(Box::new(terminal.clone())))
            },
            _ => None,
        }
    }

    fn consume_pending(&self, run_id: Uuid) {
        self.lock_state()
            .pending
            .retain(|pending| *pending != run_id);
    }

    /// Take up to `limit` undelivered completion notifications for one parent
    /// session, consuming them as they are returned.
    pub(super) fn take_pending_notifications(
        &self,
        parent_session_id: Uuid,
        limit: usize,
    ) -> Vec<CompletionNotification> {
        let mut notifications = Vec::new();
        let mut state = self.lock_state();
        while notifications.len() < limit {
            let Some(run_id) = state.pending.pop_front() else {
                break;
            };
            let Some(RunEntry::Terminal(terminal)) = state.runs.get(&run_id) else {
                continue;
            };
            if terminal.meta.parent_session_id != parent_session_id {
                continue;
            }
            notifications.push(CompletionNotification::from_terminal(run_id, terminal));
        }
        drop(state);
        notifications
    }

    async fn wait_for_terminal(&self, run_id: Uuid, timeout: Duration) -> bool {
        let mut receiver = self.revision.subscribe();
        let deadline = Instant::now() + timeout;
        loop {
            if self.terminal_snapshot(run_id).is_some() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return self.terminal_snapshot(run_id).is_some();
            }
            if !matches!(
                tokio::time::timeout(remaining, receiver.changed()).await,
                Ok(Ok(()))
            ) {
                return self.terminal_snapshot(run_id).is_some();
            }
        }
    }

    fn emit_start(&self, run_id: Uuid, meta: &RunMeta) {
        let record = StreamRecord::SubagentStart(SubagentStartData {
            session_id: meta.parent_session_id.to_string(),
            task_id: meta.parent_task_id.to_string(),
            run_id: run_id.to_string(),
            definition: meta.definition.clone(),
            parent_tool_call_id: meta.parent_tool_call_id.clone(),
            timestamp: meta.started_at,
        });
        self.emit_sinks(&record);
        if let Some(telemetry) = &meta.telemetry {
            telemetry.append(&SessionTelemetryRecord::SubagentStart {
                session_id: telemetry.context.session_id.clone(),
                invocation_id: telemetry.context.invocation_id.clone(),
                timestamp: meta.started_at,
                subagent: SubagentRunTelemetry {
                    run_id: run_id.to_string(),
                    task_id: meta.parent_task_id.to_string(),
                    definition: meta.definition.clone(),
                    parent_tool_call_id: Some(meta.parent_tool_call_id.clone()),
                },
            });
        }
    }

    fn emit_finish(&self, run_id: Uuid, terminal: &TerminalRun) {
        let meta = &terminal.meta;
        let subtype = terminal.outcome.subtype();
        let error = terminal.outcome.error_summary().map(str::to_owned);
        let record = StreamRecord::SubagentFinish(SubagentFinishData {
            session_id: meta.parent_session_id.to_string(),
            task_id: meta.parent_task_id.to_string(),
            run_id: run_id.to_string(),
            definition: meta.definition.clone(),
            parent_tool_call_id: meta.parent_tool_call_id.clone(),
            outcome: subtype,
            error: error.clone(),
            duration_ms: terminal.duration_ms,
            timestamp: terminal.finished_at,
        });
        self.emit_sinks(&record);
        if let Some(telemetry) = &meta.telemetry {
            telemetry.append(&SessionTelemetryRecord::SubagentFinish {
                session_id: telemetry.context.session_id.clone(),
                invocation_id: telemetry.context.invocation_id.clone(),
                timestamp: terminal.finished_at,
                subagent: SubagentFinishTelemetry {
                    run: SubagentRunTelemetry {
                        run_id: run_id.to_string(),
                        task_id: meta.parent_task_id.to_string(),
                        definition: meta.definition.clone(),
                        parent_tool_call_id: Some(meta.parent_tool_call_id.clone()),
                    },
                    outcome: subtype,
                    error,
                    duration_ms: terminal.duration_ms,
                },
            });
        }
    }

    fn emit_sinks(&self, record: &StreamRecord) {
        let sinks = self.sink_snapshot();
        if let Some(writer) = &sinks.persist {
            let session_record = SessionRecord::from(record.clone());
            if let Err(error) = writer.append_record(&session_record) {
                tracing::warn!(
                    target: "cake",
                    error = %error,
                    "Failed to append subagent lifecycle record"
                );
            }
        }
        if let Some(stream) = &sinks.stream
            && let Err(error) = stream.emit(record)
        {
            tracing::warn!(
                target: "cake",
                error = %error,
                "Failed to stream subagent lifecycle record"
            );
        }
    }

    fn status_run(&self, parent_session_id: Uuid, run_id: Uuid) -> Result<String, ToolError> {
        let status = self
            .run_status(parent_session_id, run_id)
            .ok_or_else(|| unknown_run(run_id))?;
        Ok(render_status(run_id, &status))
    }

    fn observe_wait(&self, parent_session_id: Uuid, run_id: Uuid) -> Result<RunStatus, ToolError> {
        let mut state = self.lock_state();
        let status = match state.runs.get(&run_id) {
            Some(RunEntry::Live(live)) if live.meta.parent_session_id == parent_session_id => {
                RunStatus::Live {
                    started: live.started,
                    definition: live.meta.definition.clone(),
                }
            },
            Some(RunEntry::Terminal(terminal))
                if terminal.meta.parent_session_id == parent_session_id =>
            {
                RunStatus::Terminal(Box::new(terminal.clone()))
            },
            _ => return Err(unknown_run(run_id)),
        };
        if matches!(status, RunStatus::Terminal(_)) {
            state.pending.retain(|pending| *pending != run_id);
        }
        drop(state);
        Ok(status)
    }

    async fn wait_run(
        &self,
        parent_session_id: Uuid,
        run_id: Uuid,
        timeout: Duration,
    ) -> Result<String, ToolError> {
        self.run_status(parent_session_id, run_id)
            .ok_or_else(|| unknown_run(run_id))?;
        if !timeout.is_zero() {
            self.wait_for_terminal(run_id, timeout).await;
        }
        let status = self.observe_wait(parent_session_id, run_id)?;
        Ok(render_status(run_id, &status))
    }

    async fn cancel_run(&self, parent_session_id: Uuid, run_id: Uuid) -> Result<String, ToolError> {
        let status = self
            .run_status(parent_session_id, run_id)
            .ok_or_else(|| unknown_run(run_id))?;
        if matches!(status, RunStatus::Terminal(_)) {
            self.consume_pending(run_id);
            return Ok(render_status(run_id, &status));
        }
        self.signal_cancel(run_id);
        if !self.wait_for_terminal(run_id, CANCEL_FORCE_TIMEOUT).await {
            let started = self.live_started(run_id).unwrap_or_else(Instant::now);
            self.finish_run(run_id, TaskOutcome::Interrupted, duration_ms(started));
        }
        self.consume_pending(run_id);
        let terminal = self
            .terminal_snapshot(run_id)
            .ok_or_else(|| unknown_run(run_id))?;
        Ok(render_terminal_status(run_id, &terminal))
    }

    fn list_runs(&self, parent_session_id: Uuid) -> String {
        let state = self.lock_state();
        let lines: Vec<String> = state
            .order
            .iter()
            .filter_map(|run_id| list_line(&state, parent_session_id, *run_id))
            .collect();
        drop(state);
        if lines.is_empty() {
            "No subagent runs in this session.".to_string()
        } else {
            lines.join("\n")
        }
    }

    /// Reconcile recorded child runs when resuming a persisted parent session.
    ///
    /// Parent lifecycle records name every run, child sessions supply their
    /// recorded `task_complete` outcome and result, and delivery markers in
    /// the parent transcript suppress duplicate notifications. Runs without a
    /// recorded outcome are surfaced as interrupted without being relaunched.
    pub fn reconcile_resumed(
        &self,
        parent_session_id: Uuid,
        records: &[SessionRecord],
        data_dir: &DataDir,
    ) {
        if records.is_empty() {
            return;
        }
        let children = discover_child_outcomes(parent_session_id, data_dir);
        let delivered = scan_delivery_markers(records, data_dir, parent_session_id);
        let recovered = collect_recovered_runs(parent_session_id, records, &children, &delivered);
        {
            let mut state = self.lock_state();
            for run in recovered {
                state.order.push(run.run_id);
                state
                    .runs
                    .insert(run.run_id, RunEntry::Terminal(run.terminal));
                if !run.delivered {
                    state.pending.push_back(run.run_id);
                }
            }
            trim_retained_runs(&mut state);
            drop(state);
        }
        self.bump_revision();
    }
}

fn trim_retained_runs(state: &mut RuntimeState) {
    let mut terminal_count = state
        .runs
        .values()
        .filter(|entry| matches!(entry, RunEntry::Terminal(_)))
        .count();
    if terminal_count <= MAX_RETAINED_RUNS {
        return;
    }
    let mut index = 0;
    while terminal_count > MAX_RETAINED_RUNS && index < state.order.len() {
        let run_id = state.order[index];
        if matches!(state.runs.get(&run_id), Some(RunEntry::Terminal(_))) {
            state.order.remove(index);
            state.runs.remove(&run_id);
            state.pending.retain(|pending| *pending != run_id);
            terminal_count -= 1;
        } else {
            index += 1;
        }
    }
}

fn list_line(state: &RuntimeState, parent_session_id: Uuid, run_id: Uuid) -> Option<String> {
    let entry = state.runs.get(&run_id)?;
    let (meta, status) = match entry {
        RunEntry::Live(live) => (&live.meta, "running".to_string()),
        RunEntry::Terminal(terminal) => {
            (&terminal.meta, terminal.outcome.status_label().to_string())
        },
    };
    if meta.parent_session_id != parent_session_id {
        return None;
    }
    Some(format!(
        "{run_id} | {} | {status}",
        meta.definition.as_deref().unwrap_or("unnamed")
    ))
}

/// One retained or terminal run view used by `SubagentSession` actions.
enum RunStatus {
    Live {
        started: Instant,
        definition: Option<String>,
    },
    Terminal(Box<TerminalRun>),
}

/// One queued completion notification ready for model delivery.
pub(super) struct CompletionNotification {
    run_id: Uuid,
    definition: Option<String>,
    outcome_label: &'static str,
    duration_ms: u64,
    detail: String,
}

impl CompletionNotification {
    fn from_terminal(run_id: Uuid, terminal: &TerminalRun) -> Self {
        Self {
            run_id,
            definition: terminal.meta.definition.clone(),
            outcome_label: terminal.outcome.status_label(),
            duration_ms: terminal.duration_ms,
            detail: outcome_detail(&terminal.outcome),
        }
    }

    /// Render the bounded developer notification appended before the next
    /// model request.
    #[must_use]
    pub(super) fn render(&self) -> String {
        let header = format!(
            "[Subagent completion] run_id: {}; definition: {}; outcome: {}; duration_ms: {}",
            self.run_id,
            self.definition.as_deref().unwrap_or("unnamed"),
            self.outcome_label,
            self.duration_ms
        );
        let budget = MAX_NOTIFICATION_BYTES.saturating_sub(header.len() + 1);
        let detail = self.bounded_detail(budget);
        if detail.is_empty() {
            header
        } else {
            format!("{header}\n{detail}")
        }
    }

    fn bounded_detail(&self, budget: usize) -> String {
        if self.detail.len() <= budget {
            return self.detail.clone();
        }
        let hint = format!(
            "... [truncated; call SubagentSession wait with run_id {} for the full result]",
            self.run_id
        );
        let keep = budget.saturating_sub(hint.len() + 1);
        if keep == 0 {
            return String::new();
        }
        format!("{}\n{hint}", utf8_head(&self.detail, keep))
    }
}

fn unknown_run(run_id: Uuid) -> ToolError {
    ToolError::new(format!(
        "Unknown subagent run '{run_id}'. Use SubagentSession list to see runs started in this session."
    ))
}

fn run_header(run_id: Uuid, definition: Option<&str>, label: &str) -> String {
    format!(
        "Subagent run {run_id} (definition: {}): status {label}",
        definition.unwrap_or("unnamed")
    )
}

fn outcome_detail(outcome: &TaskOutcome) -> String {
    match outcome {
        TaskOutcome::Success { result } => result.clone().unwrap_or_default(),
        TaskOutcome::LimitExceeded { detail, result, .. } => match result {
            Some(result) if !result.is_empty() => format!("{detail}\n\nPartial result:\n{result}"),
            _ => detail.clone(),
        },
        TaskOutcome::Interrupted => "Subagent run was cancelled.".to_string(),
        other => other
            .error_summary()
            .unwrap_or("Subagent run ended without a result.")
            .to_string(),
    }
}

fn render_terminal_status(run_id: Uuid, terminal: &TerminalRun) -> String {
    let header = format!(
        "{} (duration_ms: {})",
        run_header(
            run_id,
            terminal.meta.definition.as_deref(),
            terminal.outcome.status_label()
        ),
        terminal.duration_ms
    );
    let detail = outcome_detail(&terminal.outcome);
    if detail.is_empty() {
        header
    } else {
        format!("{header}\n{detail}")
    }
}

fn render_status(run_id: Uuid, status: &RunStatus) -> String {
    match status {
        RunStatus::Live {
            started,
            definition,
        } => format!(
            "{} (duration_ms: {})\nUse SubagentSession wait or cancel with run_id {run_id} to manage the run; completion notifications arrive automatically before the next model request.",
            run_header(run_id, definition.as_deref(), "running"),
            duration_ms(*started)
        ),
        RunStatus::Terminal(terminal) => render_terminal_status(run_id, terminal),
    }
}

fn render_sync_result(terminal: &TerminalRun) -> Result<String, ToolError> {
    match &terminal.outcome {
        TaskOutcome::Success { result } => Ok(result.clone().unwrap_or_default()),
        TaskOutcome::Interrupted => Err(ToolError::new("Subagent run was cancelled.")),
        other => Err(ToolError::new(format!(
            "Subagent run failed: {}",
            outcome_detail(other)
        ))),
    }
}

fn running_handle(run_id: Uuid, definition: Option<&str>) -> String {
    format!(
        "Subagent run {run_id} (definition: {}) is running. Use SubagentSession with action \"status\", \"wait\", \"cancel\", or \"list\" and run_id {run_id} to manage it; its completion notification arrives before the next model request.",
        definition.unwrap_or("unnamed")
    )
}

struct RecoveredRun {
    run_id: Uuid,
    terminal: TerminalRun,
    delivered: bool,
}

fn collect_recovered_runs(
    parent_session_id: Uuid,
    records: &[SessionRecord],
    children: &HashMap<Uuid, ChildOutcome>,
    delivered: &HashSet<Uuid>,
) -> Vec<RecoveredRun> {
    let (order, starts, finishes) = recorded_run_order(records);
    let mut runs = Vec::new();
    for run_id in order {
        let start = starts.get(&run_id);
        let finish = finishes.get(&run_id);
        let child = children.get(&run_id);
        let Some(meta) = recovered_meta(parent_session_id, start, finish, child) else {
            continue;
        };
        let outcome = resolve_recovered_outcome(child, finish);
        let duration_ms = finish
            .map(|finish| finish.duration_ms)
            .or_else(|| child.map(|child| child.duration_ms))
            .unwrap_or(0);
        let finished_at = finish.map_or(meta.started_at, |finish| finish.timestamp);
        let delivered = delivered.contains(&run_id);
        runs.push(RecoveredRun {
            run_id,
            terminal: TerminalRun {
                meta,
                outcome,
                duration_ms,
                finished_at,
            },
            delivered,
        });
    }
    runs
}

fn recorded_run_order(
    records: &[SessionRecord],
) -> (
    Vec<Uuid>,
    HashMap<Uuid, SubagentStartData>,
    HashMap<Uuid, SubagentFinishData>,
) {
    let mut order = Vec::new();
    let mut starts = HashMap::new();
    let mut finishes = HashMap::new();
    for record in records {
        match record {
            SessionRecord::SubagentStart(data) => {
                if let Ok(run_id) = Uuid::parse_str(&data.run_id)
                    && let std::collections::hash_map::Entry::Vacant(entry) = starts.entry(run_id)
                {
                    order.push(run_id);
                    entry.insert(data.clone());
                }
            },
            SessionRecord::SubagentFinish(data) => {
                let Ok(run_id) = Uuid::parse_str(&data.run_id) else {
                    continue;
                };
                if !starts.contains_key(&run_id) && !order.contains(&run_id) {
                    order.push(run_id);
                }
                finishes.insert(run_id, data.clone());
            },
            _ => {},
        }
    }
    (order, starts, finishes)
}

fn recovered_meta(
    parent_session_id: Uuid,
    start: Option<&SubagentStartData>,
    finish: Option<&SubagentFinishData>,
    child: Option<&ChildOutcome>,
) -> Option<RunMeta> {
    let task_id = start
        .map(|start| start.task_id.as_str())
        .or_else(|| finish.map(|finish| finish.task_id.as_str()))?;
    let parent_task_id = Uuid::parse_str(task_id).unwrap_or_else(|_| Uuid::nil());
    let parent_tool_call_id = start
        .map(|start| start.parent_tool_call_id.clone())
        .or_else(|| finish.map(|finish| finish.parent_tool_call_id.clone()))
        .or_else(|| child.and_then(|child| child.parent_tool_call_id.clone()))?;
    let definition = start
        .and_then(|start| start.definition.clone())
        .or_else(|| finish.and_then(|finish| finish.definition.clone()))
        .or_else(|| child.and_then(|child| child.definition.clone()));
    let started_at = start
        .map(|start| start.timestamp)
        .or_else(|| finish.map(|finish| finish.timestamp))?;
    Some(RunMeta {
        parent_session_id,
        parent_task_id,
        parent_tool_call_id,
        definition,
        depth: 1,
        started_at,
        telemetry: None,
    })
}

fn resolve_recovered_outcome(
    child: Option<&ChildOutcome>,
    finish: Option<&SubagentFinishData>,
) -> TaskOutcome {
    match (child, finish) {
        (Some(child), None) => child.outcome.clone(),
        (Some(child), Some(finish))
            if finish.outcome == TaskCompleteSubtype::Success
                && matches!(child.outcome, TaskOutcome::Success { .. }) =>
        {
            child.outcome.clone()
        },
        (_, Some(finish)) => {
            TaskOutcome::from_status_and_error(finish.outcome, finish.error.clone())
        },
        (None, None) => TaskOutcome::Interrupted,
    }
}

struct ChildOutcome {
    outcome: TaskOutcome,
    duration_ms: u64,
    definition: Option<String>,
    parent_tool_call_id: Option<String>,
}

struct ChildHeader {
    parent_session_id: String,
    parent_tool_call_id: Option<String>,
    subagent: Option<String>,
}

fn discover_child_outcomes(parent_id: Uuid, data_dir: &DataDir) -> HashMap<Uuid, ChildOutcome> {
    let mut outcomes = HashMap::new();
    let parent = parent_id.to_string();
    let Ok(entries) = std::fs::read_dir(data_dir.sessions_dir()) else {
        return outcomes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(run_id) = session_uuid_from_path(&path) else {
            continue;
        };
        if run_id == parent_id {
            continue;
        }
        let Some(header) = read_child_header(&path, &parent) else {
            continue;
        };
        outcomes.insert(run_id, load_child_outcome(&path, &header));
    }
    outcomes
}

fn session_uuid_from_path(path: &Path) -> Option<Uuid> {
    let stem = path.file_stem()?.to_str()?;
    Uuid::parse_str(stem).ok()
}

fn read_child_header(path: &Path, parent_id: &str) -> Option<ChildHeader> {
    let file = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    let value: serde_json::Value = serde_json::from_str(&line).ok()?;
    let header = ChildHeader {
        parent_session_id: value
            .get("parent_session_id")
            .and_then(serde_json::Value::as_str)?
            .to_string(),
        parent_tool_call_id: value
            .get("parent_tool_call_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        subagent: value
            .get("subagent")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    };
    (header.parent_session_id == parent_id).then_some(header)
}

fn load_child_outcome(path: &Path, header: &ChildHeader) -> ChildOutcome {
    let record = Session::load(path).ok().and_then(|session| {
        session
            .records
            .into_iter()
            .rev()
            .find_map(|record| match record {
                SessionRecord::TaskComplete(data) => Some((data.outcome, data.duration_ms)),
                _ => None,
            })
    });
    let (outcome, duration_ms) = record.unwrap_or((TaskOutcome::Interrupted, 0));
    ChildOutcome {
        outcome,
        duration_ms,
        definition: header.subagent.clone(),
        parent_tool_call_id: header.parent_tool_call_id.clone(),
    }
}

enum DeliveryCall {
    SessionWaitOrCancel { run_id: Uuid },
    Subagent,
}

fn scan_delivery_markers(
    records: &[SessionRecord],
    data_dir: &DataDir,
    parent_id: Uuid,
) -> HashSet<Uuid> {
    let mut scan = DeliveryScan::default();
    for record in records {
        scan.observe(record, data_dir, parent_id);
    }
    scan.delivered
}

#[derive(Default)]
struct DeliveryScan {
    delivered: HashSet<Uuid>,
    calls: HashMap<String, DeliveryCall>,
    runs_by_call: HashMap<String, Uuid>,
}

impl DeliveryScan {
    fn observe(&mut self, record: &SessionRecord, data_dir: &DataDir, parent_id: Uuid) {
        match record {
            SessionRecord::SubagentStart(data) => self.record_start(data),
            SessionRecord::FunctionCall(call) => {
                if let Some(info) = classify_delivery_call(call) {
                    self.calls.insert(call.call_id.clone(), info);
                }
            },
            SessionRecord::FunctionCallOutput(output) => record_delivered_output(
                output,
                self.calls.get(&output.call_id),
                &self.runs_by_call,
                data_dir,
                parent_id,
                &mut self.delivered,
            ),
            SessionRecord::Message(data) => self.record_message(data),
            _ => {},
        }
    }

    fn record_start(&mut self, data: &SubagentStartData) {
        if let Ok(run_id) = Uuid::parse_str(&data.run_id) {
            self.runs_by_call
                .insert(data.parent_tool_call_id.clone(), run_id);
        }
    }

    fn record_message(&mut self, data: &MessageData) {
        if data.origin == Some(MessageOrigin::Agent)
            && let Some(run_id) = parse_completion_marker(&data.content)
        {
            self.delivered.insert(run_id);
        }
    }
}

fn classify_delivery_call(call: &crate::types::session::FunctionCallData) -> Option<DeliveryCall> {
    match call.name.as_str() {
        SUBAGENT_NAME => Some(DeliveryCall::Subagent),
        SUBAGENT_SESSION_NAME => classify_session_call(&call.arguments),
        _ => None,
    }
}

fn classify_session_call(arguments: &str) -> Option<DeliveryCall> {
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let action = value.get("action")?.as_str()?;
    if !matches!(action, "wait" | "cancel") {
        return None;
    }
    let run_id = Uuid::parse_str(value.get("run_id")?.as_str()?).ok()?;
    Some(DeliveryCall::SessionWaitOrCancel { run_id })
}

fn record_delivered_output(
    output: &FunctionCallOutputData,
    call: Option<&DeliveryCall>,
    runs_by_call: &HashMap<String, Uuid>,
    data_dir: &DataDir,
    parent_id: Uuid,
    delivered: &mut HashSet<Uuid>,
) {
    let Some(call) = call else {
        return;
    };
    let text = function_output_text(output, data_dir, parent_id);
    if text.starts_with("result unknown:") {
        return;
    }
    match call {
        DeliveryCall::SessionWaitOrCancel { run_id } => {
            if output_reports_terminal(&text) {
                delivered.insert(*run_id);
            }
        },
        DeliveryCall::Subagent => {
            if let Some(run_id) = runs_by_call.get(&output.call_id)
                && !text.contains(&run_id.to_string())
            {
                delivered.insert(*run_id);
            }
        },
    }
}

fn function_output_text(
    output: &FunctionCallOutputData,
    data_dir: &DataDir,
    parent_id: Uuid,
) -> String {
    if !output.output.is_empty() {
        return output.output.clone();
    }
    let Some(content_id) = output.content_id.as_deref() else {
        return String::new();
    };
    let Ok(id) = ContentId::parse(content_id) else {
        return String::new();
    };
    data_dir
        .session_blob_store(parent_id)
        .read_verified(&id)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn output_reports_terminal(text: &str) -> bool {
    const TERMINAL_LABELS: &[&str] = &[
        "success",
        "error_during_execution",
        "error_output_schema",
        "interrupted",
        "cut_off",
        "limit_exceeded",
    ];
    let Some((_, rest)) = text.split_once(": status ") else {
        return false;
    };
    let label: String = rest
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || *c == '_')
        .collect();
    label != "running" && TERMINAL_LABELS.contains(&label.as_str())
}

fn parse_completion_marker(content: &str) -> Option<Uuid> {
    let rest = content.strip_prefix("[Subagent completion] run_id: ")?;
    Uuid::parse_str(rest.split(';').next()?.trim()).ok()
}

/// Execute one `Subagent` tool call from the invoking agent's dispatch scope.
pub async fn execute_tool(
    context: Arc<ToolContext>,
    scope: SpawnScope,
    agent: Option<String>,
    prompt: String,
    background: bool,
    timeout: Duration,
) -> Result<String, ToolError> {
    if scope.depth() > 0 {
        return Err(ToolError::new(
            "Nested subagent delegation is not available inside a subagent child.",
        ));
    }
    let Some(supervisor) = scope.supervisor() else {
        return Err(ToolError::new(
            "Subagent delegation is not available without a live session runtime.",
        ));
    };
    let Some(runtime) = supervisor.runtime() else {
        return Err(ToolError::new(
            "The subagent runtime is no longer available.",
        ));
    };
    Box::pin(runtime.run_tool(context, scope, agent, prompt, background, timeout)).await
}

/// Action requested by one `SubagentSession` tool call.
pub enum SubagentSessionAction {
    Status { run_id: Uuid },
    Wait { run_id: Uuid, timeout: Duration },
    Cancel { run_id: Uuid },
    List,
}

/// Execute one `SubagentSession` tool call from the invoking agent's scope.
pub async fn execute_session_tool(
    scope: SpawnScope,
    action: SubagentSessionAction,
) -> Result<String, ToolError> {
    if scope.depth() > 0 {
        return Err(ToolError::new(
            "Subagent control is not available inside a subagent child.",
        ));
    }
    let Some(supervisor) = scope.supervisor() else {
        return Err(ToolError::new(
            "Subagent control is not available without a live session runtime.",
        ));
    };
    let Some(runtime) = supervisor.runtime() else {
        return Err(ToolError::new(
            "The subagent runtime is no longer available.",
        ));
    };
    let parent_session_id = supervisor.parent_session_id();
    match action {
        SubagentSessionAction::Status { run_id } => runtime.status_run(parent_session_id, run_id),
        SubagentSessionAction::Wait { run_id, timeout } => {
            Box::pin(runtime.wait_run(parent_session_id, run_id, timeout)).await
        },
        SubagentSessionAction::Cancel { run_id } => {
            Box::pin(runtime.cancel_run(parent_session_id, run_id)).await
        },
        SubagentSessionAction::List => Ok(runtime.list_runs(parent_session_id)),
    }
}

enum ChildTurn {
    Completed(Result<String, anyhow::Error>),
    Cancelled,
}

struct RunGuard {
    runtime: Arc<SubagentRuntime>,
    run_id: Uuid,
    active: bool,
}

impl RunGuard {
    fn finish(mut self, outcome: TaskOutcome, duration_ms: u64) {
        self.active = false;
        self.runtime.finish_run(self.run_id, outcome, duration_ms);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.active {
            self.runtime.finish_run(
                self.run_id,
                TaskOutcome::ErrorDuringExecution {
                    error: "Subagent run task ended unexpectedly.".to_string(),
                },
                0,
            );
        }
    }
}

impl SubagentRuntime {
    async fn run_tool(
        self: &Arc<Self>,
        parent_context: Arc<ToolContext>,
        scope: SpawnScope,
        agent: Option<String>,
        prompt: String,
        background: bool,
        timeout: Duration,
    ) -> Result<String, ToolError> {
        let selection = self
            .blueprint
            .subagents
            .select(agent.as_deref())
            .map_err(|error| ToolError::new(error.to_string()))?;
        let target = self.blueprint.resolve_child_target(selection)?;
        let definition = target.definition_name.clone();
        let run_id = self.spawn_child(parent_context, &scope, target, prompt);
        if background || !self.wait_for_terminal(run_id, timeout).await {
            return Ok(running_handle(run_id, definition.as_deref()));
        }
        self.consume_pending(run_id);
        let Some(terminal) = self.terminal_snapshot(run_id) else {
            return Ok(running_handle(run_id, definition.as_deref()));
        };
        render_sync_result(&terminal)
    }

    fn spawn_child(
        self: &Arc<Self>,
        parent_context: Arc<ToolContext>,
        scope: &SpawnScope,
        target: ChildTarget,
        prompt: String,
    ) -> Uuid {
        let meta = RunMeta {
            parent_session_id: scope.parent_session_id(),
            parent_task_id: scope.parent_task_id(),
            parent_tool_call_id: scope.tool_call_id().to_owned(),
            definition: target.definition_name.clone(),
            depth: scope.depth().saturating_add(1),
            started_at: Timestamp::now(),
            telemetry: self.sink_snapshot().telemetry,
        };
        let (run_id, cancel) = self.register_live(meta.clone());
        self.emit_start(run_id, &meta);
        let runtime = Arc::clone(self);
        let scope = scope.clone();
        tokio::spawn(async move {
            runtime
                .run_spawned_child(run_id, scope, target, prompt, parent_context, cancel)
                .await;
        });
        run_id
    }

    async fn run_spawned_child(
        self: Arc<Self>,
        run_id: Uuid,
        scope: SpawnScope,
        target: ChildTarget,
        prompt: String,
        parent_context: Arc<ToolContext>,
        cancel: watch::Receiver<bool>,
    ) {
        let guard = RunGuard {
            runtime: Arc::clone(&self),
            run_id,
            active: true,
        };
        let started = Instant::now();
        let outcome = self
            .execute_child(run_id, &scope, &target, &prompt, &parent_context, cancel)
            .await;
        guard.finish(outcome, duration_ms(started));
    }

    async fn execute_child(
        &self,
        run_id: Uuid,
        scope: &SpawnScope,
        target: &ChildTarget,
        prompt: &str,
        parent_context: &ToolContext,
        cancel: watch::Receiver<bool>,
    ) -> TaskOutcome {
        let task_id = Uuid::new_v4();
        let mut agent = match self.build_ready_child(run_id, task_id, scope, target, parent_context)
        {
            Ok(agent) => agent,
            Err(outcome) => return outcome,
        };
        let started = Instant::now();
        let turn = run_child_turn(&mut agent, prompt.to_owned(), cancel).await;
        finish_child_turn(&mut agent, turn, duration_ms(started))
    }

    fn build_ready_child(
        &self,
        run_id: Uuid,
        task_id: Uuid,
        scope: &SpawnScope,
        target: &ChildTarget,
        parent_context: &ToolContext,
    ) -> Result<Agent, TaskOutcome> {
        let built = self.blueprint.build_child_agent(&ChildAgentRequest {
            run_id,
            task_id,
            depth: scope.depth().saturating_add(1),
            target,
            parent_context,
            parent_tools: scope.available_tools(),
        });
        let agent = built.map_err(|error| setup_failure("build", &error))?;
        let system_prompt = agent
            .leading_prompt_messages()
            .into_iter()
            .next()
            .map(|(_, content)| content);
        let session = self.child_session(run_id, scope, target, system_prompt);
        let (mut agent, writer) = self
            .attach_child_persistence(agent, &session)
            .map_err(|error| setup_failure("session setup", &error))?;
        self.attach_child_telemetry(&mut agent, &session);
        let mut agent = self
            .attach_child_hooks(agent, &session, task_id, writer.as_ref(), target)
            .map_err(|error| setup_failure("hook setup", &error))?;
        agent.begin_task(task_id, None);
        agent
            .emit_stable_prompt_context_records()
            .map_err(|error| setup_failure("prompt setup", &error))?;
        let emit = agent.emit_task_start_record();
        if !emit.recorded || emit.result.is_err() {
            let error = emit
                .result
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("child task_start was not recorded"));
            return Err(setup_failure("task start", &error));
        }
        Ok(agent)
    }

    fn child_session(
        &self,
        run_id: Uuid,
        scope: &SpawnScope,
        target: &ChildTarget,
        system_prompt: Option<String>,
    ) -> Session {
        let mut session = Session::new(run_id, self.blueprint.prompt.working_dir.clone())
            .with_lineage(scope.child_lineage(target.definition_name.as_deref()));
        session.model = Some(target.resolved.model_config.model.clone());
        session.model_config = Some(target.model_config_name.clone());
        session.provider_identity = self
            .blueprint
            .provider_identity_for(&target.model_config_name);
        session.system_prompt = system_prompt;
        session
    }

    fn attach_child_persistence(
        &self,
        agent: Agent,
        session: &Session,
    ) -> anyhow::Result<(Agent, Option<SessionWriter>)> {
        if !self.blueprint.persists_session() {
            return Ok((agent, None));
        }
        let (file, meta) = self
            .blueprint
            .data_dir
            .create_session_file(session, agent.tool_names())?;
        let state = SessionWriterState::from_records(std::iter::once(&meta))?;
        let writer = SessionWriter::new(
            file,
            Arc::new(self.blueprint.data_dir.session_blob_store(session.id)),
            state,
        );
        let callback = writer.clone();
        let health = writer.clone();
        let agent = agent
            .with_persist_callback(move |record| callback.append_record(record))
            .with_health_callback(move || health.ensure_healthy());
        Ok((agent, Some(writer)))
    }

    fn attach_child_telemetry(&self, agent: &mut Agent, session: &Session) {
        if !self.blueprint.persists_session() {
            return;
        }
        let path = self.blueprint.data_dir.session_telemetry_path(session.id);
        let mut writer = match SessionTelemetryWriter::open(&path) {
            Ok(writer) => writer,
            Err(error) => {
                tracing::warn!(
                    target: "cake",
                    "Disabling child session telemetry; failed to open {}: {error}",
                    path.display()
                );
                return;
            },
        };
        let invocation_id = Uuid::new_v4();
        let settings =
            agent.session_telemetry_settings(OutputFormat::Text, session.model_config.clone());
        let api_type = settings.api_type;
        let provider_identity = session
            .provider_identity
            .as_ref()
            .map(|identity| Box::new(ProviderIdentityTelemetry::from(identity)));
        let record = SessionTelemetryRecord::TelemetryInit {
            session_id: session.id.to_string(),
            invocation_id: invocation_id.to_string(),
            timestamp: Timestamp::now(),
            mode: SessionTelemetryRunMode::New,
            model: agent.model_name().to_string(),
            api_type,
            output_format: OutputFormat::Text,
            tools: agent.tool_names(),
            settings,
            build_commit: None,
            build_dirty: None,
            project_trust: None,
            provider_identity,
            session_model_change_override: false,
            context_rebind: None,
            prompt_prefix: None,
        };
        if let Err(error) = writer.append(&record) {
            tracing::warn!(
                target: "cake",
                "Disabling child session telemetry; failed to write init record to {}: {error}",
                path.display()
            );
            return;
        }
        agent.set_session_telemetry(writer, invocation_id);
    }

    fn attach_child_hooks(
        &self,
        agent: Agent,
        session: &Session,
        task_id: Uuid,
        writer: Option<&SessionWriter>,
        target: &ChildTarget,
    ) -> anyhow::Result<Agent> {
        let hook_context = HookContext {
            session_id: session.id,
            task_id,
            transcript_path: self
                .blueprint
                .persists_session()
                .then(|| self.blueprint.data_dir.session_path(session.id)),
            hook_event_sink: child_hook_sink(writer.cloned()),
            cwd: self.blueprint.prompt.working_dir.clone(),
            model: target.resolved.model_config.model.clone(),
        };
        let Some(runner) = self.blueprint.hook_runner(hook_context)? else {
            return Ok(agent);
        };
        Ok(agent.with_hook_runner(runner))
    }
}

fn child_hook_sink(
    writer: Option<SessionWriter>,
) -> Option<Arc<dyn Fn(StreamRecord) -> anyhow::Result<()> + Send + Sync>> {
    let writer = writer?;
    Some(Arc::new(move |record: StreamRecord| {
        let session_record = SessionRecord::from(record);
        if let Err(error) = writer.append_record(&session_record) {
            tracing::warn!(
                target: "cake::hooks",
                error = %error,
                "Failed to append child hook transcript record"
            );
        }
        Ok(())
    }))
}

async fn run_child_turn(
    agent: &mut Agent,
    prompt: String,
    mut cancel: watch::Receiver<bool>,
) -> ChildTurn {
    if *cancel.borrow() {
        return ChildTurn::Cancelled;
    }
    tokio::select! {
        biased;
        result = Box::pin(agent.send(prompt)) => ChildTurn::Completed(result),
        _ = cancel.changed() => ChildTurn::Cancelled,
    }
}

fn finish_child_turn(agent: &mut Agent, turn: ChildTurn, duration_ms: u64) -> TaskOutcome {
    match turn {
        ChildTurn::Cancelled => {
            record_task_complete_best_effort(agent, TaskOutcome::Interrupted, duration_ms);
            agent.emit_session_summary_telemetry(
                false,
                duration_ms,
                Some("Subagent run cancelled".to_string()),
            );
            TaskOutcome::Interrupted
        },
        ChildTurn::Completed(Ok(text)) => match agent.emit_task_complete_record(
            TaskOutcome::Success {
                result: Some(text.clone()),
            },
            duration_ms,
        ) {
            Ok(()) => {
                agent.emit_session_summary_telemetry(true, duration_ms, None);
                TaskOutcome::Success { result: Some(text) }
            },
            Err(error) => {
                agent.emit_session_summary_telemetry(
                    false,
                    duration_ms,
                    Some(child_summary_error(&error)),
                );
                TaskOutcome::ErrorDuringExecution {
                    error: format!("Subagent task completion failed: {error:#}"),
                }
            },
        },
        ChildTurn::Completed(Err(error)) => {
            let outcome = child_task_outcome(&error);
            let summary = child_summary_error(&error);
            record_task_complete_best_effort(agent, outcome.clone(), duration_ms);
            agent.emit_session_summary_telemetry(false, duration_ms, Some(summary));
            outcome
        },
    }
}

fn record_task_complete_best_effort(agent: &mut Agent, outcome: TaskOutcome, duration_ms: u64) {
    if let Err(error) = agent.emit_task_complete_record(outcome, duration_ms) {
        tracing::warn!(
            target: "cake",
            error = %error,
            "Failed to append child task completion record"
        );
    }
}

fn child_task_outcome(error: &anyhow::Error) -> TaskOutcome {
    if let Some(cutoff) = error.downcast_ref::<CutOffError>() {
        return TaskOutcome::CutOff {
            detail: cutoff.detail.clone(),
        };
    }
    if let Some(limit) = error.downcast_ref::<LimitExceededError>() {
        return TaskOutcome::LimitExceeded {
            limit: limit.limit.clone(),
            detail: limit.detail.clone(),
            result: limit.result.clone(),
        };
    }
    TaskOutcome::ErrorDuringExecution {
        error: format!("{error:#}"),
    }
}

fn child_summary_error(error: &anyhow::Error) -> String {
    if let Some(limit) = error.downcast_ref::<LimitExceededError>() {
        return limit.detail.clone();
    }
    if let Some(detail) = crate::clients::telemetry_safe_provider_error_detail(error) {
        return detail;
    }
    error.to_string()
}

fn setup_failure(phase: &str, error: &anyhow::Error) -> TaskOutcome {
    TaskOutcome::ErrorDuringExecution {
        error: format!("Subagent {phase} failed: {error:#}"),
    }
}

fn duration_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

/// Narrow supervisor handle bound to one parent session and its direct children.
#[derive(Clone)]
pub struct SubagentSupervisor {
    runtime: Weak<SubagentRuntime>,
    parent_session_id: Uuid,
    depth: u32,
}

impl SubagentSupervisor {
    pub(super) const fn parent_session_id(&self) -> Uuid {
        self.parent_session_id
    }

    const fn depth(&self) -> u32 {
        self.depth
    }

    fn is_connected(&self) -> bool {
        self.runtime.strong_count() > 0
    }

    pub(super) fn runtime(&self) -> Option<Arc<SubagentRuntime>> {
        self.runtime.upgrade()
    }
}

/// Immutable dispatch-time snapshot of the agent that invoked a tool.
#[derive(Clone)]
pub struct SpawnScope {
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    depth: u32,
    tool_call_id: String,
    supervisor: Option<SubagentSupervisor>,
    available_tools: Arc<[String]>,
}

impl SpawnScope {
    pub(crate) fn for_dispatch(
        session_id: Uuid,
        task_id: Uuid,
        depth: u32,
        tool_call_id: &str,
        supervisor: Option<&SubagentSupervisor>,
        available_tools: &[String],
    ) -> Self {
        let (parent_session_id, depth, supervisor) = supervisor.map_or_else(
            || (session_id, depth, None),
            |handle| {
                (
                    handle.parent_session_id(),
                    handle.depth(),
                    Some(SubagentSupervisor::clone(handle)),
                )
            },
        );
        Self {
            parent_session_id,
            parent_task_id: task_id,
            depth,
            tool_call_id: tool_call_id.to_owned(),
            supervisor,
            available_tools: Arc::from(available_tools),
        }
    }

    /// The tool-call ID this dispatch belongs to.
    #[must_use]
    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    /// The session that invoked the tool.
    #[must_use]
    pub const fn parent_session_id(&self) -> Uuid {
        self.parent_session_id
    }

    /// The task that was active when the tool was dispatched.
    #[must_use]
    pub const fn parent_task_id(&self) -> Uuid {
        self.parent_task_id
    }

    /// The invoking agent's nesting depth.
    #[must_use]
    pub const fn depth(&self) -> u32 {
        self.depth
    }

    /// The supervisor handle bound to the invoking agent, when available.
    #[must_use]
    pub const fn supervisor(&self) -> Option<&SubagentSupervisor> {
        self.supervisor.as_ref()
    }

    /// The parent agent's effective tool names at dispatch time.
    #[must_use]
    pub fn available_tools(&self) -> &[String] {
        &self.available_tools
    }

    /// Whether the invoking agent can submit child runs to a live runtime.
    #[must_use]
    pub fn has_supervisor(&self) -> bool {
        self.supervisor()
            .is_some_and(SubagentSupervisor::is_connected)
    }

    /// Build the additive child-session lineage for a run dispatched here.
    #[must_use]
    pub fn child_lineage(&self, subagent: Option<&str>) -> SessionLineage {
        SessionLineage::child(
            self.parent_session_id.to_string(),
            self.parent_task_id.to_string(),
            self.tool_call_id.clone(),
            subagent.map(ToOwned::to_owned),
            self.depth,
        )
    }
}

#[cfg(test)]
#[path = "subagent_tests.rs"]
mod tests;
