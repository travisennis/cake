//! Session construction from CLI arguments.
//!
//! Provides `impl CodingAssistant` methods that resolve a [`RunPlan`] and
//! assemble agent/session pairs for new, restored, and forked runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tracing::info;

use crate::cli::context_identity;
use crate::cli::run_mode::{RunMode, SessionPersistencePlan};
use crate::clients::{Agent, AgentBlueprint, AgentIdentity, SpawnScope, SubagentSupervisor};
use crate::config::provider_identity::{self, SessionProviderIdentityCheck};
use crate::config::proxy::ProxyRoute;
use crate::config::{DataDir, ModelConfig, ModelDefinition, ResolvedModelConfig, Session};
use crate::types::compaction::CompactionRecoveryEvidence;
use crate::types::{
    ContextIdentity, PromptPrefixDecision, ProviderIdentity, Role, SessionLineage, SessionRecord,
    StoredPromptPrefix, prompt_prefix_hash,
};

/// A fully assembled agent, session, and persistence plan ready for execution.
pub struct RunSession {
    pub(crate) agent: Agent,
    pub(crate) session: Session,
    pub(crate) persistence: Option<SessionPersistencePlan>,
    /// Sanitized identity resolved for this invocation, including a legacy
    /// session whose stored snapshot is absent.
    pub(crate) effective_provider_identity: Option<ProviderIdentity>,
    /// Whether a resume or fork accepted a changed provider identity for this
    /// invocation only.
    pub(crate) session_model_change_override: bool,
    /// Complete stored prefix candidates from the restored session, newest first.
    pub(crate) stored_prompt_prefixes: Vec<StoredPromptPrefix>,
    /// Whether the current prompt includes the runtime-context message.
    pub(crate) include_runtime_context: bool,
    /// Whether this run created, reused, or rebuilt the leading prefix.
    pub(crate) prompt_prefix_decision: PromptPrefixDecision,
    /// Conversation model configuration after restore and CLI overrides. Used
    /// to derive a separate compaction summarizer configuration. Boxed to keep
    /// the run future small.
    pub(crate) resolved: Box<ResolvedModelConfig>,
    /// Durable retry evidence restored from the source session.
    pub(crate) compaction_recovery: CompactionRecoveryEvidence,
}

impl RunSession {
    /// Attach a compiled `--output-schema` to the agent, if one was given.
    pub(crate) fn attach_output_schema(
        &mut self,
        schema: Option<&Arc<crate::config::OutputSchema>>,
    ) {
        if let Some(schema) = schema {
            self.agent.set_output_schema(Arc::clone(schema));
        }
    }

    /// Attach the run's `--tool-choice`, if one was given.
    pub(crate) const fn attach_tool_choice(&mut self, choice: Option<crate::clients::ToolChoice>) {
        if let Some(choice) = choice {
            self.agent.set_tool_choice(choice);
        }
    }

    /// Reuse the stored leading prompt prefix when every gate passes.
    ///
    /// Reuse requires an exact full context-identity match, a known and
    /// unchanged provider identity, identical stable bytes, and the same
    /// runtime-message presence. The runtime message itself is always rebuilt
    /// from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns an error when the replacement prefix cannot be applied to the
    /// restored conversation.
    pub(crate) fn apply_prompt_prefix_reuse(
        &mut self,
        refresh_context: bool,
        current_identity: &ContextIdentity,
        provider_identity_unchanged: bool,
    ) -> anyhow::Result<bool> {
        let reused = self.try_reuse_prompt_prefix(
            refresh_context,
            current_identity,
            provider_identity_unchanged,
        )?;
        let decision = if reused {
            PromptPrefixDecision::Reused
        } else {
            self.prompt_prefix_decision
        };
        self.prompt_prefix_decision = decision;
        self.agent.set_prompt_prefix_metadata(
            context_identity::fingerprint(current_identity),
            decision,
            self.include_runtime_context,
        );
        Ok(reused)
    }

