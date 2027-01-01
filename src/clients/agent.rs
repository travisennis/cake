mod agent_loop;
mod agent_telemetry;
mod compaction;
mod invocation;
mod stream;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::OutputFormat;
use crate::clients::agent::invocation::{NativeConstraintState, TurnMode};
use crate::clients::agent_observer::{AgentObserver, HealthCallback, StreamSink};
use crate::clients::agent_runner::AgentRunner;
use crate::clients::agent_state::{ConversationState, SourceRef, accumulate_usage};
use crate::clients::backend::{Backend, ToolChoice};
use crate::clients::compaction::{
    FixedRequest, MeasuredInput, MeasuredSurface, fixed_request_tokens,
};
use crate::clients::mcp::{McpClient, McpRuntime, McpServer, McpTool, McpToolState};
use crate::clients::subagent::SubagentSupervisor;
use crate::clients::tool_output::{READ_TOOL_OUTPUT_NAME, ToolOutputStore};
use crate::clients::tools::{
    SKILL_SEARCH_NAME, SandboxPolicy, SkillSearchEntry, TOOL_SEARCH_NAME, ToolContext,
    ToolRegistry, ToolSearchCatalog, ToolSearchEntry, default_tool_registry, mcp_tool_entry,
    skill_search_enabled, skill_search_entry, subagent_session_tool_entry, subagent_tool_entry,
    tool_search_enabled, tool_search_entry, toolbox_tool_entry,
};
use crate::config::model::ResolvedModelConfig;
use crate::config::output_schema::OutputSchema;
use crate::config::settings::{
    CompactionPolicy, ResolvedCompactionPolicy, ResolvedImagePolicy, ResolvedLimits,
};
use crate::config::skills::Skill;
use crate::config::subagents::ResolvedSubagentsSettings;
use crate::config::toolbox::ToolboxTool;
use crate::hooks::HookRunner;
use crate::session_telemetry::{
    GateTelemetrySink, ProviderTermination, SessionTelemetryContext, SessionTelemetryHandle,
    SessionTelemetryRecord, SessionTelemetrySettings, SessionTelemetryWriter,
    SharedSessionTelemetryWriter,
};
use crate::types::compaction::HistoricalSummaryLookup;
use crate::types::{
    ApiAttemptTerminalClass, ConversationItem, ImagePart, MessageAbortedData, PromptPrefixData,
    PromptPrefixDecision, ReplaySafety, ReportedUsage, Role, SessionRecord, StreamRecord,
    TaskCompleteData, TaskOutcome, TaskStartData, TurnUsageData, TurnUsagePurpose, Usage,
    UsagePresence, prompt_prefix_hash,
};

/// The request body that follows the most recent successful main-agent turn.
#[derive(Debug, Clone)]
pub struct RequestCapture {
    pub body: Vec<u8>,
    pub turn: u32,
}

/// Memoized token estimate for the invariant part of a provider request.
///
/// Tool schemas dominate the fixed request surface and only change when the
/// registry changes, so the estimate is reused until the registry revision or
/// the active constraint changes.
#[derive(Debug, Clone, Copy)]
struct FixedTokensCache {
    registry_revision: u64,
    tools_disabled: bool,
    schema_attached: bool,
    tokens: u64,
}

/// Result of a single API turn (one request/response cycle).
#[derive(Debug)]
pub(super) struct TurnResult {
    pub(super) items: Vec<ConversationItem>,
    pub(super) usage: Option<ReportedUsage>,
    pub(super) termination: Option<ProviderTermination>,
    pub(super) provider_request_id: Option<String>,
    /// The model the provider reported serving the response, when the wire
    /// format supplied one. May differ from the configured model when a
    /// gateway routes an alias.
    pub(super) response_model: Option<String>,
    /// Source records whose every image this request emitted.
    ///
    /// Populated only after admission planning. An accepted response marks
    /// these consumed; a discarded response marks nothing.
    pub(super) consumed_sources: Vec<SourceRef>,
    /// Whether at least one assistant text delta reached the live stream sink.
    ///
    /// A discarded response uses this to retract its partial item without
    /// emitting a no-op abort record.
    pub(super) streamed_text: bool,
    /// Distinct provider item identities that received assistant text deltas
    /// during the successful attempt, in first-delta order.
    ///
    /// Populated by the agent loop from its live stream sink so a later
    /// context-pressure discard can retract each partial item by its own id.
    pub(super) streamed_message_ids: Vec<Option<String>>,
}

/// Identity shared by every record emitted for one attempt sequence.
///
/// Holds the session and task, the turn and attempt numbers, and the optional
/// compaction purpose so telemetry, retry policy, and usage settlement read the
/// same values instead of re-threading six parameters. Native-constraint
/// fallback keeps the sequence; image-drop and pressure recovery start a new
/// one, so attempt numbering restarts at 1 after those outer recoveries.
#[derive(Debug, Clone)]
pub(super) struct AttemptIdentity {
    pub(super) session_id: uuid::Uuid,
    pub(super) task_id: String,
    pub(super) turn_index: u32,
    pub(super) attempt: u32,
    pub(super) purpose: Option<AttemptPurpose>,
}

impl AttemptIdentity {
    /// Start a new attempt sequence for one provider-turn recovery boundary.
    ///
    /// Native-constraint fallback re-enters the runner with this sequence.
    /// Image-drop and pressure recovery re-enter the provider-turn stack and
    /// create a fresh sequence, so attempt numbers restart at 1 there.
    pub(super) fn new_attempt_sequence(
        session_id: uuid::Uuid,
        task_id: uuid::Uuid,
        turn_index: u32,
        purpose: Option<AttemptPurpose>,
    ) -> Self {
        Self {
            session_id,
            task_id: task_id.to_string(),
            turn_index,
            attempt: 1,
            purpose,
        }
    }

    pub(super) const fn advance(&mut self) {
        self.attempt = self.attempt.saturating_add(1);
    }

    /// The `[proxy]` request class for this attempt sequence: a compaction
    /// purpose routes as compaction, every other attempt as a main turn.
    pub(super) const fn proxy_request_class(&self) -> crate::config::proxy::ProxyRequestClass {
        if self.purpose.is_some() {
            crate::config::proxy::ProxyRequestClass::Compaction
        } else {
            crate::config::proxy::ProxyRequestClass::Main
        }
    }

    pub(super) fn purpose_fields(&self) -> (Option<TurnUsagePurpose>, Option<String>, Option<u32>) {
        self.purpose.as_ref().map_or((None, None, None), |purpose| {
            (
                purpose.purpose,
                purpose.compaction_id.clone(),
                purpose.summary_step,
            )
        })
    }
}

/// One provider attempt whose reported usage must be settled into the
/// session ledger before the runner classifies or retries the attempt.
///
/// Carries the bounded provider identity of that attempt — the configured
/// model, the provider response ID, and the response-reported model when the
/// provider supplied one — so a usage record can be tied to the provider
/// response that produced it.
#[derive(Debug, Clone)]
pub(super) struct TurnUsageSettlement {
    pub(super) identity: AttemptIdentity,
    pub(super) terminal_class: ApiAttemptTerminalClass,
    pub(super) usage: ReportedUsage,
    pub(super) model: String,
    pub(super) provider_request_id: Option<String>,
    pub(super) response_model: Option<String>,
}

/// Purpose metadata attached to every attempt of one compaction summary
/// request. `None` on the runner call means a main-agent attempt.
#[derive(Debug, Clone, Default)]
pub(super) struct AttemptPurpose {
    pub(super) purpose: Option<TurnUsagePurpose>,
    pub(super) compaction_id: Option<String>,
    pub(super) summary_step: Option<u32>,
}

impl AttemptPurpose {
    pub(super) fn compaction(checkpoint_id: &str, summary_step: u32) -> Self {
        Self {
            purpose: Some(TurnUsagePurpose::Compaction),
            compaction_id: Some(checkpoint_id.to_string()),
            summary_step: Some(summary_step),
        }
    }
}

pub(super) fn record_turn_usage(
    observer: &mut AgentObserver,
    total_usage: &mut Usage,
    last_usage: &mut Option<Usage>,
    context_window: Option<u32>,
    settlement: TurnUsageSettlement,
) {
    let TurnUsageSettlement {
        identity,
        terminal_class,
        usage,
        model,
        provider_request_id,
        response_model,
    } = settlement;
    let (purpose, compaction_id, summary_step) = identity.purpose_fields();
    let AttemptIdentity {
        session_id,
        task_id,
        turn_index,
        attempt,
        ..
    } = identity;
    accumulate_usage(total_usage, Some(&usage.usage));
    let is_compaction = matches!(purpose, Some(TurnUsagePurpose::Compaction));
    if !is_compaction {
        *last_usage = Some(usage.usage);
    }

    let budget = match context_window {
        Some(window) if !is_compaction && usage.presence == UsagePresence::Complete => Some((
            window,
            u64::from(window).saturating_sub(usage.usage.input_tokens),
        )),
        _ => None,
    };

    let legacy_shape =
        !is_compaction && attempt == 1 && terminal_class == ApiAttemptTerminalClass::Completed;
    let data = TurnUsageData {
        session_id: session_id.to_string(),
        task_id,
        turn: turn_index,
        usage: usage.usage,
        timestamp: crate::types::Timestamp::now(),
        attempt: (!legacy_shape).then_some(attempt),
        terminal_class: (!legacy_shape).then_some(terminal_class),
        usage_presence: Some(usage.presence),
        model: Some(model),
        response_model,
        provider_request_id,
        context_window: budget.map(|(window, _)| window),
        remaining_context_tokens: budget.map(|(_, remaining)| remaining),
        purpose,
        compaction_id,
        summary_step,
    };
    if let Err(error) = observer.persist_record(&SessionRecord::TurnUsage(data.clone())) {
        tracing::warn!(target: "cake", %error, "Failed to persist per-attempt usage");
    }
    if !is_compaction {
        observer.stream_audit_record(&StreamRecord::TurnUsage(data));
    }
}

