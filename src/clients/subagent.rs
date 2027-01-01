//! Immutable agent environment blueprint and session-scoped subagent runtime.
//!
//! A session resolves its model, prompt inputs, tool context, extensions,
//! limits, compaction policy, hooks, and data directory once into an
//! [`AgentBlueprint`]. The blueprint constructs every agent in the session,
//! including in-process children, while [`SubagentRuntime`] owns the
//! session's live-run bookkeeping and teardown.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use tokio::sync::watch;
use uuid::Uuid;

use crate::OutputFormat;
use crate::clients::Agent;
use crate::clients::mcp::{McpRuntime, McpServer};
use crate::clients::tools::{SandboxPolicy, ToolContext, ToolError, is_delegation_tool};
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
    ProviderIdentityTelemetry, SessionTelemetryRecord, SessionTelemetryRunMode,
    SessionTelemetryWriter,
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

/// Session-scoped owner of the blueprint and live child-run state.
pub struct SubagentRuntime {
    blueprint: Arc<AgentBlueprint>,
    state: Mutex<RuntimeState>,
}

#[derive(Default)]
struct RuntimeState {
    live: HashMap<Uuid, LiveRun>,
    completions: VecDeque<RunCompletion>,
}

struct LiveRun {
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    depth: u32,
    cancel: watch::Sender<bool>,
}

/// Terminal outcome recorded for a finished or cancelled child run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    Completed,
    Failed,
    Cancelled,
}

struct RunCompletion {
    run_id: Uuid,
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    depth: u32,
    outcome: RunOutcome,
}

const MAX_RECORDED_COMPLETIONS: usize = 256;

impl SubagentRuntime {
    /// Build the runtime that owns one session's blueprint and run state.
    #[must_use]
    pub fn new(blueprint: Arc<AgentBlueprint>) -> Arc<Self> {
        Arc::new(Self {
            blueprint,
            state: Mutex::new(RuntimeState::default()),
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

    /// Register a live child run and return its cancellation receiver.
    ///
    /// The caller receives `(run_id, cancelled)`. Dropping the runtime or
    /// calling [`Self::shutdown`] cancels every registered run.
    pub fn begin_run(
        &self,
        parent_session_id: Uuid,
        parent_task_id: Uuid,
        depth: u32,
    ) -> (Uuid, watch::Receiver<bool>) {
        let run_id = Uuid::new_v4();
        let (cancel, receiver) = watch::channel(false);
        let run = LiveRun {
            parent_session_id,
            parent_task_id,
            depth,
            cancel,
        };
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live
            .insert(run_id, run);
        (run_id, receiver)
    }

    /// Record one finished child run and remove its live registration.
    fn finish_run(&self, run_id: Uuid, outcome: RunOutcome) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(run) = state.live.remove(&run_id) else {
            return;
        };
        let completion = RunCompletion {
            run_id,
            parent_session_id: run.parent_session_id,
            parent_task_id: run.parent_task_id,
            depth: run.depth,
            outcome,
        };
        tracing::debug!(
            target: "cake::subagent",
            run_id = %completion.run_id,
            parent_session_id = %completion.parent_session_id,
            parent_task_id = %completion.parent_task_id,
            depth = completion.depth,
            outcome = ?completion.outcome,
            "recorded subagent run completion"
        );
        if state.completions.len() >= MAX_RECORDED_COMPLETIONS {
            state.completions.pop_front();
        }
        state.completions.push_back(completion);
    }

    /// Cancel every live run and record its cancelled completion.
    pub fn shutdown(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live = std::mem::take(&mut state.live);
        for (run_id, run) in live {
            run.cancel.send_replace(true);
            let completion = RunCompletion {
                run_id,
                parent_session_id: run.parent_session_id,
                parent_task_id: run.parent_task_id,
                depth: run.depth,
                outcome: RunOutcome::Cancelled,
            };
            tracing::debug!(
                target: "cake::subagent",
                run_id = %completion.run_id,
                parent_session_id = %completion.parent_session_id,
                parent_task_id = %completion.parent_task_id,
                depth = completion.depth,
                outcome = ?completion.outcome,
                "recorded cancelled subagent run at teardown"
            );
            if state.completions.len() >= MAX_RECORDED_COMPLETIONS {
                state.completions.pop_front();
            }
            state.completions.push_back(completion);
        }
    }
}

/// Execute one `Subagent` tool call from the invoking agent's dispatch scope.
pub async fn execute_tool(
    context: Arc<ToolContext>,
    scope: SpawnScope,
    agent: Option<String>,
    prompt: String,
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
    Box::pin(runtime.run_tool(context, scope, agent, prompt)).await
}

enum ChildTurn {
    Completed(Result<String, anyhow::Error>),
    Cancelled,
}

struct RunRegistration<'a> {
    runtime: &'a SubagentRuntime,
    run_id: Uuid,
    active: bool,
}

impl RunRegistration<'_> {
    fn finish(mut self, outcome: RunOutcome) {
        self.active = false;
        self.runtime.finish_run(self.run_id, outcome);
    }
}

impl Drop for RunRegistration<'_> {
    fn drop(&mut self) {
        if self.active {
            self.runtime.finish_run(self.run_id, RunOutcome::Cancelled);
        }
    }
}