    fn try_reuse_prompt_prefix(
        &mut self,
        refresh_context: bool,
        current_identity: &ContextIdentity,
        provider_identity_unchanged: bool,
    ) -> anyhow::Result<bool> {
        if refresh_context || !provider_identity_unchanged {
            return Ok(false);
        }
        let Some((system_prompt, developer, runtime_context)) = self.current_prompt_parts() else {
            return Ok(false);
        };
        let fingerprint = context_identity::fingerprint(current_identity);
        for stored in &self.stored_prompt_prefixes {
            if stored.context_fingerprint != fingerprint
                || !prefix_matches(stored, &system_prompt, &developer, runtime_context)
            {
                continue;
            }
            let prefix = build_reused_prefix(stored, &developer, runtime_context);
            let reused_system_prompt = stored.system_prompt.clone();
            self.agent.replace_leading_prompt(&prefix)?;
            self.session.system_prompt = Some(reused_system_prompt);
            self.prompt_prefix_decision = PromptPrefixDecision::Reused;
            return Ok(true);
        }
        Ok(false)
    }

    fn current_prompt_parts(&self) -> Option<(String, Vec<String>, bool)> {
        let messages = self.agent.leading_prompt_messages();
        let (role, system_prompt) = messages.first()?;
        if *role != Role::System {
            return None;
        }
        let developer: Vec<String> = messages
            .iter()
            .filter(|(role, _)| matches!(role, Role::Developer))
            .map(|(_, content)| content.clone())
            .collect();
        let runtime_context = self.include_runtime_context && !developer.is_empty();
        Some((system_prompt.clone(), developer, runtime_context))
    }
}

const fn stable_developer_len(runtime_context: bool, count: usize) -> usize {
    if runtime_context {
        count.saturating_sub(1)
    } else {
        count
    }
}

fn prefix_matches(
    stored: &StoredPromptPrefix,
    system_prompt: &str,
    developer: &[String],
    runtime_context: bool,
) -> bool {
    if stored.system_prompt != system_prompt {
        return false;
    }
    if stored.developer_messages.len() != developer.len() {
        return false;
    }
    if stored.runtime_context != runtime_context {
        return false;
    }
    let current_len = stable_developer_len(runtime_context, developer.len());
    let stored_len = stable_developer_len(stored.runtime_context, stored.developer_messages.len());
    if stored.developer_messages[..stored_len] != developer[..current_len] {
        return false;
    }
    stored.stable_prompt_hash == prompt_prefix_hash(system_prompt, &developer[..current_len])
}

fn build_reused_prefix(
    stored: &StoredPromptPrefix,
    developer: &[String],
    runtime_context: bool,
) -> Vec<(Role, String)> {
    let mut prefix = Vec::with_capacity(1 + stored.developer_messages.len());
    prefix.push((Role::System, stored.system_prompt.clone()));
    prefix.extend(
        stored
            .developer_messages
            .iter()
            .cloned()
            .map(|content| (Role::Developer, content)),
    );
    if runtime_context
        && let Some(runtime) = developer.last()
        && let Some(last) = prefix.last_mut()
    {
        last.1.clone_from(runtime);
    }
    prefix
}

/// Warn once when a restored or forked history carries images the resolved
/// model cannot accept.
///
/// The images stay in the stored session; request builders omit them. Emitting
/// the warning here keeps it to one line per run instead of one per request.
fn warn_omitted_history_images(
    agent: &Agent,
    resolved: &ResolvedModelConfig,
    model_config_name: &str,
) {
    if let Some(warning) = omitted_history_images_warning(
        resolved.model_config.supports_images,
        agent.history_image_count(),
        &resolved.model_config.model,
        model_config_name,
    ) {
        eprintln!("warning: {warning}");
    }
}

fn omitted_history_images_warning(
    supports_images: bool,
    image_count: usize,
    model: &str,
    model_config_name: &str,
) -> Option<String> {
    if supports_images || image_count == 0 {
        return None;
    }
    let noun = if image_count == 1 { "image" } else { "images" };
    Some(format!(
        "model '{model}' (config '{model_config_name}') cannot accept images; \
         omitting {image_count} {noun} from conversation history for this run"
    ))
}

impl crate::CodingAssistant {
    /// Resolve the session plan for the selected run mode.
    pub(crate) fn prepare_run_plan(
        &self,
        run_mode: &RunMode,
        data_dir: &DataDir,
        inputs: RunInputs<'_>,
    ) -> anyhow::Result<RunPlan> {
        match run_mode {
            RunMode::Resume {
                session_id,
                read_only,
            } => self.resume_run(*session_id, *read_only, data_dir, inputs),
            RunMode::ForkLatest | RunMode::Fork { .. } => {
                self.forked_run(run_mode, data_dir, inputs)
            },
            RunMode::NewSession | RunMode::Ephemeral => self.new_run(
                inputs,
                run_mode
                    .persists_session()
                    .then_some(SessionPersistencePlan::Create {
                        seed_records: Vec::new(),
                        blob_source: None,
                    }),
            ),
        }
    }