struct AgentTelemetry {
    context: SessionTelemetryContext,
    writer: Arc<SharedSessionTelemetryWriter>,
}

/// Orchestrates conversation loops, tool execution, and API communication.
///
/// The `Agent` manages the conversation history, executes tool calls from the
/// AI model, and handles streaming output. It supports multiple API backends
/// through the `ApiType` configuration.
#[expect(
    clippy::struct_excessive_bools,
    reason = "prompt-prefix presence and the existing run flags are independent state"
)]
pub struct Agent {
    pub(crate) title_job: Option<crate::clients::session_title::Job>,
    /// Bounded session-title generation started for the first user message and
    /// retained across follow-up turns for the agent's lifetime.
    title_pending: Option<crate::clients::session_title::Pending>,
    config: ResolvedModelConfig,
    runner: AgentRunner,
    observer: AgentObserver,
    /// Conversation history using typed items
    conversation: ConversationState,
    /// Canonical scoped `AGENTS.md` paths already injected in this invocation.
    scoped_agents_loaded: HashSet<PathBuf>,
    tools: ToolRegistry,
    /// Optional exact-name selection applied to tools added after the initial
    /// registry is filtered.
    enabled_tool_names: Option<Vec<String>>,
    /// MCP servers and their latest advertised tool snapshots.
    mcp_servers: Vec<McpServer>,
    /// Visible MCP servers, deferred connections, and reconnect state.
    mcp_runtime: Option<Arc<McpRuntime>>,
    /// Last tool-change generation observed for each connected server.
    mcp_tool_generations: HashMap<String, u64>,
    /// Deferred tool catalog and its single activation latch, shared with
    /// `ToolSearch`.
    mcp_tools: Arc<Mutex<McpToolState>>,
    /// Whether this agent installed the `ToolSearch` entry.
    tool_search_installed: bool,
    /// Whether this agent installed the `SkillSearch` entry.
    skill_search_installed: bool,
    tool_context: Arc<ToolContext>,
    /// Session-scoped index of canonical oversized tool outputs.
    tool_outputs: Arc<ToolOutputStore>,
    /// Session ID for tracking
    session_id: uuid::Uuid,
    /// Nesting depth of this agent; the session owner is depth zero.
    depth: u32,
    /// Supervisor handle bound to this agent's own session, when the session
    /// owns a subagent runtime.
    subagent_supervisor: Option<SubagentSupervisor>,
    /// Active-session lookup identity projected beside historical summaries.
    summary_lookup: Option<HistoricalSummaryLookup>,
    /// Task ID for the current CLI invocation.
    task_id: uuid::Uuid,
    /// Serve prompt ID that started the current task. `None` in one-shot
    /// runs, which have no control frame to correlate.
    prompt_id: Option<String>,
    /// The `[[models]]` entry name this run resolved to, reported on the
    /// `task_start` record. `None` when no entry name was resolved.
    model_config_name: Option<String>,
    /// Accumulated usage across all reported provider attempts
    total_usage: Usage,
    /// Usage reported by the most recent provider attempt. The basis for
    /// estimating remaining context-window budget. `None` before the first
    /// turn or when no turn has reported usage.
    last_usage: Option<Usage>,
    /// The projected request a complete main-agent usage belongs to.
    ///
    /// Cleared before every request and when a checkpoint activates, so a
    /// measurement never anchors on a different tool surface or a retired
    /// context projection.
    last_measurement: Option<MeasuredInput>,
    /// Number of API calls made
    turn_count: u32,
    /// Number of tool calls executed
    tool_call_count: u32,
    /// User-configured maximum number of agent-loop turns. `None` (the
    /// default) leaves the loop uncapped.
    max_turns: Option<u32>,
    /// User-configured maximum number of tool calls executed. `None` (the
    /// default) leaves the loop uncapped.
    max_tool_calls: Option<u32>,
    /// Per-request image budgets applied to the provider request projection.
    image_policy: ResolvedImagePolicy,
    /// Configured automatic compaction policy. `None` until the run applies a
    /// loaded policy; automatic compaction does not run without one.
    compaction_policy: Option<CompactionPolicy>,
    /// Optional separate model configuration for checkpoint summaries. `None`
    /// falls back to the conversation configuration. Boxed to keep the agent
    /// struct and run future small.
    compaction_summarizer_config: Option<Box<ResolvedModelConfig>>,
    /// Custom base instructions replacing the built-in summary prompts.
    compaction_summary_instructions: Option<String>,
    /// The configured policy after model-window validation and clamping.
    resolved_compaction_policy: Option<ResolvedCompactionPolicy>,
    /// Latest invocation anchors used for task-end compaction.
    compaction_anchors: Option<compaction::TaskAnchors>,
    /// Cross-task optional retry latch and retry suppression.
    compaction_retry: compaction::CompactionRetryState,
    /// Maps SKILL.md paths to skills for path-watching `SkillActivated` records.
    /// When the Read tool targets one of these paths, a `SkillActivated`
    /// record is emitted once per skill per session.
    skill_locations: Arc<HashMap<PathBuf, Skill>>,
    /// Names of skills that have already had a `SkillActivated` record emitted
    /// in this session. Shared between concurrent tool executions.
    activated_skills: Arc<Mutex<HashSet<String>>>,
    /// Accumulated permission/policy denials encountered during this task.
    /// Hook-blocked tool calls are recorded here so the task completion
    /// record can report them as structured `permission_denials`.
    permission_denials: Vec<String>,
    /// Optional user-configured command hook runner.
    hook_runner: Option<Arc<HookRunner>>,
    /// Optional best-effort telemetry sidecar writer.
    telemetry: Option<AgentTelemetry>,
    /// Optional compiled JSON Schema constraining the final response
    /// (`--output-schema`). Intermediate turns run unconstrained.
    output_schema: Option<Arc<OutputSchema>>,
    /// The provider-level tool choice for every request, when constrained.
    tool_choice: Option<ToolChoice>,
    /// The next-request body after the most recent successful main-agent turn.
    request_capture: Option<RequestCapture>,
    /// Memoized tool-schema and output-schema token estimate.
    fixed_tokens: Option<FixedTokensCache>,
    /// Whether to build the next-request body for `--reuse-last-request`.
    capture_requests: bool,
    /// One-way context fingerprint recorded with the prompt-prefix metadata.
    prompt_prefix_fingerprint: Option<String>,
    /// Whether the leading prompt prefix was created, reused, or rebuilt.
    prompt_prefix_decision: PromptPrefixDecision,
    /// Whether the leading prompt prefix ends with the runtime-context message.
    prompt_prefix_runtime: bool,
    /// Number of leading Developer messages in the stable prompt group.
    prompt_prefix_stable_developer_count: usize,
    /// Run-scoped latch for the provider's native structured-output
    /// constraint. Starts enabled; a provider HTTP 400 rejecting the
    /// constrained request disables it for the rest of the run and never
    /// re-enables it.
    native_constraint: NativeConstraintState,
}

/// Outcome of opening a task boundary.
///
/// `recorded` is true when a sink accepted the `task_start`, even if the
/// stream sink then failed. `result` carries the error that should end setup.
pub struct TaskStartEmit {
    pub recorded: bool,
    pub result: anyhow::Result<()>,
}

