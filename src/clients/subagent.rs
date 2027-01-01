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

use tokio::sync::watch;
use uuid::Uuid;

use crate::clients::Agent;
use crate::clients::mcp::{McpRuntime, McpServer};
use crate::clients::tools::ToolContext;
use crate::config::settings::{
    CompactionPolicy, LoadedSettings, ResolvedImagePolicy, ResolvedLimits, SkillSettings,
};
use crate::config::skills::Skill;
use crate::config::toolbox::ToolboxTool;
use crate::config::trust::HookFileSource;
use crate::config::{
    AgentsFile, DataDir, ModelConfig, ResolvedModelConfig, SkillCatalog, SkillCatalogBudget,
};
use crate::hooks::{HookContext, HookRunner};
use crate::prompts::build_initial_prompt_messages_with_mcp;
use crate::types::{Role, SessionLineage};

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
        }
    }

    /// Whether the session owner persists sessions, blobs, and telemetry.
    #[must_use]
    #[expect(
        dead_code,
        reason = "249d uses this flag to keep ephemeral child runs entirely in memory"
    )]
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
        let initial_messages = self.initial_prompt_messages();
        let tool_context = if identity.depth == 0 {
            Arc::clone(&self.tool_context)
        } else {
            Arc::new(self.tool_context.for_child())
        };
        let mut agent = Agent::new(self.resolved.clone(), &initial_messages)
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

    fn initial_prompt_messages(&self) -> Vec<(Role, String)> {
        let skill_budget = SkillCatalogBudget::resolve(
            self.resolved.model_config.context_window,
            self.prompt.skill_settings.catalog_budget(),
            self.prompt.skill_settings.description_budget(),
        );
        build_initial_prompt_messages_with_mcp(
            &self.prompt.working_dir,
            &self.prompt.config_dir,
            self.prompt.cli_system_prompt.as_deref(),
            self.prompt.settings_system_prompt.as_deref(),
            &self.prompt.agents_files,
            &self.prompt.skill_catalog,
            skill_budget,
            self.tool_context.sandbox_policy(),
            &self.toolbox_tools,
            &self.mcp_servers,
            self.mcp_runtime.as_deref(),
            self.tools_enabled.as_deref(),
            self.resolved.model_config.supports_images,
            self.prompt.include_runtime_context,
            self.prompt.include_project_prompt,
        )
    }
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
    Cancelled,
}

struct RunCompletion {
    run_id: Uuid,
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    depth: u32,
    outcome: RunOutcome,
}

impl SubagentRuntime {
    /// Build the runtime that owns one session's blueprint and run state.
    #[must_use]
    pub fn new(blueprint: Arc<AgentBlueprint>) -> Arc<Self> {
        Arc::new(Self {
            blueprint,
            state: Mutex::new(RuntimeState::default()),
        })
    }

    /// Return the session blueprint.
    #[must_use]
    #[expect(
        dead_code,
        reason = "249d spawns child agents from the session blueprint"
    )]
    pub fn blueprint(&self) -> Arc<AgentBlueprint> {
        Arc::clone(&self.blueprint)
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
            state.completions.push_back(completion);
        }
    }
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
    #[expect(
        dead_code,
        reason = "249d submits child runs through the supervisor handle"
    )]
    pub fn begin_child_run(&self, parent_task_id: Uuid) -> Option<(Uuid, watch::Receiver<bool>)> {
        let runtime = self.runtime.upgrade()?;
        Some(runtime.begin_run(
            self.parent_session_id,
            parent_task_id,
            self.depth.saturating_add(1),
        ))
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
}

impl SpawnScope {
    pub(crate) fn for_dispatch(
        session_id: Uuid,
        task_id: Uuid,
        depth: u32,
        tool_call_id: &str,
        supervisor: Option<&SubagentSupervisor>,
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