    /// Apply model overrides and build the shared pre-assembly state.
    fn prepare_assembly<'a>(
        &self,
        inputs: RunInputs<'a>,
        config: ModelConfig,
        model_config_name: String,
        provider_identity: ProviderIdentity,
        session_model_change_override: bool,
    ) -> anyhow::Result<SessionAssembly<'a>> {
        let resolved = ResolvedModelConfig::resolve(self.apply_cli_overrides_to_config(config))?
            .with_proxy(inputs.proxy.cloned());
        Ok(SessionAssembly {
            inputs,
            resolved,
            model_config_name,
            effective_provider_identity: provider_identity,
            session_model_change_override,
        })
    }

    /// Resolve a restored session's model, verify its pinned provider
    /// identity, and build its run plan.
    fn restored_run(
        &self,
        restored: Session,
        inputs: RunInputs<'_>,
        persistence: Option<SessionPersistencePlan>,
    ) -> anyhow::Result<RunPlan> {
        let (config, model_config_name) = self.resolve_model_selection(
            inputs.models,
            inputs.default_model,
            restored.model.as_deref(),
            restored.model_config.as_deref(),
        )?;
        let provider_identity = provider_identity::build(&config, &model_config_name)?;
        let session_model_change_override = verify_session_provider_identity(
            restored.provider_identity.as_ref(),
            &provider_identity,
            self.allow_session_model_change,
            restored.id,
        )?;
        Ok(self
            .prepare_assembly(
                inputs,
                config,
                model_config_name,
                provider_identity,
                session_model_change_override,
            )?
            .plan(RunOrigin::Restored {
                restored: Box::new(restored),
                persistence,
            }))
    }

    /// `--resume <UUID>`: restore the named session.
    fn resume_run(
        &self,
        session_id: uuid::Uuid,
        read_only: bool,
        data_dir: &DataDir,
        inputs: RunInputs<'_>,
    ) -> anyhow::Result<RunPlan> {
        let restored = data_dir
            .load_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("Session {session_id} not found"))?;
        if restored.lineage.is_child() {
            return Err(crate::cli::CliUsageError::new(format!(
                "Session {session_id} is a child subagent session and cannot be resumed. \
                 Use `cake replay {session_id}` or `cake debug session {session_id}` to inspect it, \
                 or `cake --fork {session_id}` to start a new root session."
            ))
            .into());
        }
        info!(target: "cake", "Resumed session: {}", restored.id);
        let persistence = (!read_only).then_some(SessionPersistencePlan::Append);
        self.restored_run(restored, inputs, persistence)
    }

    /// `--fork`: start a fresh session seeded from a prior one.
    fn forked_run(
        &self,
        run_mode: &RunMode,
        data_dir: &DataDir,
        inputs: RunInputs<'_>,
    ) -> anyhow::Result<RunPlan> {
        info!(target: "cake", "Forking session");
        let restored = fork_source(run_mode, data_dir, &inputs.current_dir)?;
        info!(target: "cake", "Forking from session: {}", restored.id);
        let (config, model_config_name) = self.resolve_model_selection(
            inputs.models,
            inputs.default_model,
            restored.model.as_deref(),
            restored.model_config.as_deref(),
        )?;
        let provider_identity = provider_identity::build(&config, &model_config_name)?;
        let session_model_change_override = verify_session_provider_identity(
            restored.provider_identity.as_ref(),
            &provider_identity,
            self.allow_session_model_change,
            restored.id,
        )?;
        Ok(self
            .prepare_assembly(
                inputs,
                config,
                model_config_name,
                provider_identity,
                session_model_change_override,
            )?
            .plan(RunOrigin::Forked {
                restored: Box::new(restored),
            }))
    }

    /// New and ephemeral runs: start fresh from the CLI-selected model.
    fn new_run(
        &self,
        inputs: RunInputs<'_>,
        persistence: Option<SessionPersistencePlan>,
    ) -> anyhow::Result<RunPlan> {
        let (config, model_config_name) =
            self.resolve_configured_model(inputs.models, inputs.default_model)?;
        let provider_identity = provider_identity::build(&config, &model_config_name)?;
        Ok(self
            .prepare_assembly(inputs, config, model_config_name, provider_identity, false)?
            .plan(RunOrigin::New { persistence }))
    }
}