impl SubagentRuntime {
    async fn run_tool(
        &self,
        parent_context: Arc<ToolContext>,
        scope: SpawnScope,
        agent: Option<String>,
        prompt: String,
    ) -> Result<String, ToolError> {
        let selection = self
            .blueprint
            .subagents
            .select(agent.as_deref())
            .map_err(|error| ToolError::new(error.to_string()))?;
        let target = self.blueprint.resolve_child_target(selection)?;
        let Some((run_id, cancel)) = scope
            .supervisor()
            .and_then(|supervisor| supervisor.begin_child_run(scope.parent_task_id()))
        else {
            return Err(ToolError::new(
                "The subagent runtime is no longer available.",
            ));
        };
        let registration = RunRegistration {
            runtime: self,
            run_id,
            active: true,
        };
        let (result, outcome) = Box::pin(self.run_registered_child(
            run_id,
            cancel,
            &scope,
            &target,
            &parent_context,
            prompt,
        ))
        .await;
        registration.finish(outcome);
        result
    }

    async fn run_registered_child(
        &self,
        run_id: Uuid,
        cancel: watch::Receiver<bool>,
        scope: &SpawnScope,
        target: &ChildTarget,
        parent_context: &ToolContext,
        prompt: String,
    ) -> (Result<String, ToolError>, RunOutcome) {
        let task_id = Uuid::new_v4();
        let built = self.blueprint.build_child_agent(&ChildAgentRequest {
            run_id,
            task_id,
            depth: scope.depth().saturating_add(1),
            target,
            parent_context,
            parent_tools: scope.available_tools(),
        });
        let agent = match built {
            Ok(agent) => agent,
            Err(error) => {
                return (Err(child_setup_error("build", &error)), RunOutcome::Failed);
            },
        };
        let system_prompt = agent
            .leading_prompt_messages()
            .into_iter()
            .next()
            .map(|(_, content)| content);
        let session = self.child_session(run_id, scope, target, system_prompt);
        let (mut agent, writer) = match self.attach_child_persistence(agent, &session) {
            Ok(pair) => pair,
            Err(error) => {
                return (
                    Err(child_setup_error("session setup", &error)),
                    RunOutcome::Failed,
                );
            },
        };
        self.attach_child_telemetry(&mut agent, &session);
        let mut agent =
            match self.attach_child_hooks(agent, &session, task_id, writer.as_ref(), target) {
                Ok(agent) => agent,
                Err(error) => {
                    return (
                        Err(child_setup_error("hook setup", &error)),
                        RunOutcome::Failed,
                    );
                },
            };
        self.run_child_task(&mut agent, task_id, prompt, cancel)
            .await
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

    async fn run_child_task(
        &self,
        agent: &mut Agent,
        task_id: Uuid,
        prompt: String,
        mut cancel: watch::Receiver<bool>,
    ) -> (Result<String, ToolError>, RunOutcome) {
        let started = Instant::now();
        agent.begin_task(task_id, None);
        if let Err(error) = agent.emit_stable_prompt_context_records() {
            return (
                Err(child_setup_error("prompt setup", &error)),
                RunOutcome::Failed,
            );
        }
        let emit = agent.emit_task_start_record();
        if !emit.recorded || emit.result.is_err() {
            let error = emit
                .result
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("child task_start was not recorded"));
            return (
                Err(child_setup_error("task start", &error)),
                RunOutcome::Failed,
            );
        }
        let turn = run_child_turn(agent, prompt, &mut cancel).await;
        finish_child_turn(agent, turn, duration_ms(started))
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
    cancel: &mut watch::Receiver<bool>,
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

fn finish_child_turn(
    agent: &mut Agent,
    turn: ChildTurn,
    duration_ms: u64,
) -> (Result<String, ToolError>, RunOutcome) {
    match turn {
        ChildTurn::Cancelled => {
            record_task_complete_best_effort(agent, TaskOutcome::Interrupted, duration_ms);
            agent.emit_session_summary_telemetry(
                false,
                duration_ms,
                Some("Subagent run cancelled".to_string()),
            );
            (
                Err(ToolError::new("Subagent run was cancelled.")),
                RunOutcome::Cancelled,
            )
        },
        ChildTurn::Completed(Ok(text)) => match agent.emit_task_complete_record(
            TaskOutcome::Success {
                result: Some(text.clone()),
            },
            duration_ms,
        ) {
            Ok(()) => {
                agent.emit_session_summary_telemetry(true, duration_ms, None);
                (Ok(text), RunOutcome::Completed)
            },
            Err(error) => {
                agent.emit_session_summary_telemetry(
                    false,
                    duration_ms,
                    Some(child_summary_error(&error)),
                );
                (
                    Err(ToolError::new(format!(
                        "Subagent task completion failed: {error:#}"
                    ))),
                    RunOutcome::Failed,
                )
            },
        },
        ChildTurn::Completed(Err(error)) => {
            let outcome = child_task_outcome(&error);
            let summary = child_summary_error(&error);
            record_task_complete_best_effort(agent, outcome, duration_ms);
            agent.emit_session_summary_telemetry(false, duration_ms, Some(summary));
            (
                Err(ToolError::new(format!("Subagent run failed: {error:#}"))),
                RunOutcome::Failed,
            )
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

fn child_setup_error(phase: &str, error: &anyhow::Error) -> ToolError {
    ToolError::new(format!("Subagent {phase} failed: {error:#}"))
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
    const fn parent_session_id(&self) -> Uuid {
        self.parent_session_id
    }

    const fn depth(&self) -> u32 {
        self.depth
    }

    fn is_connected(&self) -> bool {
        self.runtime.strong_count() > 0
    }

    /// Register a direct child run under this handle's bound session.
    ///
    /// Returns `None` once the owning runtime is gone, so a stale handle
    /// cannot spawn work after session teardown.
    #[must_use]
    pub fn begin_child_run(&self, parent_task_id: Uuid) -> Option<(Uuid, watch::Receiver<bool>)> {
        let runtime = self.runtime.upgrade()?;
        Some(runtime.begin_run(
            self.parent_session_id,
            parent_task_id,
            self.depth.saturating_add(1),
        ))
    }

    fn runtime(&self) -> Option<Arc<SubagentRuntime>> {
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