impl Agent {
    /// Creates a new agent with the given configuration and initial prompt messages.
    ///
    /// The agent is initialized with the default built-in tools (Bash, `BashSession`,
    /// Read, Edit, and Write), plus `ReadImage` when the model declares image
    /// support. Attaching a read-only tool context via [`Self::with_tool_context`]
    /// retains only the read-safe tools. A new session ID is generated
    /// automatically.
    pub fn new(config: ResolvedModelConfig, initial_messages: &[(Role, String)]) -> Self {
        let mut tools = default_tool_registry();
        tools.retain_model_supported_tools(config.model_config.supports_images);
        let session_id = uuid::Uuid::new_v4();
        let tool_outputs = Arc::new(ToolOutputStore::default());
        let tool_context = Arc::new(
            ToolContext::from_current_process().with_tool_outputs(Arc::clone(&tool_outputs)),
        );
        Self {
            runner: AgentRunner::new(
                Backend::from_api_type(config.model_config.api_type),
                &config,
            ),
            config,
            title_job: None,
            title_pending: None,
            observer: AgentObserver::default(),
            conversation: ConversationState::new(initial_messages),
            scoped_agents_loaded: HashSet::new(),
            tools,
            enabled_tool_names: None,
            mcp_servers: Vec::new(),
            mcp_runtime: None,
            mcp_tool_generations: HashMap::new(),
            mcp_tools: Arc::new(Mutex::new(McpToolState::default())),
            tool_search_installed: false,
            skill_search_installed: false,
            tool_context,
            tool_outputs,
            session_id,
            depth: 0,
            subagent_supervisor: None,
            summary_lookup: None,
            task_id: uuid::Uuid::new_v4(),
            prompt_id: None,
            model_config_name: None,
            total_usage: Usage::default(),
            last_usage: None,
            last_measurement: None,
            turn_count: 0,
            tool_call_count: 0,
            max_turns: None,
            max_tool_calls: None,
            image_policy: ResolvedImagePolicy::defaults(),
            compaction_policy: None,
            compaction_summarizer_config: None,
            compaction_summary_instructions: None,
            resolved_compaction_policy: None,
            compaction_anchors: None,
            compaction_retry: compaction::CompactionRetryState::default(),
            skill_locations: Arc::new(HashMap::new()),
            activated_skills: Arc::new(Mutex::new(HashSet::new())),
            permission_denials: Vec::new(),
            hook_runner: None,
            telemetry: None,
            output_schema: None,
            tool_choice: None,
            request_capture: None,
            fixed_tokens: None,
            capture_requests: true,
            prompt_prefix_fingerprint: None,
            prompt_prefix_decision: PromptPrefixDecision::Initial,
            prompt_prefix_runtime: false,
            prompt_prefix_stable_developer_count: 0,
            native_constraint: NativeConstraintState::Enabled,
        }
    }