/// Verify a restored or forked session against its pinned provider identity.
///
/// Returns whether `--allow-session-model-change` accepted a changed identity
/// for this invocation. A legacy session without a snapshot is an unknown
/// baseline: it warns once and resolves normally, preserving compatibility.
fn verify_session_provider_identity(
    stored: Option<&ProviderIdentity>,
    current: &ProviderIdentity,
    allow_change: bool,
    session_id: uuid::Uuid,
) -> anyhow::Result<bool> {
    match provider_identity::check_session_identity(stored, current) {
        SessionProviderIdentityCheck::Match => Ok(false),
        SessionProviderIdentityCheck::UnknownBaseline => {
            eprintln!(
                "warning: session {session_id} has no provider identity snapshot; \
                 skipping the provider identity check for this run"
            );
            Ok(false)
        },
        SessionProviderIdentityCheck::Changed(changes) => {
            let detail = changes
                .iter()
                .map(crate::types::provider_identity::ProviderIdentityDifference::describe)
                .collect::<Vec<_>>()
                .join("\n  ");
            if allow_change {
                eprintln!(
                    "warning: session {session_id} provider identity changed since it was created; \
                     continuing because --allow-session-model-change was given:\n  {detail}"
                );
                Ok(true)
            } else {
                Err(anyhow::anyhow!(
                    "Session model mismatch: provider identity for session {session_id} changed since it was created:\n  {detail}\n\
                     Use --allow-session-model-change to continue this session against the current configuration for one run, \
                     or start a new session."
                ))
            }
        },
    }
}

/// Construction inputs every run-mode step shares.
pub struct RunInputs<'a> {
    pub current_dir: PathBuf,
    pub models: &'a HashMap<String, ModelDefinition>,
    pub default_model: Option<&'a str>,
    pub proxy: Option<&'a ProxyRoute>,
    pub include_runtime_context: bool,
    pub task_id: uuid::Uuid,
    /// Spawn scope for a delegated child session, absent for root runs.
    pub spawn_scope: Option<&'a SpawnScope>,
    /// Selected subagent definition name for a child session, absent unnamed.
    pub subagent: Option<&'a str>,
}

/// The state that distinguishes a new, restored, or forked run.
enum RunOrigin {
    New {
        persistence: Option<SessionPersistencePlan>,
    },
    Restored {
        restored: Box<Session>,
        persistence: Option<SessionPersistencePlan>,
    },
    Forked {
        restored: Box<Session>,
    },
}

/// Resolved session identity and origin that precede blueprint assembly.
pub struct RunPlan {
    resolved: ResolvedModelConfig,
    model_config_name: String,
    session_id: uuid::Uuid,
    task_id: uuid::Uuid,
    include_runtime_context: bool,
    effective_provider_identity: ProviderIdentity,
    session_model_change_override: bool,
    current_dir: PathBuf,
    lineage: SessionLineage,
    origin: RunOrigin,
}

impl RunPlan {
    /// The resolved conversation model configuration.
    #[must_use]
    pub(crate) const fn resolved(&self) -> &ResolvedModelConfig {
        &self.resolved
    }

    /// The resolved `[[models]]` entry name.
    #[must_use]
    pub(crate) fn model_config_name(&self) -> &str {
        &self.model_config_name
    }

    /// The session UUID this run owns.
    #[must_use]
    pub(crate) const fn session_id(&self) -> uuid::Uuid {
        self.session_id
    }

    /// Whether this run persists session records.
    #[must_use]
    pub(crate) const fn persists_session(&self) -> bool {
        match &self.origin {
            RunOrigin::New { persistence } | RunOrigin::Restored { persistence, .. } => {
                persistence.is_some()
            },
            RunOrigin::Forked { .. } => true,
        }
    }

    /// Build the agent and session from the immutable session blueprint.
    ///
    /// # Errors
    ///
    /// Returns an error when the blueprint cannot build an agent for this
    /// plan's resolved model, or when a restored context seed is invalid.
    pub(crate) fn assemble(
        self,
        blueprint: &AgentBlueprint,
        supervisor: Option<SubagentSupervisor>,
    ) -> anyhow::Result<RunSession> {
        let compaction_recovery = self.origin.compaction_recovery();
        let lineage = self.lineage.clone();
        let agent = blueprint.build_agent(AgentIdentity {
            session_id: self.session_id,
            task_id: self.task_id,
            depth: lineage.depth.unwrap_or(0),
            supervisor,
        })?;
        let context = SeedContext {
            resolved: &self.resolved,
            model_config_name: &self.model_config_name,
            effective_provider_identity: &self.effective_provider_identity,
            current_dir: &self.current_dir,
            session_id: self.session_id,
        };
        let (agent, seed) = match self.origin {
            RunOrigin::New { persistence } => (agent, new_seed(&context, persistence)),
            RunOrigin::Restored {
                restored,
                persistence,
            } => restored_seed(agent, *restored, persistence, &context)?,
            RunOrigin::Forked { restored } => forked_seed(agent, &restored, &context)?,
        };
        let mut agent = agent;
        agent.set_prompt_prefix_runtime(self.include_runtime_context);
        let leading = agent.leading_prompt_messages();
        let mut session = Session::new(self.session_id, seed.working_dir).with_lineage(lineage);
        session.model = Some(self.resolved.model_config.model.clone());
        session.model_config = Some(self.model_config_name);
        session.provider_identity = seed.provider_identity;
        session.context_identity = seed.context_identity;
        session.system_prompt = leading.first().map(|(_, content)| content.clone());
        Ok(RunSession {
            agent,
            session,
            persistence: seed.persistence,
            effective_provider_identity: Some(self.effective_provider_identity),
            session_model_change_override: self.session_model_change_override,
            stored_prompt_prefixes: seed.stored_prompt_prefixes,
            include_runtime_context: self.include_runtime_context,
            prompt_prefix_decision: seed.prompt_prefix_decision,
            resolved: Box::new(self.resolved),
            compaction_recovery,
        })
    }
}

/// Session fields selected by the run origin before the shared assembly step.
struct SessionSeed {
    working_dir: PathBuf,
    provider_identity: Option<ProviderIdentity>,
    context_identity: Option<ContextIdentity>,
    stored_prompt_prefixes: Vec<StoredPromptPrefix>,
    prompt_prefix_decision: PromptPrefixDecision,
    persistence: Option<SessionPersistencePlan>,
}

/// Plan values seed builders need without long argument lists.
struct SeedContext<'a> {
    resolved: &'a ResolvedModelConfig,
    model_config_name: &'a str,
    effective_provider_identity: &'a ProviderIdentity,
    current_dir: &'a Path,
    session_id: uuid::Uuid,
}

fn new_seed(context: &SeedContext<'_>, persistence: Option<SessionPersistencePlan>) -> SessionSeed {
    info!(target: "cake", "New session: {}", context.session_id);
    SessionSeed {
        working_dir: context.current_dir.to_path_buf(),
        provider_identity: Some(context.effective_provider_identity.clone()),
        context_identity: None,
        stored_prompt_prefixes: Vec::new(),
        prompt_prefix_decision: PromptPrefixDecision::Initial,
        persistence,
    }
}

fn restored_seed(
    agent: Agent,
    restored: Session,
    persistence: Option<SessionPersistencePlan>,
    context: &SeedContext<'_>,
) -> anyhow::Result<(Agent, SessionSeed)> {
    let stored_prompt_prefixes = restored.stored_prompt_prefixes();
    let id = restored.id;
    let agent = agent
        .with_active_mcp_tools(restored.activated_mcp_tools())
        .with_context_seed(restored.context_seed())
        .map_err(|error| anyhow::anyhow!("Cannot restore session {id}: {error:#}"))?
        .with_last_usage(restored.last_turn_usage())
        .with_activated_skills(restored.activated_skills());
    warn_omitted_history_images(&agent, context.resolved, context.model_config_name);
    Ok((
        agent,
        SessionSeed {
            working_dir: restored.working_dir,
            provider_identity: restored.provider_identity,
            context_identity: restored.context_identity,
            stored_prompt_prefixes,
            prompt_prefix_decision: PromptPrefixDecision::Rebuilt,
            persistence,
        },
    ))
}