    /// Returns the enabled tool names.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.names()
    }

    /// Return the parent's effective tool names for a child intersection,
    /// including permitted deferred MCP catalog entries the parent can still
    /// activate through `ToolSearch`.
    pub(super) fn child_available_tool_names(&self) -> Vec<String> {
        let mut names = self.tools.names();
        let catalog = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for entry in catalog.catalog() {
            let name = &entry.tool.registered_name;
            let permitted = self
                .enabled_tool_names
                .as_ref()
                .is_none_or(|enabled| enabled.iter().any(|enabled| enabled == name));
            if permitted && !names.iter().any(|existing| existing == name) {
                names.push(name.clone());
            }
        }
        drop(catalog);
        names
    }

    /// Register the built-in `Subagent` and `SubagentSession` tools for an
    /// eligible parent run.
    pub(super) fn with_subagent_tool(mut self, settings: &ResolvedSubagentsSettings) -> Self {
        self.tools.push_entry(subagent_tool_entry(settings));
        self.tools.push_entry(subagent_session_tool_entry());
        self
    }

    /// Cloneable live stream sink for records emitted outside the agent loop,
    /// such as subagent lifecycle records.
    pub(crate) fn stream_record_sink(&self) -> Option<StreamSink> {
        self.observer.streaming_sink()
    }

    /// Cloneable handle to the current invocation's telemetry writer and
    /// identity, for records emitted outside the agent loop.
    pub(crate) fn telemetry_handle(&self) -> Option<SessionTelemetryHandle> {
        self.telemetry
            .as_ref()
            .map(|telemetry| SessionTelemetryHandle {
                context: telemetry.context.clone(),
                writer: Arc::clone(&telemetry.writer),
            })
    }

    /// Return a stable digest of the non-MCP tool catalog.
    ///
    /// Built-in and toolbox definitions include their descriptions and JSON
    /// schemas. MCP tools are excluded so their capability drift is reported
    /// separately from the built-in tool surface.
    #[must_use]
    pub fn tool_catalog_digest(&self) -> String {
        let mut hasher = Sha256::new();
        let mcp_names: HashSet<&str> = self
            .mcp_servers
            .iter()
            .flat_map(|server| {
                server
                    .tools
                    .iter()
                    .map(|tool| tool.registered_name.as_str())
            })
            .collect();
        for tool in self.tools.definitions() {
            if mcp_names.contains(tool.name.as_str()) {
                continue;
            }
            let Ok(bytes) = serde_json::to_vec(tool) else {
                continue;
            };
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
        hex::encode(hasher.finalize())
    }

    /// Record the context fingerprint, decision, and runtime-message presence
    /// for the prompt-prefix metadata emitted on task start.
    pub fn set_prompt_prefix_metadata(
        &mut self,
        fingerprint: String,
        decision: PromptPrefixDecision,
        runtime_context: bool,
    ) {
        self.prompt_prefix_fingerprint = Some(fingerprint);
        self.prompt_prefix_decision = decision;
        self.prompt_prefix_runtime = runtime_context;
    }

    /// Set whether the leading prompt prefix includes the runtime-context
    /// Developer message.
    pub const fn set_prompt_prefix_runtime(&mut self, runtime_context: bool) {
        self.prompt_prefix_runtime = runtime_context;
    }

    /// The leading System and Developer messages that form the prompt prefix.
    #[must_use]
    pub fn leading_prompt_messages(&self) -> Vec<(Role, String)> {
        self.conversation.leading_prompt_messages()
    }

    /// Replace the leading prompt messages in place.
    ///
    /// Callers only pass a prefix with the same message count as the current
    /// one, so a checkpoint's positional boundary stays valid.
    ///
    /// # Errors
    ///
    /// Returns an error when the replacement is not a system-led
    /// system/developer group or its length differs from the current prefix.
    pub fn replace_leading_prompt(&mut self, messages: &[(Role, String)]) -> anyhow::Result<()> {
        self.conversation.replace_leading_prompt(messages)
    }

    /// Sets the directory context used for tool execution and sandboxing.
    ///
    /// Under the read-only sandbox policy, the Edit and Write tools are
    /// removed from the registry: they mutate files in-process, outside the
    /// OS sandbox that only wraps Bash, so they must not be offered at all
    /// for the policy's no-mutation guarantee to hold.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the builder API takes ownership like the other Agent constructors"
    )]
    pub fn with_tool_context(mut self, context: Arc<ToolContext>) -> Self {
        if context.sandbox_policy() == SandboxPolicy::ReadOnly {
            self.tools.retain_read_safe_tools();
        }
        let context = context
            .as_ref()
            .clone()
            .with_tool_outputs(Arc::clone(&self.tool_outputs));
        self.tool_context = Arc::new(context);
        self
    }

    /// Registers user-defined toolbox tools (`tb__*`) alongside the built-in
    /// tools.
    ///
    /// Call after [`Self::with_session_id`], if any: each tool's executor
    /// captures the current session id to expose `CAKE_THREAD_ID` and
    /// `AGENT_THREAD_ID` to the tool process.
    ///
    /// Toolbox tools run as unsandboxed external processes, so under the
    /// read-only sandbox policy they are never registered — this method
    /// skips them when the current tool context is read-only, and
    /// [`Self::with_tool_context`] strips any already-registered `tb__*`
    /// entries when it applies a read-only context, keeping the policy's
    /// no-mutation guarantee regardless of builder call order.
    pub fn with_toolbox_tools(mut self, toolbox_tools: Vec<ToolboxTool>) -> Self {
        if self.tool_context.sandbox_policy() == SandboxPolicy::ReadOnly {
            return self;
        }
        let enabled_tool_names = self.enabled_tool_names.clone();
        for tool in toolbox_tools.into_iter().filter(move |tool| {
            enabled_tool_names
                .as_ref()
                .is_none_or(|enabled| enabled.iter().any(|name| name == &tool.registered_name))
        }) {
            self.tools
                .push_entry(toolbox_tool_entry(tool, self.session_id));
        }
        self
    }

    /// Registers tools discovered from MCP servers (`mcp__*`).
    ///
    /// MCP servers are trusted external processes, like toolbox tools, so they
    /// are never registered under the read-only sandbox policy. Each entry
    /// captures the server connection, so the process stays alive for the run
    /// and every tool call shares one JSON-RPC transport.
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        if self.tool_context.sandbox_policy() == SandboxPolicy::ReadOnly {
            return self;
        }
        self.mcp_tool_generations = servers
            .iter()
            .map(|server| (server.name.clone(), 0))
            .collect();
        self.mcp_servers.clone_from(&servers);
        let supports_images = self.config.model_config.supports_images;
        let enabled_tool_names = self.enabled_tool_names.clone();
        for server in servers {
            let server_name = server.name.clone();
            let client = Arc::clone(&server.client);
            for tool in &server.tools {
                let enabled = enabled_tool_names
                    .as_ref()
                    .is_none_or(|names| names.iter().any(|name| name == &tool.registered_name));
                if !enabled {
                    continue;
                }
                match server.exposure {
                    crate::config::mcp::McpExposure::Direct => {
                        self.register_mcp_tool(
                            &server_name,
                            tool,
                            Arc::clone(&client),
                            supports_images,
                        );
                    },
                    crate::config::mcp::McpExposure::Deferred => {
                        self.mcp_tools
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .upsert(&server_name, tool, Arc::clone(&client));
                    },
                    crate::config::mcp::McpExposure::Hidden => {},
                }
            }
        }
        self.refresh_tool_search();
        self
    }

    /// Registers the runtime that owns visible MCP server connections.
    ///
    /// A deferred server contributes its prompt row and a search surface
    /// without starting its process. `ToolSearch` and restored active tools
    /// connect the owning server before the next request needs it, and the
    /// runtime publishes status and serializes explicit reconnect attempts.
    pub fn with_mcp_runtime(mut self, runtime: Option<Arc<McpRuntime>>) -> Self {
        if self.tool_context.sandbox_policy() == SandboxPolicy::ReadOnly {
            return self;
        }
        self.mcp_runtime = runtime;
        self.refresh_tool_search();
        self
    }

    /// The shared MCP runtime for this run, when visible servers exist.
    pub(crate) fn mcp_runtime(&self) -> Option<Arc<McpRuntime>> {
        self.mcp_runtime.clone()
    }

    /// Synchronize MCP inventory from the runtime at a safe boundary.
    pub(crate) fn sync_mcp_inventory(&mut self) {
        self.sync_mcp_servers_from_runtime();
    }

    /// Register one MCP tool unless its name is already taken.
    fn register_mcp_tool(
        &mut self,
        server: &str,
        tool: &McpTool,
        client: Arc<McpClient>,
        supports_images: bool,
    ) -> bool {
        if self.tools.has(&tool.registered_name) {
            tracing::warn!(
                target: "cake",
                "MCP server '{}' tool '{}' collides with an existing registered tool '{}'; skipping it",
                server,
                tool.name,
                tool.registered_name
            );
            return false;
        }
        self.tools
            .push_entry(mcp_tool_entry(server, tool, client, supports_images));
        true
    }

    /// Install `ToolSearch`, or fall back to direct registration when the
    /// exact-name allowlist or a name collision leaves no search surface.
    fn refresh_tool_search(&mut self) {
        if self.tool_search_installed {
            self.tools.remove_by_name(TOOL_SEARCH_NAME);
            self.tool_search_installed = false;
        }
        let (catalog_is_empty, entries) = {
            let state = self
                .mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entries: Vec<ToolSearchEntry> = state
                .catalog()
                .iter()
                .filter(|entry| self.mcp_tool_enabled(&entry.tool.registered_name))
                .map(|entry| ToolSearchEntry {
                    server: entry.server.clone(),
                    registered_name: entry.tool.registered_name.clone(),
                    description: entry.tool.description.clone(),
                    input_schema: entry.tool.input_schema.clone(),
                })
                .collect();
            (state.is_empty(), entries)
        };
        let has_deferred = self
            .mcp_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.has_deferred_servers());
        if catalog_is_empty && !has_deferred {
            return;
        }
        if !tool_search_enabled(self.enabled_tool_names.as_deref()) {
            self.register_deferred_tools_direct();
            return;
        }
        if self.tools.has(TOOL_SEARCH_NAME) {
            tracing::warn!(
                target: "cake",
                "an existing tool already uses the registered name '{TOOL_SEARCH_NAME}'; \
                 registering deferred MCP tools directly"
            );
            self.register_deferred_tools_direct();
            return;
        }
        if entries.is_empty() && !has_deferred {
            return;
        }
        self.tools
            .push_entry(tool_search_entry(Arc::new(ToolSearchCatalog::new(
                entries,
                self.mcp_runtime.clone(),
                Arc::clone(&self.mcp_tools),
                self.enabled_tool_names.clone(),
            ))));
        self.tool_search_installed = true;
    }

    /// Whether the exact-name allowlist permits one MCP tool.
    fn mcp_tool_enabled(&self, name: &str) -> bool {
        self.enabled_tool_names
            .as_ref()
            .is_none_or(|names| names.iter().any(|enabled| enabled == name))
    }

    /// Add every permitted deferred tool directly, used when search is not
    /// available. The catalog is kept so a later refresh can still diff it;
    /// names already in the registry are skipped.
    fn register_deferred_tools_direct(&mut self) {
        let supports_images = self.config.model_config.supports_images;
        let deferred = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .catalog()
            .to_vec();
        for deferred in deferred {
            if !self.mcp_tool_enabled(&deferred.tool.registered_name) {
                continue;
            }
            if self.tools.has(&deferred.tool.registered_name) {
                continue;
            }
            self.register_mcp_tool(
                &deferred.server,
                &deferred.tool,
                Arc::clone(&deferred.client),
                supports_images,
            );
        }
    }

    /// Re-list servers whose tool-change generation advanced since the last
    /// provider request, then reconcile the registry and deferred catalog.
    ///
    /// Runs between turns so every provider request carries one coherent tool
    /// set. A failed re-list keeps the previous surface: the server's tools
    /// remain usable, and the next notification tries again.
    pub(super) async fn refresh_changed_mcp_tools(&mut self) {
        self.restore_pending_mcp_tools().await;
        self.sync_mcp_servers_from_runtime();
        let changed_servers = self.changed_mcp_servers();
        for name in changed_servers {
            self.refresh_changed_mcp_server(&name).await;
        }
        self.sync_mcp_servers_from_runtime();
    }

    fn changed_mcp_servers(&self) -> Vec<String> {
        self.mcp_servers
            .iter()
            .filter(|server| {
                server.tools_generation()
                    != self
                        .mcp_tool_generations
                        .get(&server.name)
                        .copied()
                        .unwrap_or_default()
            })
            .map(|server| server.name.clone())
            .collect()
    }

    async fn refresh_changed_mcp_server(&mut self, name: &str) {
        let Some(index) = self
            .mcp_servers
            .iter()
            .position(|server| server.name == name)
        else {
            return;
        };
        let mut server = self.mcp_servers[index].clone();
        let observed = server.tools_generation();
        let previous = server.tools.clone();
        match server.reload_tools().await {
            Ok(changed) => {
                if changed {
                    self.reconcile_mcp_server_tools(&server, &previous);
                }
                if let Some(runtime) = &self.mcp_runtime {
                    runtime.update_server(server.clone());
                }
                self.mcp_servers[index] = server;
            },
            Err(error) => {
                if server.client.is_connected() {
                    tracing::warn!(
                        target: "cake",
                        "MCP server '{name}' could not refresh its tool list: {error}; keeping the previous tools"
                    );
                }
            },
        }
        self.mcp_tool_generations.insert(name.to_string(), observed);
    }

    /// Apply one server's new tool snapshot to the registry and catalog.
    ///
    /// The diff is by registered name. Removed tools disappear from the
    /// registry and the catalog, new tools join the surface appropriate to
    /// the server's exposure, and a changed definition replaces the old entry
    /// so the next request carries the new schema and description.
    fn reconcile_mcp_server_tools(&mut self, server: &McpServer, previous: &[McpTool]) {
        let advertised: HashSet<&str> = server
            .tools
            .iter()
            .map(|tool| tool.registered_name.as_str())
            .collect();
        let previous_by_name: HashMap<&str, &McpTool> = previous
            .iter()
            .map(|tool| (tool.registered_name.as_str(), tool))
            .collect();

        let mut added = 0usize;
        let mut removed = 0usize;
        let mut updated = 0usize;

        for old in previous {
            if advertised.contains(old.registered_name.as_str()) {
                continue;
            }
            removed += 1;
            self.remove_mcp_tool(&server.name, old);
        }

        for tool in &server.tools {
            match previous_by_name.get(tool.registered_name.as_str()) {
                Some(old) if *old == tool => continue,
                Some(_) => updated += 1,
                None => added += 1,
            }
            self.reconcile_mcp_tool(server, tool);
        }

        self.refresh_tool_search();
        Self::log_mcp_tool_change(&server.name, added, removed, updated);
    }

    /// Remove one tool from every model-visible surface.
    fn remove_mcp_tool(&mut self, server: &str, tool: &McpTool) {
        self.tools.remove_by_name(&tool.registered_name);
        self.mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(server, &tool.registered_name);
    }

    /// Apply one added or changed tool according to the server's exposure.
    fn reconcile_mcp_tool(&mut self, server: &McpServer, tool: &McpTool) {
        let enabled = self.mcp_tool_enabled(&tool.registered_name);
        match server.exposure {
            crate::config::mcp::McpExposure::Direct => {
                self.reconcile_direct_mcp_tool(server, tool, enabled);
            },
            crate::config::mcp::McpExposure::Deferred => {
                self.reconcile_deferred_mcp_tool(server, tool, enabled);
            },
            crate::config::mcp::McpExposure::Hidden => {},
        }
    }

    /// Replace a direct tool's registry entry.
    fn reconcile_direct_mcp_tool(&mut self, server: &McpServer, tool: &McpTool, enabled: bool) {
        self.tools.remove_by_name(&tool.registered_name);
        if enabled {
            self.register_mcp_tool(
                &server.name,
                tool,
                Arc::clone(&server.client),
                self.config.model_config.supports_images,
            );
        }
    }

    /// Replace a deferred tool's catalog entry and, when it was active, its
    /// registry entry.
    fn reconcile_deferred_mcp_tool(&mut self, server: &McpServer, tool: &McpTool, enabled: bool) {
        let active = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_active(&tool.registered_name);
        if !enabled {
            self.tools.remove_by_name(&tool.registered_name);
            self.mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&server.name, &tool.registered_name);
            return;
        }
        self.mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upsert(&server.name, tool, Arc::clone(&server.client));
        if active {
            self.tools.remove_by_name(&tool.registered_name);
            if !self.register_mcp_tool(
                &server.name,
                tool,
                Arc::clone(&server.client),
                self.config.model_config.supports_images,
            ) {
                self.mcp_tools
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .deactivate(&tool.registered_name);
            }
        } else if self.tools.has(&tool.registered_name) {
            self.tools.remove_by_name(&tool.registered_name);
            _ = self.register_mcp_tool(
                &server.name,
                tool,
                Arc::clone(&server.client),
                self.config.model_config.supports_images,
            );
        }
    }

    /// Report a reconciled tool change when anything differed.
    fn log_mcp_tool_change(server: &str, added: usize, removed: usize, updated: usize) {
        if added + removed + updated > 0 {
            tracing::info!(
                target: "cake",
                "MCP server '{server}' changed its tools: {added} added, {removed} removed, {updated} updated"
            );
        }
    }

    /// Re-register tools that were active before this invocation.
    ///
    /// Names are revalidated against the live catalog and the current
    /// allowlist; a server that disappeared, changed exposure, or had a tool
    /// removed is ignored rather than failing the resume.
    pub fn with_active_mcp_tools(mut self, names: impl IntoIterator<Item = String>) -> Self {
        if self.tool_context.sandbox_policy() == SandboxPolicy::ReadOnly {
            return self;
        }
        for name in names {
            self.restore_active_mcp_tool(name);
        }
        self
    }

    fn restore_active_mcp_tool(&mut self, name: String) {
        if !self.mcp_tool_enabled(&name) {
            tracing::debug!(
                target: "cake",
                "Ignoring restored MCP tool '{name}': excluded by the tool allowlist"
            );
            return;
        }
        if self.tools.has(&name) {
            self.mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .activate(&name);
            return;
        }
        let cataloged = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&name)
            .is_some();
        if cataloged {
            _ = self.activate_restored_mcp_tool(&name);
            return;
        }
        if self
            .mcp_runtime
            .as_ref()
            .is_some_and(|runtime| runtime.owns_tool(&name))
        {
            self.mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queue_restore(name);
            return;
        }
        tracing::debug!(
            target: "cake",
            "Ignoring restored MCP tool '{name}': not present in the live deferred catalog"
        );
    }

    fn activate_restored_mcp_tool(&mut self, name: &str) -> bool {
        if !self.mcp_tool_enabled(name) {
            return false;
        }
        let Some(deferred) = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
        else {
            return false;
        };
        if !self.register_mcp_tool(
            &deferred.server,
            &deferred.tool,
            Arc::clone(&deferred.client),
            self.config.model_config.supports_images,
        ) {
            return false;
        }
        self.mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .activate(name)
    }

    /// Connect the lazy servers that own restored active tools, then register
    /// those tools before the first provider request.
    pub(super) async fn restore_pending_mcp_tools(&mut self) {
        let pending = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_restored();
        if pending.is_empty() {
            return;
        }
        if let Some(runtime) = self.mcp_runtime.clone() {
            runtime.connect_for_tools(&pending).await;
            self.sync_mcp_servers_from_runtime();
        }
        for name in pending {
            if self.activate_restored_mcp_tool(&name) {
                tracing::info!(target: "cake", "Restored MCP tool '{name}'");
            }
        }
    }

    fn sync_mcp_servers_from_runtime(&mut self) {
        let Some(runtime) = self.mcp_runtime.clone() else {
            return;
        };
        runtime.refresh_health();
        let connected = runtime.connected_servers();
        let mut removed = false;
        let mut kept = Vec::new();
        for old in std::mem::take(&mut self.mcp_servers) {
            let still_connected = connected
                .iter()
                .any(|server| server.name == old.name && Arc::ptr_eq(&server.client, &old.client));
            if still_connected {
                kept.push(old);
                continue;
            }
            self.remove_mcp_server_tools(&old);
            removed = true;
        }
        self.mcp_servers = kept;
        let mut added = false;
        for server in connected {
            if self
                .mcp_servers
                .iter()
                .any(|existing| existing.name == server.name)
            {
                continue;
            }
            self.mcp_tool_generations
                .insert(server.name.clone(), server.tools_generation());
            self.reconcile_mcp_server_tools(&server, &[]);
            self.mcp_servers.push(server);
            added = true;
        }
        if removed && !added {
            self.refresh_tool_search();
        }
    }

    fn remove_mcp_server_tools(&mut self, server: &McpServer) {
        for tool in &server.tools {
            self.remove_mcp_tool(&server.name, tool);
        }
        self.mcp_tool_generations.remove(&server.name);
        tracing::warn!(
            target: "cake",
            "MCP server '{}' is unavailable; removing its tools",
            server.name
        );
    }

    /// Register tools selected by a `ToolSearch` call before the next request.
    /// A successful batch is appended to the session so resume can restore it.
    fn activate_pending_mcp_tools(&mut self) -> anyhow::Result<()> {
        self.sync_mcp_servers_from_runtime();
        let selected = self
            .mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_activations();
        if selected.is_empty() {
            return Ok(());
        }
        let supports_images = self.config.model_config.supports_images;
        let mut activated = Vec::new();
        for name in selected {
            if !self.mcp_tool_enabled(&name) {
                continue;
            }
            let already_active = self
                .mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_active(&name);
            if already_active {
                continue;
            }
            let Some(deferred) = self
                .mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&name)
                .cloned()
            else {
                continue;
            };
            if !self.register_mcp_tool(
                &deferred.server,
                &deferred.tool,
                Arc::clone(&deferred.client),
                supports_images,
            ) {
                continue;
            }
            self.mcp_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .activate(&name);
            activated.push(name);
        }
        if activated.is_empty() {
            return Ok(());
        }
        activated.sort_unstable();
        let record = SessionRecord::McpToolsActivated {
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            timestamp: crate::types::Timestamp::now(),
            tools: activated,
        };
        self.persist_record(&record)
    }

    /// Restrict the registry to an exact-name allowlist. An absent selection
    /// leaves the registry unchanged; an empty selection removes every tool.
    pub fn with_enabled_tools(mut self, enabled_tools: Option<&[String]>) -> Self {
        self.enabled_tool_names = enabled_tools.map(<[String]>::to_vec);
        self.mcp_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .deactivate_disallowed(enabled_tools);
        if let Some(enabled_tools) = enabled_tools {
            self.tools.retain_enabled_tools(enabled_tools);
        }
        self.refresh_tool_search();
        self.install_skill_search();
        self
    }

    /// Returns the resolved provider model identifier.
    pub fn model_name(&self) -> &str {
        &self.config.model_config.model
    }

    pub fn session_telemetry_settings(
        &self,
        output_format: OutputFormat,
        model_config: Option<String>,
    ) -> SessionTelemetrySettings {
        SessionTelemetrySettings {
            api_type: self.config.model_config.api_type,
            output_format,
            max_output_tokens: self.config.model_config.max_output_tokens,
            reasoning_effort: self.config.model_config.reasoning_effort,
            reasoning_max_tokens: self.config.model_config.reasoning_max_tokens,
            model_config,
            base_url: Some(self.config.model_config.base_url.clone()),
        }
    }

    /// Returns the session ID.
    pub const fn session_id(&self) -> uuid::Uuid {
        self.session_id
    }

    /// Returns accumulated usage across all API calls.
    pub const fn total_usage(&self) -> &Usage {
        &self.total_usage
    }

    /// Returns the usage reported by the most recent provider attempt, if any.
    ///
    /// The provider's `input_tokens` for that turn is the full request size
    /// (system prompt, tool schemas, and history), which is the current
    /// context occupancy after the turn.
    pub const fn last_usage(&self) -> Option<Usage> {
        self.last_usage
    }

    /// The measured request behind the most recent complete main-agent usage.
    pub(super) const fn last_measurement(&self) -> Option<&MeasuredInput> {
        self.last_measurement.as_ref()
    }

    /// Returns the configured model context window in tokens, if set.
    pub const fn context_window(&self) -> Option<u32> {
        self.config.model_config.context_window
    }

    /// Returns the token budget remaining in the configured context window.
    ///
    /// Computed from the input tokens of the most recent provider attempt:
    /// the provider's count of the full request just sent. The next request grows
    /// the context by its own output and any client-added tool outputs, which
    /// cake does not tokenize, so callers should reserve a buffer (for example
    /// compact when remaining falls below a threshold) rather than estimate
    /// that delta. `None` when no window is configured or before the first
    /// turn; never negative when configured (saturates at zero once usage
    /// meets or exceeds the window).
    pub fn context_remaining_tokens(&self) -> Option<u64> {
        match (self.context_window(), self.last_usage) {
            (Some(window), Some(usage)) => {
                Some(u64::from(window).saturating_sub(usage.input_tokens))
            },
            _ => None,
        }
    }

    /// Returns the number of API calls made.
    pub const fn turn_count(&self) -> u32 {
        self.turn_count
    }

    /// Take the most recent next-request capture, if a main-agent turn produced
    /// one.
    pub const fn take_request_capture(&mut self) -> Option<RequestCapture> {
        self.request_capture.take()
    }

    /// Enable or disable building the next-request body.
    ///
    /// The capture only serves a later `--reuse-last-request` run, which must
    /// persist the session. A run that does not persist one skips the work.
    pub const fn with_request_capture(mut self, enabled: bool) -> Self {
        self.capture_requests = enabled;
        self
    }

    /// Sets the session ID for a restored session.
    ///
    /// Use this when continuing a previous session to preserve the session ID.
    pub fn with_session_id(mut self, id: uuid::Uuid) -> Self {
        self.session_id = id;
        if let Some(lookup) = &mut self.summary_lookup {
            lookup.session_id = id.to_string();
        }
        if let Some(telemetry) = &mut self.telemetry {
            telemetry.context.session_id = id.to_string();
        }
        self
    }

    /// Set the active session's transcript path for compacted-history lookup.
    ///
    /// The deterministic lookup note uses the current session ID at projection
    /// time, so this stays aligned after [`Self::with_session_id`].
    pub fn with_session_transcript_path(mut self, path: PathBuf) -> Self {
        self.summary_lookup = Some(HistoricalSummaryLookup::new(
            self.session_id.to_string(),
            path,
        ));
        self
    }

    /// Sets the task ID for the current invocation.
    pub const fn with_task_id(mut self, id: uuid::Uuid) -> Self {
        self.task_id = id;
        self
    }

    /// Sets the nesting depth for child-agent execution.
    pub const fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// Attach the supervisor handle bound to this agent's session.
    pub fn with_subagent_supervisor(mut self, supervisor: Option<SubagentSupervisor>) -> Self {
        self.subagent_supervisor = supervisor;
        self
    }

    /// Remove Bash and `BashSession` when no command-policy gate is available.
    pub fn without_bash_tools(mut self) -> Self {
        self.tools.remove_bash_tools();
        self
    }

    /// Start the session-title job for this user message without cancelling
    /// an earlier in-flight job on follow-up prompts.
    fn begin_title_generation(&mut self, item: &ConversationItem) {
        if let Some(job) = self.title_job.take() {
            self.title_pending = job.start(item);
        }
    }

    /// Reset task-scoped agent state before a new serve task starts.
    ///
    /// Session-scoped state such as history, activated skills, the prompt
    /// prefix, the last usage, and a still-compatible request measurement
    /// stays in place. Usage, turn and tool counters, permission denials, and
    /// the request capture describe one task, so the next `task_complete`,
    /// telemetry summary, and capture start from zero.
    pub(crate) fn begin_task(&mut self, task_id: uuid::Uuid, prompt_id: Option<&str>) {
        self.task_id = task_id;
        self.prompt_id = prompt_id.map(ToOwned::to_owned);
        self.total_usage = Usage::default();
        self.turn_count = 0;
        self.tool_call_count = 0;
        self.permission_denials.clear();
        self.request_capture = None;
        self.retain_compatible_measurement();
    }

    /// Drop the request measurement when the next task cannot reuse it.
    ///
    /// Between serve tasks the history only appends, so a measurement remains
    /// the right anchor while its effective request surface still matches and
    /// every covered item is still projected. Checkpoint activation clears the
    /// measurement directly because it replaces the projection.
    fn retain_compatible_measurement(&mut self) {
        let Some(measured) = self.last_measurement.as_ref() else {
            return;
        };
        let covered_item_count = measured.covered_item_count;
        let surface = measured.surface.clone();
        let compatible = covered_item_count <= self.conversation.history().len()
            && surface == self.request_surface(TurnMode::Normal);
        if !compatible {
            self.last_measurement = None;
        }
    }

    /// The effective request surface for a turn mode.
    ///
    /// The fixed token estimate cannot stand in for this identity because two
    /// different tool definitions can produce the same estimate.
    fn request_surface(&self, turn_mode: TurnMode) -> MeasuredSurface {
        MeasuredSurface {
            model: self.config.model_config.model.clone(),
            tool_registry_revision: self.tools.revision(),
            tools_disabled: turn_mode.tools_disabled(),
            schema_attached: self.native_constraint_attached(turn_mode),
        }
    }

    /// The fixed request-token estimate for a turn mode.
    ///
    /// Reuses the memoized estimate until the tool registry or the attached
    /// output schema changes.
    fn fixed_tokens_for_turn(&mut self, turn_mode: TurnMode) -> u64 {
        let tools_disabled = turn_mode.tools_disabled();
        let registry_revision = self.tools.revision();
        let schema_attached = self.native_constraint_attached(turn_mode);
        let cached = match self.fixed_tokens {
            Some(cache)
                if cache.registry_revision == registry_revision
                    && cache.tools_disabled == tools_disabled
                    && cache.schema_attached == schema_attached =>
            {
                Some(cache.tokens)
            },
            _ => None,
        };
        if let Some(tokens) = cached {
            return tokens;
        }
        let tool_schemas = if tools_disabled {
            &[]
        } else {
            self.tools.definitions()
        };
        let output_schema = schema_attached
            .then(|| self.output_schema.as_deref().map(|schema| &schema.raw))
            .flatten();
        let tokens = fixed_request_tokens(&FixedRequest {
            tool_schemas,
            output_schema,
        });
        self.fixed_tokens = Some(FixedTokensCache {
            registry_revision,
            tools_disabled,
            schema_attached,
            tokens,
        });
        tokens
    }

    /// Replace the per-invocation telemetry writer and identity.
    pub fn set_session_telemetry(
        &mut self,
        writer: SessionTelemetryWriter,
        invocation_id: uuid::Uuid,
    ) {
        let context = SessionTelemetryContext {
            session_id: self.session_id.to_string(),
            invocation_id: invocation_id.to_string(),
        };
        let writer = Arc::new(SharedSessionTelemetryWriter::new(writer));
        self.telemetry = Some(AgentTelemetry {
            context: context.clone(),
            writer: Arc::clone(&writer),
        });
        if let Some(pipeline) = self.tool_context.gates.clone() {
            let gate_sink = GateTelemetrySink::new(Arc::clone(&writer), context);
            pipeline.install_telemetry_sink(gate_sink.clone());
            for startup in pipeline.startup_records() {
                gate_sink.record_startup(startup);
            }
        }
    }

    /// Drop the current telemetry identity, for example when the next serve
    /// task cannot open the sidecar.
    pub fn clear_session_telemetry(&mut self) {
        self.telemetry = None;
        if let Some(pipeline) = &self.tool_context.gates {
            pipeline.clear_telemetry_sink();
        }
    }

    /// Replace the task-scoped hook runner.
    pub fn set_hook_runner(&mut self, runner: Arc<HookRunner>) {
        self.hook_runner = Some(runner);
    }

    /// Sets the resolved `[[models]]` entry name for this run, reported on the
    /// `task_start` record so a live stream consumer can name the model
    /// serving the run.
    pub fn with_model_config_name(mut self, name: String) -> Self {
        self.model_config_name = Some(name);
        self
    }

    /// Sets the usage of the most recent provider attempt (for restored sessions).
    pub const fn with_last_usage(mut self, usage: Option<Usage>) -> Self {
        self.last_usage = usage;
        self
    }

    /// Applies user-configured agent-loop resource limits that were already
    /// resolved while loading settings.
    pub const fn with_limits(mut self, limits: &ResolvedLimits) -> Self {
        self.max_turns = limits.max_turns;
        self.max_tool_calls = limits.max_tool_calls;
        self
    }

    /// Applies the user-configured per-request image budgets.
    pub const fn with_image_policy(mut self, policy: &ResolvedImagePolicy) -> Self {
        self.image_policy = *policy;
        self
    }

    /// Build the prompt-attachment validator for a serve owner.
    pub(crate) fn prompt_image_validator(
        &self,
        blobs: crate::config::BlobStore,
    ) -> crate::clients::PromptImageValidator {
        crate::clients::PromptImageValidator::new(
            Arc::clone(&self.tool_context),
            self.image_policy,
            self.config.model_config.supports_images,
            self.model_name().to_string(),
            self.tool_context.limits.read_image_max_bytes,
            blobs,
        )
    }

    /// Replace the built-in base summary instructions for checkpoint summaries.
    ///
    /// Mandatory budget guidance, return-only wrapping, corrections, and final
    /// validation remain independent of the supplied text.
    pub fn with_compaction_summary_instructions(mut self, instructions: Option<String>) -> Self {
        self.compaction_summary_instructions = instructions;
        self
    }

    /// Validate and apply the loaded automatic compaction policy and an
    /// optional separate summarizer configuration.
    ///
    /// `summarizer` selects the provider, credentials, model, and effort for
    /// checkpoint summaries. `None` uses the conversation configuration. Only
    /// `max_output_tokens` changes for the summary request.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid policy, enabled compaction without a
    /// context window, or a summarizer backend that cannot bound a summary.
    pub fn with_compaction(
        mut self,
        policy: CompactionPolicy,
        summarizer: Option<ResolvedModelConfig>,
    ) -> anyhow::Result<Self> {
        let window = self.config.model_config.context_window;
        let resolved = policy.validate(window)?;
        if resolved.enabled && window.is_none() {
            anyhow::bail!(
                "automatic compaction is enabled for model '{}' but no context_window is \
                 configured",
                self.config.model_config.model
            );
        }
        if resolved.enabled {
            let summary_config = summarizer.as_ref().unwrap_or(&self.config);
            crate::clients::compaction::validate_summary_backend(summary_config)?;
        }
        self.compaction_policy = Some(policy);
        self.compaction_summarizer_config = summarizer.map(Box::new);
        self.resolved_compaction_policy = Some(resolved);
        Ok(self)
    }

    /// Restores raw history and the latest checkpoint from a session seed.
    ///
    /// Restore and fork both use this so a checkpointed session projects the
    /// same request context a live run would.
    pub fn with_context_seed(mut self, seed: crate::types::ContextSeed) -> anyhow::Result<Self> {
        self.conversation.with_restored_context(seed)?;
        self.last_measurement = None;
        self.sync_tool_output_store();
        Ok(self)
    }

    /// Close every tool call the conversation left without an output.
    ///
    /// A live owner keeps one conversation across tasks, so an interrupt or a
    /// failed batch can leave a recorded call with no result. The next provider
    /// request would carry an incomplete exchange. Each open call receives one
    /// synthetic failed output; completed outputs are preserved and no tool
    /// runs again. Call this at task teardown, before idle, and before the next
    /// prompt.
    ///
    /// # Errors
    ///
    /// Returns an error when pairing is ambiguous, an unfinished call predates
    /// the active checkpoint, or a repair record cannot be persisted or
    /// streamed. Every repair is appended to the conversation before the first
    /// write, so a partial write never duplicates a later repair.
    pub fn repair_unfinished_tool_calls(&mut self) -> anyhow::Result<()> {
        let repairs = self.conversation.repair_unfinished_tool_calls()?;
        let mut first_error = None;
        for item in repairs {
            if let Err(error) = self.stream_item(&item)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Rebuild the retrieval index from the canonical conversation history.
    fn sync_tool_output_store(&self) {
        self.tool_outputs
            .replace(self.conversation.tool_output_entries());
    }

    /// Whether this turn's request may replace an oversized result with its
    /// cached summary.
    ///
    /// A summary tells the model to call `ReadToolOutput`, so projection is
    /// unavailable whenever that tool is not in the request: `--no-tools`, an
    /// exact selection without a phase-one tool, or a tools-disabled turn.
    fn tool_projection_available(&self, turn_mode: TurnMode) -> bool {
        !turn_mode.tools_disabled() && self.tools.has(READ_TOOL_OUTPUT_NAME)
    }

    /// Replace retired history with a validated checkpoint and invalidate both
    /// request measurements that described the pre-checkpoint projection.
    ///
    /// # Errors
    ///
    /// Returns an error when the checkpoint envelope is invalid.
    pub(super) fn activate_checkpoint(
        &mut self,
        checkpoint: crate::types::compaction::CompactionData,
    ) -> anyhow::Result<()> {
        self.conversation.activate_checkpoint(checkpoint)?;
        self.last_measurement = None;
        self.last_usage = None;
        self.request_capture = None;
        Ok(())
    }

    /// Number of inline images in the request-visible conversation history.
    ///
    /// A run whose model lacks image support warns from this count before the
    /// first request. Request builders omit those images without rewriting the
    /// stored session.
    pub(crate) fn history_image_count(&self) -> usize {
        self.conversation
            .request_context(false, self.summary_lookup.as_ref())
            .iter()
            .map(ConversationItem::image_count)
            .sum()
    }

    /// The image sequence in the next normal request's projected history.
    ///
    /// Serve attachment admission combines this with the prompts already
    /// queued so a new prompt sees the same source order the request planner
    /// will. The returned parts are cloned because admission runs before the
    /// task future borrows the conversation.
    pub(crate) fn request_image_parts(&self) -> Vec<ImagePart> {
        self.conversation
            .request_context(
                self.tool_projection_available(TurnMode::Normal),
                self.summary_lookup.as_ref(),
            )
            .iter()
            .flat_map(|item| match item {
                ConversationItem::Message { images, .. }
                | ConversationItem::FunctionCallOutput { images, .. } => images.as_slice(),
                ConversationItem::FunctionCall { .. } | ConversationItem::Reasoning { .. } => &[],
            })
            .cloned()
            .collect()
    }

    /// Set the skill locations for path-watching `SkillActivated` records.
    ///
    /// These paths are checked when the Read tool is used. If the model reads
    /// a SKILL.md that matches a known skill path, a `SkillActivated` record is
    /// emitted once per skill per session.
    pub fn with_skill_locations(mut self, locations: HashMap<PathBuf, Skill>) -> Self {
        self.skill_locations = Arc::new(locations);
        self.install_skill_search();
        self
    }

    /// Install `SkillSearch` when the catalog is visible and the run can read
    /// a `SKILL.md`. The tool searches metadata only; it never opens a body.
    fn install_skill_search(&mut self) {
        if self.skill_search_installed {
            self.tools.remove_by_name(SKILL_SEARCH_NAME);
            self.skill_search_installed = false;
        }
        if self.skill_locations.is_empty()
            || !skill_search_enabled(self.enabled_tool_names.as_deref())
            || (!self.tools.has("Read") && !self.tools.has("Bash"))
        {
            return;
        }
        if self.tools.has(SKILL_SEARCH_NAME) {
            tracing::warn!(
                target: "cake",
                "an existing tool already uses the registered name '{SKILL_SEARCH_NAME}'; \
                 skill catalog omissions are disabled"
            );
            return;
        }
        let entries: Vec<SkillSearchEntry> = self
            .skill_locations
            .values()
            .map(|skill| SkillSearchEntry {
                name: skill.name.clone(),
                description: skill.description.clone(),
                location: skill.location.clone(),
            })
            .collect();
        self.tools.push_entry(skill_search_entry(entries));
        self.skill_search_installed = true;
    }

    /// Seeds the set of skill names already activated in this session.
    ///
    /// Restore and fork construction pass the names recorded in the source
    /// session, so a continued run does not re-emit a "first observed"
    /// `SkillActivated` record for skills activated before the interruption.
    ///
    /// Replaces the backing set instead of mutating it, so call this only
    /// during construction, before the agent runs. Anything holding a clone
    /// of the original set would not see a later replacement.
    pub fn with_activated_skills(mut self, names: HashSet<String>) -> Self {
        self.activated_skills = Arc::new(Mutex::new(names));
        self
    }

    /// Enables command hooks for lifecycle and tool-call events.
    pub fn with_hook_runner(mut self, runner: Arc<HookRunner>) -> Self {
        self.hook_runner = Some(runner);
        self
    }

    /// Constrains the final response to validate against a compiled JSON
    /// Schema. Intermediate tool-use turns are unaffected.
    pub fn set_output_schema(&mut self, schema: Arc<OutputSchema>) {
        self.output_schema = Some(schema);
    }

    /// Sets the provider-level tool choice for subsequent requests without
    /// changing the registered or enabled tool set.
    pub const fn set_tool_choice(&mut self, choice: ToolChoice) {
        self.tool_choice = Some(choice);
    }

    /// Append hook-provided developer context before the next provider request.
    ///
    /// Returns the items that were appended so a caller that needs live
    /// persistence can feed them to the same streaming path as other
    /// conversation items. Empty contexts append nothing.
    pub fn append_developer_context(&mut self, contexts: Vec<String>) -> Vec<ConversationItem> {
        let task_id = self.task_id.to_string();
        self.conversation
            .append_developer_context(contexts, Some(&task_id))
    }

    /// Append developer context stating the output-schema requirement for the
    /// final response. Returns the item so the caller can persist its
    /// prompt-context record at the append point. Empty when no schema is
    /// attached.
    pub fn append_output_schema_context(&mut self) -> Vec<ConversationItem> {
        let Some(schema) = &self.output_schema else {
            return Vec::new();
        };
        let schema_json =
            serde_json::to_string_pretty(&schema.raw).unwrap_or_else(|_| schema.raw.to_string());
        let message = format!(
            "The final response for this task (the last assistant message, \
             after all tool use is complete) must be a single JSON document \
             that validates against the following JSON Schema (draft 2020-12). \
             Respond with only the JSON document: no Markdown code fences and \
             no surrounding prose. Intermediate tool use and reasoning are \
             unaffected by this requirement.\n\n{schema_json}"
        );
        let task_id = self.task_id.to_string();
        self.conversation
            .append_developer_context(vec![message], Some(&task_id))
    }

    /// Enables streaming JSON output with a callback that can stop the run.
    ///
    /// Unlike the infallible `with_streaming_json` builder, errors from the
    /// callback propagate through the agent loop so the CLI can leave scope
    /// normally.
    pub(crate) fn with_fallible_streaming_json(
        mut self,
        callback: impl Fn(&str) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.observer.set_fallible_streaming_json(callback);
        self
    }

    /// Enables live append-only persistence for each emitted task record.
    pub fn with_persist_callback(
        mut self,
        callback: impl FnMut(&SessionRecord) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.observer.set_persist_callback(callback);
        self
    }

    /// Enables human-readable progress updates for recoverable agent-loop events.
    pub fn with_progress_callback(
        mut self,
        callback: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        self.observer.set_progress(callback);
        self
    }

    /// Enables a pre-attempt health check, typically backed by the session writer.
    ///
    /// The runner calls it before every provider attempt, including retries and
    /// summary batches. An error is terminal and sends nothing.
    pub fn with_health_callback(
        mut self,
        callback: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.observer.set_health_callback(callback);
        self
    }

    pub(super) fn health_callback(&self) -> Option<HealthCallback> {
        self.observer.health_callback()
    }

    pub(super) fn ensure_healthy(&self) -> anyhow::Result<()> {
        self.observer.ensure_healthy()
    }

    /// Enables best-effort session telemetry sidecar writing.
    ///
    /// The writer is shared with a gate telemetry sink installed into the
    /// tool context, so gate decisions are recorded as soon as a check
    /// completes instead of waiting for the tool result.
    /// Emit a task record to persistence and streaming sinks.
    fn stream_record(&mut self, record: StreamRecord) -> anyhow::Result<()> {
        self.observer.stream_record(record)
    }

    /// Persist a session-only audit record without emitting it to stream-json.
    fn persist_record(&mut self, record: &SessionRecord) -> anyhow::Result<()> {
        self.observer.persist_record(record)
    }

    /// Stream a conversation item as JSON via the streaming callback, if set.
    fn stream_item(&mut self, item: &ConversationItem) -> anyhow::Result<()> {
        if !self.observer.is_active() {
            return Ok(());
        }
        self.observer.stream_item(item)
    }

    fn stream_item_without_persisting(&self, item: &ConversationItem) -> anyhow::Result<()> {
        let Some(sink) = self.observer.streaming_sink() else {
            return Ok(());
        };
        sink.emit(&StreamRecord::from_conversation_item(item))
    }

    fn stream_item_with_replay(
        &mut self,
        item: &ConversationItem,
        replay: Option<ReplaySafety>,
    ) -> anyhow::Result<()> {
        if !self.observer.is_active() {
            return Ok(());
        }
        self.observer.stream_item_with_replay(item, replay)
    }

    /// Retract a partial assistant stream that never became a message.
    pub(super) fn stream_message_aborted(&self, ids: &[Option<String>]) -> anyhow::Result<()> {
        let Some(sink) = self.observer.streaming_sink() else {
            return Ok(());
        };
        let timestamp = crate::types::Timestamp::now();
        if ids.is_empty() {
            return sink.emit(&StreamRecord::MessageAborted(MessageAbortedData {
                task_id: self.task_id.to_string(),
                id: None,
                timestamp,
            }));
        }
        for id in ids {
            sink.emit(&StreamRecord::MessageAborted(MessageAbortedData {
                task_id: self.task_id.to_string(),
                id: id.clone(),
                timestamp,
            }))?;
        }
        Ok(())
    }

    fn report_progress(&self, message: &str) {
        self.observer.report_progress(message);
    }

    /// Emit the task start record.
    ///
    /// The status keeps a successful durable append distinct from the stream
    /// result, so the lifecycle still closes a task whose start reached the
    /// session file before stdout failed.
    pub(crate) fn emit_task_start_record(&mut self) -> TaskStartEmit {
        let prompt_prefix = self.prompt_prefix_data();
        let record = StreamRecord::TaskStart(TaskStartData {
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            prompt_id: self.prompt_id.clone(),
            timestamp: crate::types::Timestamp::now(),
            model: Some(self.config.model_config.model.clone()),
            model_config: self.model_config_name.clone(),
            prompt_prefix,
        });

        let (recorded, result) = self.observer.stream_record_with_status(record);
        TaskStartEmit { recorded, result }
    }

    fn prompt_prefix_data(&self) -> Option<Box<PromptPrefixData>> {
        let fingerprint = self.prompt_prefix_fingerprint.as_ref()?;
        let messages = self.conversation.leading_prompt_messages();
        let (role, system_prompt) = messages.first()?;
        if *role != Role::System {
            return None;
        }
        let developer_messages: Vec<String> = messages
            .iter()
            .filter(|(role, _)| matches!(role, Role::Developer))
            .map(|(_, content)| content.clone())
            .collect();
        let stable_developer_count = self
            .prompt_prefix_stable_developer_count
            .min(developer_messages.len());
        let runtime_context = self.prompt_prefix_runtime && stable_developer_count > 0;
        let stable_len = if runtime_context {
            stable_developer_count.saturating_sub(1)
        } else {
            stable_developer_count
        };
        Some(Box::new(PromptPrefixData {
            stable_developer_count,
            runtime_context,
            stable_prompt_hash: prompt_prefix_hash(
                system_prompt,
                &developer_messages[..stable_len],
            ),
            context_fingerprint: fingerprint.clone(),
            decision: self.prompt_prefix_decision,
        }))
    }

    /// Emit the stable prompt-context records before hooks append their
    /// context.
    pub fn emit_stable_prompt_context_records(&mut self) -> anyhow::Result<()> {
        let contents: Vec<String> = self
            .conversation
            .history()
            .iter()
            .take_while(|item| {
                matches!(
                    item,
                    ConversationItem::Message {
                        role: Role::System | Role::Developer,
                        ..
                    }
                )
            })
            .filter_map(|item| match item {
                ConversationItem::Message {
                    role: Role::Developer,
                    content,
                    ..
                } => Some(content.clone()),
                _ => None,
            })
            .collect();
        let developer_count = contents.len();
        self.persist_prompt_context_contents(contents)?;
        self.prompt_prefix_stable_developer_count = developer_count;
        Ok(())
    }

    /// Persist developer-context items appended by a hook or the output
    /// schema. Prompt-context records are audit-only and keep the task that
    /// appended them.
    pub fn persist_prompt_context_records(
        &mut self,
        items: &[ConversationItem],
    ) -> anyhow::Result<()> {
        let contents: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Message {
                    role: Role::Developer,
                    content,
                    ..
                } => Some(content.clone()),
                _ => None,
            })
            .collect();
        self.persist_prompt_context_contents(contents)
    }

    fn persist_prompt_context_contents(
        &mut self,
        contents: impl IntoIterator<Item = String>,
    ) -> anyhow::Result<()> {
        let timestamp = crate::types::Timestamp::now();
        let session_id = self.session_id.to_string();
        let task_id = self.task_id.to_string();
        for content in contents {
            self.persist_record(&SessionRecord::PromptContext {
                session_id: session_id.clone(),
                task_id: task_id.clone(),
                role: Role::Developer,
                content,
                timestamp,
            })?;
        }
        Ok(())
    }

    /// Persist the repair outputs synthesized while restoring history and
    /// return them for streaming once the task boundary opens.
    ///
    /// A restored conversation can contain a function call whose output the
    /// previous process never persisted. Restoring history closes each such
    /// call in memory. Persist those outputs before any new prompt context so
    /// the session file's audit order matches live history, then stream them
    /// after `task_start` so they stay inside the task that continues the
    /// conversation.
    pub fn persist_history_repair_records(&mut self) -> anyhow::Result<Vec<ConversationItem>> {
        let repairs = self.conversation.take_pending_repairs();
        for item in &repairs {
            self.persist_record(&SessionRecord::from(StreamRecord::from_conversation_item(
                item,
            )))?;
        }
        Ok(repairs)
    }

    /// Stream already-persisted repair outputs without writing them again.
    pub fn stream_history_repair_records(
        &self,
        repairs: &[ConversationItem],
    ) -> anyhow::Result<()> {
        for item in repairs {
            self.stream_item_without_persisting(item)?;
        }
        Ok(())
    }

    /// Emit the task completion record with success/error and usage stats.
    ///
    /// A successful completion clears mid-task retry suppression while
    /// preserving optional suppression and any pending optional retry.
    pub fn emit_task_complete_record(
        &mut self,
        outcome: TaskOutcome,
        duration_ms: u64,
    ) -> anyhow::Result<()> {
        if matches!(&outcome, TaskOutcome::Success { .. }) {
            self.compaction_retry.clear_mid_task_on_completion();
        }
        let permission_denials = if self.permission_denials.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.permission_denials))
        };
        let record = StreamRecord::TaskComplete(TaskCompleteData {
            outcome,
            duration_ms,
            turn_count: self.turn_count,
            tool_call_count: Some(self.tool_call_count),
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            usage: self.total_usage,
            permission_denials,
        });

        self.stream_record(record)
    }

    /// Emit the final telemetry summary for this CLI invocation.
    pub fn emit_session_summary_telemetry(
        &mut self,
        success: bool,
        duration_ms: u64,
        error: Option<String>,
    ) {
        let Some(context) = self.telemetry_context() else {
            return;
        };
        let record = SessionTelemetryRecord::SessionSummary {
            session_id: context.session_id,
            invocation_id: context.invocation_id,
            timestamp: crate::types::Timestamp::now(),
            success,
            duration_ms,
            turn_count: self.turn_count,
            usage: self.total_usage,
            error,
        };
        self.append_telemetry_record(&record);
    }
}