fn forked_seed(
    agent: Agent,
    restored: &Session,
    context: &SeedContext<'_>,
) -> anyhow::Result<(Agent, SessionSeed)> {
    let stored_prompt_prefixes = restored.stored_prompt_prefixes();
    let id = context.session_id;
    let agent = agent
        .with_active_mcp_tools(restored.activated_mcp_tools())
        .with_context_seed(restored.context_seed().for_session(id.to_string()))
        .map_err(|error| anyhow::anyhow!("Cannot fork session {}: {error:#}", restored.id))?
        .with_last_usage(restored.last_turn_usage())
        .with_activated_skills(restored.activated_skills());
    warn_omitted_history_images(&agent, context.resolved, context.model_config_name);
    info!(target: "cake", "New forked session: {id}");
    let provider_identity = restored
        .provider_identity
        .as_ref()
        .map(|_| context.effective_provider_identity.clone());
    let persistence = Some(SessionPersistencePlan::Create {
        seed_records: fork_seed_records(restored, id),
        blob_source: Some(restored.id),
    });
    Ok((
        agent,
        SessionSeed {
            working_dir: context.current_dir.to_path_buf(),
            provider_identity,
            context_identity: None,
            stored_prompt_prefixes,
            prompt_prefix_decision: PromptPrefixDecision::Rebuilt,
            persistence,
        },
    ))
}

/// One owner for the shared Agent and Session builder chain.
struct SessionAssembly<'a> {
    inputs: RunInputs<'a>,
    resolved: ResolvedModelConfig,
    model_config_name: String,
    effective_provider_identity: ProviderIdentity,
    session_model_change_override: bool,
}

impl SessionAssembly<'_> {
    fn plan(self, origin: RunOrigin) -> RunPlan {
        let session_id = match &origin {
            RunOrigin::Restored { restored, .. } => restored.id,
            RunOrigin::New { .. } | RunOrigin::Forked { .. } => uuid::Uuid::new_v4(),
        };
        let lineage = match &origin {
            RunOrigin::Restored { restored, .. } => restored.lineage.clone(),
            RunOrigin::New { .. } | RunOrigin::Forked { .. } => self
                .inputs
                .spawn_scope
                .map_or_else(SessionLineage::root, |scope| {
                    scope.child_lineage(self.inputs.subagent)
                }),
        };
        RunPlan {
            resolved: self.resolved,
            model_config_name: self.model_config_name,
            session_id,
            task_id: self.inputs.task_id,
            include_runtime_context: self.inputs.include_runtime_context,
            effective_provider_identity: self.effective_provider_identity,
            session_model_change_override: self.session_model_change_override,
            current_dir: self.inputs.current_dir,
            lineage,
            origin,
        }
    }
}

impl RunOrigin {
    fn compaction_recovery(&self) -> CompactionRecoveryEvidence {
        match self {
            Self::Restored { restored, .. } => restored.compaction_recovery_evidence(),
            Self::New { .. } | Self::Forked { .. } => CompactionRecoveryEvidence::default(),
        }
    }
}

/// Copy the prior transcript records a fork seeds into its new session.
fn fork_seed_records(restored: &Session, new_id: uuid::Uuid) -> Vec<SessionRecord> {
    let latest_checkpoint = restored.latest_checkpoint_index();
    restored
        .records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match record {
            record
                if !record.is_undelivered_prompt() && record.to_conversation_item().is_some() =>
            {
                Some(record.clone())
            },
            SessionRecord::SkillActivated {
                task_id,
                timestamp,
                name,
                path,
                ..
            } => Some(SessionRecord::SkillActivated {
                session_id: new_id.to_string(),
                task_id: task_id.clone(),
                timestamp: *timestamp,
                name: name.clone(),
                path: path.clone(),
            }),
            SessionRecord::McpToolsActivated {
                task_id,
                timestamp,
                tools,
                ..
            } => Some(SessionRecord::McpToolsActivated {
                session_id: new_id.to_string(),
                task_id: task_id.clone(),
                timestamp: *timestamp,
                tools: tools.clone(),
            }),
            SessionRecord::Compaction(checkpoint) if latest_checkpoint == Some(index) => Some(
                SessionRecord::Compaction(checkpoint.for_session(new_id.to_string())),
            ),
            _ => None,
        })
        .collect()
}

/// Load the prior session a fork starts from.
fn fork_source(
    run_mode: &RunMode,
    data_dir: &DataDir,
    current_dir: &Path,
) -> anyhow::Result<Session> {
    match run_mode {
        RunMode::ForkLatest => data_dir
            .load_latest_session(current_dir)?
            .ok_or_else(|| anyhow::anyhow!("No previous session found for this directory")),
        RunMode::Fork { session_id } => data_dir
            .load_session(*session_id)?
            .ok_or_else(|| anyhow::anyhow!("Session {session_id} not found")),
        _ => unreachable!("fork arm only handles fork modes"),
    }
}
