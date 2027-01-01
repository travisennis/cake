//! Session persistence and transcript record types.
//!
//! These are domain types used to describe persisted JSONL session records
//! and the live stream-json output. They are backend-agnostic and live with
//! the other domain types in `crate::types`.

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::types::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::types::compaction::{
    CompactionData, CompactionEndData, CompactionStartData, CompactionStatus, CompactionTrigger,
    MessageOrigin, RetainedConversationRecord,
};
use crate::types::context_identity::ContextIdentity;
use crate::types::conversation::{
    ConversationItem, ImagePart, ReasoningContent, ReasoningSummary, Role,
};
use crate::types::provider_identity::ProviderIdentity;
use crate::types::usage::{Usage, UsagePresence};

/// Snapshot of git repository state captured when a session file is created.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct GitState {
    pub repository_url: Option<String>,
    pub branch: Option<String>,
    pub commit_hash: Option<String>,
}

/// Additive lineage describing a delegated child session and its parent.
///
/// Root sessions created by this build carry `depth: Some(0)`; sessions written
/// before lineage existed decode every field as `None`. A project definition or
/// parent session may be removed without invalidating the stored lineage.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionLineage {
    /// Invoking parent session UUID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Parent task UUID active when the child was dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    /// Parent tool-call ID that requested the child run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    /// Selected `[subagents.<name>]` definition, absent for unnamed spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    /// Nesting depth; the root session is depth 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
}

impl SessionLineage {
    /// Lineage written for a new root session.
    #[must_use]
    pub const fn root() -> Self {
        Self {
            parent_session_id: None,
            parent_task_id: None,
            parent_tool_call_id: None,
            subagent: None,
            depth: Some(0),
        }
    }

    /// Lineage written for a delegated child session.
    #[must_use]
    pub const fn child(
        parent_session_id: String,
        parent_task_id: String,
        parent_tool_call_id: String,
        subagent: Option<String>,
        parent_depth: u32,
    ) -> Self {
        Self {
            parent_session_id: Some(parent_session_id),
            parent_task_id: Some(parent_task_id),
            parent_tool_call_id: Some(parent_tool_call_id),
            subagent,
            depth: Some(parent_depth.saturating_add(1)),
        }
    }

    /// Whether this session belongs to a delegated child run.
    #[must_use]
    pub fn is_child(&self) -> bool {
        self.parent_session_id.is_some() || self.depth.is_some_and(|depth| depth > 0)
    }
}

/// Run choices stored with a session and reapplied on resume.
///
/// These are the CLI selections that define how the session runs, not a
/// snapshot of every resolved setting. Profiles and current settings still
/// supply settings-level values; an explicit flag on a later invocation wins
/// over the stored choice. Paths are absolute so a resume from another
/// directory resolves them the same way. A stored config that sets both
/// `no_tools` and `tools`, or both `no_skills` and `skills`, is rejected.
#[derive(Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRunConfig {
    /// The selected behavior profile name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The stable [`crate::clients::SandboxPolicy::label`] spelling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Resolved `--add-dir` paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_dirs: Vec<PathBuf>,
    /// Resolved `--toolbox` paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toolbox_dirs: Vec<PathBuf>,
    /// Resolved `--mcp-config` paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_config: Vec<PathBuf>,
    /// The comma-separated `--tools` selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<String>,
    /// Whether the session ran with `--no-tools`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_tools: bool,
    /// The comma-separated `--skills` selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<String>,
    /// Whether the session ran with `--no-skills`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_skills: bool,
    /// The resolved `--system-prompt` path, or an explicit empty value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// Whether the session ran with `--no-runtime-context`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_runtime_context: bool,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Deserialize)]
struct SessionRunConfigWire {
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    sandbox: Option<String>,
    #[serde(default)]
    add_dirs: Vec<PathBuf>,
    #[serde(default)]
    toolbox_dirs: Vec<PathBuf>,
    #[serde(default)]
    mcp_config: Vec<PathBuf>,
    #[serde(default)]
    tools: Option<String>,
    #[serde(default)]
    no_tools: bool,
    #[serde(default)]
    skills: Option<String>,
    #[serde(default)]
    no_skills: bool,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    no_runtime_context: bool,
}

impl<'de> Deserialize<'de> for SessionRunConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = SessionRunConfigWire::deserialize(deserializer)?;
        if wire.no_tools && wire.tools.is_some() {
            return Err(serde::de::Error::custom(
                "session run_config cannot set both no_tools and tools",
            ));
        }
        if wire.no_skills && wire.skills.is_some() {
            return Err(serde::de::Error::custom(
                "session run_config cannot set both no_skills and skills",
            ));
        }
        Ok(Self {
            profile: wire.profile,
            sandbox: wire.sandbox,
            add_dirs: wire.add_dirs,
            toolbox_dirs: wire.toolbox_dirs,
            mcp_config: wire.mcp_config,
            tools: wire.tools,
            no_tools: wire.no_tools,
            skills: wire.skills,
            no_skills: wire.no_skills,
            system_prompt: wire.system_prompt,
            no_runtime_context: wire.no_runtime_context,
        })
    }
}

/// How the leading prompt prefix for one task was produced.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromptPrefixDecision {
    /// The session was created with this prefix.
    Initial,
    /// The stored prefix was reused on resume or fork.
    Reused,
    /// The prefix was rebuilt from current sources.
    Rebuilt,
}

impl PromptPrefixDecision {
    /// Stable spelling used in telemetry and diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Reused => "reused",
            Self::Rebuilt => "rebuilt",
        }
    }
}

/// Selection metadata for the stable leading prompt prefix used by one task.
///
/// The prompt text lives in `SessionMeta.system_prompt` and the stable
/// `PromptContext` records persisted by the first task of the owner, so this
/// record does not duplicate it. The context identity gates reuse; the hash
/// proves the stable bytes match the current rebuild.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PromptPrefixData {
    /// Number of leading Developer messages that belong to the stable prompt.
    /// When `runtime_context` is true, the last one is the runtime message.
    pub stable_developer_count: usize,
    /// Whether the last stable Developer message is the runtime-context message.
    pub runtime_context: bool,
    /// SHA-256 of the stable System and Developer prompt bytes, excluding the
    /// runtime message.
    pub stable_prompt_hash: String,
    /// One-way fingerprint of the full context snapshot used for the reuse
    /// decision. The snapshot itself remains in `session_meta.context_identity`.
    #[serde(default)]
    pub context_fingerprint: String,
    /// Whether this prefix was created, reused, or rebuilt.
    pub decision: PromptPrefixDecision,
}

/// A stored prefix reconstructed from session records for reuse.
#[derive(Debug, Clone)]
pub struct StoredPromptPrefix {
    pub system_prompt: String,
    /// Stable Developer messages in order. Includes the stored runtime message
    /// when `runtime_context` is true.
    pub developer_messages: Vec<String>,
    pub runtime_context: bool,
    pub stable_prompt_hash: String,
    pub context_fingerprint: String,
}

/// Hash the stable prefix bytes with unambiguous length framing.
#[must_use]
pub fn prompt_prefix_hash(system_prompt: &str, developer_messages: &[String]) -> String {
    let mut hasher = Sha256::new();
    for part in std::iter::once(system_prompt).chain(developer_messages.iter().map(String::as_str))
    {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Subtype of a task completion record.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskCompleteSubtype {
    Success,
    ErrorDuringExecution,
    ErrorOutputSchema,
    Interrupted,
    CutOff,
    /// The agent loop stopped because a user-configured `max_turns` or
    /// `max_tool_calls` limit was reached.
    LimitExceeded,
}

impl TaskCompleteSubtype {
    /// Stable `snake_case` label shared by `task_complete` records, lifecycle
    /// records, and model-visible subagent status strings.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::ErrorDuringExecution => "error_during_execution",
            Self::ErrorOutputSchema => "error_output_schema",
            Self::Interrupted => "interrupted",
            Self::CutOff => "cut_off",
            Self::LimitExceeded => "limit_exceeded",
        }
    }

    const fn allows_result(self) -> bool {
        matches!(self, Self::Success | Self::LimitExceeded)
    }

    const fn allows_error(self) -> bool {
        matches!(
            self,
            Self::ErrorDuringExecution
                | Self::ErrorOutputSchema
                | Self::CutOff
                | Self::LimitExceeded
        )
    }

    const fn allows_limit(self) -> bool {
        matches!(self, Self::LimitExceeded)
    }
}

/// Outcome of a completed task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    Success {
        result: Option<String>,
    },
    ErrorDuringExecution {
        error: String,
    },
    /// The final response could not be made valid against the caller's
    /// `--output-schema` (refusal, truncation, or correction exhaustion).
    ErrorOutputSchema {
        error: String,
    },
    Interrupted,
    /// The model's response was cut off or incomplete — no final assistant
    /// message was produced (e.g. truncated during reasoning, empty response,
    /// or the model stopped without a concluding message).
    CutOff {
        detail: String,
    },
    /// The agent loop stopped because a user-configured `max_turns` or
    /// `max_tool_calls` limit was reached. `result` carries the partial
    /// result (the last assistant message, if any) so completed work is not
    /// discarded.
    LimitExceeded {
        /// The settings key that fired: `max_turns` or `max_tool_calls`.
        limit: String,
        /// Human-readable detail naming the limit.
        detail: String,
        /// The last assistant message produced before the limit fired, if any.
        result: Option<String>,
    },
}

impl TaskOutcome {
    pub const fn is_error(&self) -> bool {
        !matches!(self, Self::Success { .. })
    }

    /// Model-visible status string for this outcome, matching the
    /// `task_complete` subtype vocabulary.
    #[must_use]
    pub const fn status_label(&self) -> &'static str {
        self.subtype().label()
    }

    /// The `task_complete` subtype this outcome serializes as.
    #[must_use]
    pub const fn subtype(&self) -> TaskCompleteSubtype {
        match self {
            Self::Success { .. } => TaskCompleteSubtype::Success,
            Self::ErrorDuringExecution { .. } => TaskCompleteSubtype::ErrorDuringExecution,
            Self::ErrorOutputSchema { .. } => TaskCompleteSubtype::ErrorOutputSchema,
            Self::Interrupted => TaskCompleteSubtype::Interrupted,
            Self::CutOff { .. } => TaskCompleteSubtype::CutOff,
            Self::LimitExceeded { .. } => TaskCompleteSubtype::LimitExceeded,
        }
    }

    /// Retained error or detail text for a non-success outcome.
    #[must_use]
    pub fn error_summary(&self) -> Option<&str> {
        match self {
            Self::Success { .. } | Self::Interrupted => None,
            Self::ErrorDuringExecution { error } | Self::ErrorOutputSchema { error } => Some(error),
            Self::CutOff { detail } | Self::LimitExceeded { detail, .. } => Some(detail),
        }
    }

    /// Reconstruct a minimal outcome from a recorded subtype and error detail.
    #[must_use]
    pub fn from_status_and_error(subtype: TaskCompleteSubtype, error: Option<String>) -> Self {
        match subtype {
            TaskCompleteSubtype::Success => Self::Success { result: None },
            TaskCompleteSubtype::ErrorDuringExecution => Self::ErrorDuringExecution {
                error: error.unwrap_or_default(),
            },
            TaskCompleteSubtype::ErrorOutputSchema => Self::ErrorOutputSchema {
                error: error.unwrap_or_default(),
            },
            TaskCompleteSubtype::Interrupted => Self::Interrupted,
            TaskCompleteSubtype::CutOff => Self::CutOff {
                detail: error.unwrap_or_default(),
            },
            TaskCompleteSubtype::LimitExceeded => Self::LimitExceeded {
                limit: "unknown".to_string(),
                detail: error.unwrap_or_default(),
                result: None,
            },
        }
    }
}

const fn task_outcome_subtype(outcome: &TaskOutcome) -> TaskCompleteSubtype {
    match outcome {
        TaskOutcome::Success { .. } => TaskCompleteSubtype::Success,
        TaskOutcome::ErrorDuringExecution { .. } => TaskCompleteSubtype::ErrorDuringExecution,
        TaskOutcome::ErrorOutputSchema { .. } => TaskCompleteSubtype::ErrorOutputSchema,
        TaskOutcome::Interrupted => TaskCompleteSubtype::Interrupted,
        TaskOutcome::CutOff { .. } => TaskCompleteSubtype::CutOff,
        TaskOutcome::LimitExceeded { .. } => TaskCompleteSubtype::LimitExceeded,
    }
}

#[derive(Serialize)]
struct TaskOutcomeFields<'a> {
    subtype: TaskCompleteSubtype,
    is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<&'a str>,
}

#[derive(Deserialize)]
struct OwnedTaskOutcomeFields {
    subtype: TaskCompleteSubtype,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    limit: Option<String>,
}

impl Serialize for TaskOutcome {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let fields = match self {
            Self::Success { result } => TaskOutcomeFields {
                subtype: task_outcome_subtype(self),
                is_error: self.is_error(),
                result: result.as_deref(),
                error: None,
                limit: None,
            },
            Self::ErrorDuringExecution { error }
            | Self::ErrorOutputSchema { error }
            | Self::CutOff { detail: error } => TaskOutcomeFields {
                subtype: task_outcome_subtype(self),
                is_error: self.is_error(),
                result: None,
                error: Some(error),
                limit: None,
            },
            Self::Interrupted => TaskOutcomeFields {
                subtype: task_outcome_subtype(self),
                is_error: self.is_error(),
                result: None,
                error: None,
                limit: None,
            },
            Self::LimitExceeded {
                limit,
                detail,
                result,
            } => TaskOutcomeFields {
                subtype: task_outcome_subtype(self),
                is_error: self.is_error(),
                result: result.as_deref(),
                error: Some(detail),
                limit: Some(limit),
            },
        };

        fields.serialize(serializer)
    }
}

impl OwnedTaskOutcomeFields {
    fn validate_consistency<E: serde::de::Error>(&self) -> Result<(), E> {
        let expected_success = matches!(self.subtype, TaskCompleteSubtype::Success);
        let expected_is_error = !expected_success;
        if self
            .is_error
            .is_some_and(|is_error| is_error != expected_is_error)
            || self
                .success
                .is_some_and(|success| success != expected_success)
        {
            return Err(E::custom(
                "task completion outcome fields do not match subtype",
            ));
        }
        if self.is_error.is_none() && self.success.is_none() {
            return Err(E::custom("task completion outcome requires is_error"));
        }
        self.validate_fields()
    }

    fn validate_fields<E: serde::de::Error>(&self) -> Result<(), E> {
        reject_unexpected_field::<E>(
            self.result.is_some(),
            self.subtype.allows_result(),
            self.subtype,
            "result",
        )?;
        reject_unexpected_field::<E>(
            self.error.is_some(),
            self.subtype.allows_error(),
            self.subtype,
            "error",
        )?;
        reject_unexpected_field::<E>(
            self.limit.is_some(),
            self.subtype.allows_limit(),
            self.subtype,
            "limit",
        )?;
        self.validate_limit_key()
    }

    fn validate_limit_key<E: serde::de::Error>(&self) -> Result<(), E> {
        if self.subtype != TaskCompleteSubtype::LimitExceeded {
            return Ok(());
        }
        if let Some(limit) = self.limit.as_deref()
            && !matches!(limit, "max_turns" | "max_tool_calls")
        {
            return Err(E::custom(format!(
                "task completion limit_exceeded outcome requires limit to be max_turns or \
                 max_tool_calls, found '{limit}'"
            )));
        }
        Ok(())
    }
}

fn reject_unexpected_field<E: serde::de::Error>(
    present: bool,
    allowed: bool,
    subtype: TaskCompleteSubtype,
    field: &str,
) -> Result<(), E> {
    if present && !allowed {
        return Err(E::custom(format!(
            "task completion {} outcome does not allow {field}",
            subtype.label()
        )));
    }
    Ok(())
}

fn required_task_field<E: serde::de::Error>(
    value: Option<String>,
    subtype: &str,
    field: &str,
) -> Result<String, E> {
    value.ok_or_else(|| {
        E::custom(format!(
            "task completion {subtype} outcome requires {field}"
        ))
    })
}

impl<'de> Deserialize<'de> for TaskOutcome {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let fields = OwnedTaskOutcomeFields::deserialize(deserializer)?;
        fields.validate_consistency::<D::Error>()?;

        match fields.subtype {
            TaskCompleteSubtype::Success => Ok(Self::Success {
                result: fields.result,
            }),
            TaskCompleteSubtype::ErrorDuringExecution => Ok(Self::ErrorDuringExecution {
                error: required_task_field::<D::Error>(
                    fields.error,
                    "error_during_execution",
                    "error",
                )?,
            }),
            TaskCompleteSubtype::ErrorOutputSchema => Ok(Self::ErrorOutputSchema {
                error: required_task_field::<D::Error>(
                    fields.error,
                    "error_output_schema",
                    "error",
                )?,
            }),
            TaskCompleteSubtype::Interrupted => Ok(Self::Interrupted),
            TaskCompleteSubtype::CutOff => Ok(Self::CutOff {
                detail: required_task_field::<D::Error>(fields.error, "cut_off", "error")?,
            }),
            TaskCompleteSubtype::LimitExceeded => Ok(Self::LimitExceeded {
                limit: required_task_field::<D::Error>(fields.limit, "limit_exceeded", "limit")?,
                detail: required_task_field::<D::Error>(fields.error, "limit_exceeded", "error")?,
                result: fields.result,
            }),
        }
    }
}

/// Error returned when the agent loop completes without a final assistant
/// message (e.g. cut off during reasoning, empty response, or the model
/// stopped without a concluding message).
#[derive(Debug, Clone)]
pub struct CutOffError {
    pub detail: String,
}

impl CutOffError {
    pub const fn new(detail: String) -> Self {
        Self { detail }
    }
}

impl fmt::Display for CutOffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for CutOffError {}

/// Error returned when the agent loop stops because a user-configured
/// `max_turns` or `max_tool_calls` limit was reached.
///
/// `result` carries the partial result (the last assistant message, if any)
/// so completed work is surfaced rather than discarded.
#[derive(Debug, Clone)]
pub struct LimitExceededError {
    /// The settings key that fired: `max_turns` or `max_tool_calls`.
    pub limit: String,
    /// Human-readable detail naming the limit.
    pub detail: String,
    /// The last assistant message produced before the limit fired, if any.
    pub result: Option<String>,
}

impl LimitExceededError {
    pub const fn new(limit: String, detail: String, result: Option<String>) -> Self {
        Self {
            limit,
            detail,
            result,
        }
    }
}

impl fmt::Display for LimitExceededError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)?;
        if let Some(result) = &self.result {
            write!(f, "\n\nPartial result:\n{result}")?;
        }
        Ok(())
    }
}

impl std::error::Error for LimitExceededError {}

/// Shared data for `TaskStart` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TaskStartData {
    pub session_id: String,
    pub task_id: String,
    /// The serve control frame that started this task. Absent in one-shot
    /// runs; serve is the only mode with prompt correlation on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    pub timestamp: Timestamp,
    /// The provider model ID cake resolved for this task. A live run always
    /// resolves one; the field is absent on a record loaded from a session
    /// file written before it existed, or built without a resolved model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The `[[models]]` entry name cake resolved for this task; the preferred
    /// identity when several entries share one provider model ID. Absent in
    /// the same cases as `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_config: Option<String>,
    /// Additive prefix metadata for this task. The prompt text stays in
    /// `session_meta.system_prompt` and the first task of the owner's stable
    /// `PromptContext` records; absent on records written before prefix reuse
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_prefix: Option<Box<PromptPrefixData>>,
}

/// Shared data for `Message` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Debug, Clone)]
pub struct MessageData {
    pub role: Role,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
    /// Inline images attached to this message. Absent on text-only messages
    /// and on records written before images existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    /// Whether this user prompt was accepted but never reached a provider
    /// request because its attachments could not be delivered.
    ///
    /// Audit-only: replay keeps the record, but resume, checkpoint preparation,
    /// and provider projection skip it. Decoding rejects `true` on any role
    /// other than `user`. Absent on every message that entered conversation
    /// history.
    #[serde(default, skip_serializing_if = "is_false")]
    pub undelivered: bool,
    /// Who authored a Cake-added message. Absent for ordinary user, assistant,
    /// developer, and tool messages and on records written before provenance
    /// existed; `agent` marks context added on behalf of a delegated agent,
    /// such as a subagent completion notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<MessageOrigin>,
}

/// Deserialization twin for [`MessageData`].
///
/// Unknown fields stay tolerated so a session written by a newer Cake remains
/// readable, and only a user-role message may carry `undelivered: true`.
#[derive(Deserialize)]
struct MessageDataWire {
    role: Role,
    content: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    timestamp: Option<Timestamp>,
    #[serde(default)]
    images: Vec<ImagePart>,
    #[serde(default)]
    undelivered: bool,
    #[serde(default)]
    origin: Option<MessageOrigin>,
}

impl<'de> Deserialize<'de> for MessageData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = MessageDataWire::deserialize(deserializer)?;
        if wire.undelivered && wire.role != Role::User {
            return Err(serde::de::Error::custom(
                "message undelivered flag is only valid on a user-role message",
            ));
        }
        Ok(Self {
            role: wire.role,
            content: wire.content,
            id: wire.id,
            status: wire.status,
            timestamp: wire.timestamp,
            images: wire.images,
            undelivered: wire.undelivered,
            origin: wire.origin,
        })
    }
}

/// One incremental assistant text update in a live stream-json event.
///
/// Deltas are transient: they are emitted while the provider response is
/// decoded and never appended to a session file. The completed `message`
/// record remains authoritative.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MessageDeltaData {
    pub task_id: String,
    pub delta: String,
    /// Provider output item id when the backend exposes one. It matches the
    /// eventual `message.id` on backends that identify output items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub timestamp: Timestamp,
}

/// Retraction of a partial assistant stream that did not become a message.
///
/// This is transient live-stream metadata, emitted when a provider attempt is
/// retried or its response is discarded. Consumers remove the partial item
/// identified by `id`, or the active partial item when `id` is absent.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MessageAbortedData {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub timestamp: Timestamp,
}

/// Declared safety of replaying a tool call after an interrupted execution.
///
/// The declaration is snapshotted in tool-call records. A missing declaration
/// in a historical record is treated as [`Self::Never`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReplaySafety {
    /// Re-execution is safe when the current declaration also says `safe`.
    Safe,
    /// Re-execution must not happen automatically.
    Never,
}

/// Decode a persisted replay declaration conservatively. Session files may be
/// produced by a newer Cake version, so an unknown or malformed value must not
/// make an otherwise usable history unloadable; it is equivalent to an absent
/// declaration and therefore fails closed as `never`.
fn deserialize_replay_safety<'de, D>(deserializer: D) -> Result<Option<ReplaySafety>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(value)) => match value.as_str() {
            "safe" => Some(ReplaySafety::Safe),
            "never" => Some(ReplaySafety::Never),
            _ => None,
        },
        _ => None,
    })
}

/// Shared data for `FunctionCall` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FunctionCallData {
    pub id: String,
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    /// Error message when `arguments` is not valid JSON, indicating the model
    /// emitted malformed tool arguments. Present only when parsing fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_parse_error: Option<String>,
    /// Tool replay declaration captured when Cake handled the call. Absent on
    /// historical records written before replay declarations were added.
    #[serde(
        default,
        deserialize_with = "deserialize_replay_safety",
        skip_serializing_if = "Option::is_none"
    )]
    pub replay: Option<ReplaySafety>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
    /// Session identity if a persisted record carried one. Validated on read
    /// and never serialized by current writers.
    #[serde(default, skip_serializing)]
    pub session_id: Option<String>,
}

/// Shared data for `FunctionCallOutput` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FunctionCallOutputData {
    pub call_id: String,
    pub output: String,
    /// Content id of the externalized `output` text. Present only when the
    /// output is stored in the session's blob directory; `output` is empty
    /// when the reference is authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    /// The replay declaration associated with the tool call that produced this
    /// output. Synthetic recovery outputs leave this absent.
    #[serde(
        default,
        deserialize_with = "deserialize_replay_safety",
        skip_serializing_if = "Option::is_none"
    )]
    pub replay: Option<ReplaySafety>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
    /// Inline images returned by the tool. Absent on text-only outputs and on
    /// records written before images existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    /// Session identity if a persisted record carried one. Validated on read
    /// and never serialized by current writers.
    #[serde(default, skip_serializing)]
    pub session_id: Option<String>,
}

impl FunctionCallOutputData {
    /// Remove payload references from this output and its images.
    pub(crate) fn strip_content_ids(&mut self) {
        strip_image_content_ids(&mut self.images);
        self.content_id = None;
    }
}

/// Shared data for `Reasoning` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ReasoningData {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<Vec<ReasoningSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<ReasoningContent>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
}

/// Shared data for `SubagentStart` lifecycle records.
///
/// Emitted on the parent stream and persisted to the parent session when a
/// child run starts; child conversation records stay in the child session.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubagentStartData {
    /// Parent session that owns the run.
    pub session_id: String,
    /// Parent task active when the child was dispatched.
    pub task_id: String,
    /// Child session UUID identifying the run.
    pub run_id: String,
    /// Selected `[subagents.<name>]` definition, absent for unnamed spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    /// Parent tool-call ID that requested the run.
    pub parent_tool_call_id: String,
    pub timestamp: Timestamp,
}

/// Shared data for `SubagentFinish` lifecycle records.
///
/// Emitted on the parent stream and persisted to the parent session when a
/// child run reaches a terminal outcome, including completions during idle
/// serve periods and cancelled runs drained at teardown.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SubagentFinishData {
    /// Parent session that owns the run.
    pub session_id: String,
    /// Originating parent task UUID, retained even after another task starts.
    pub task_id: String,
    /// Child session UUID identifying the run.
    pub run_id: String,
    /// Selected `[subagents.<name>]` definition, absent for unnamed spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    /// Parent tool-call ID that requested the run.
    pub parent_tool_call_id: String,
    /// Terminal outcome mapped from the child's `TaskOutcome`.
    pub outcome: TaskCompleteSubtype,
    /// Bounded error or detail text for a non-success outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub duration_ms: u64,
    pub timestamp: Timestamp,
}

/// Shared data for `TaskComplete` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TaskCompleteData {
    #[serde(flatten)]
    pub outcome: TaskOutcome,
    pub duration_ms: u64,
    pub turn_count: u32,
    /// Number of tool calls executed during the task. Absent on historical
    /// records written before the field replaced `num_turns`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_count: Option<u32>,
    pub session_id: String,
    pub task_id: String,
    pub usage: Usage,
    /// Optional tool-call labels for policy denials observed during the task.
    /// Sandbox labels use `sandbox: <operation> <path>` after the tool/call
    /// prefix; other sources retain their existing judge and hook labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_denials: Option<Vec<String>>,
}

/// Bounded terminal outcome of one provider attempt.
///
/// This vocabulary is shared by provider-attempt telemetry and session usage
/// audit records. It describes the provider request boundary, not the later
/// agent-loop result classification.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApiAttemptTerminalClass {
    /// The request completed and produced a parseable provider response.
    Completed,
    /// The request stayed silent past the no-data stall deadline.
    Timeout,
    /// The provider attempt future was cancelled before it completed.
    Cancelled,
    /// The request failed at the transport layer: while it was sent (a
    /// connect or stale connection), or while an accepted 2xx response body
    /// was read (a reset, broken pipe, or truncation).
    Transport,
    /// The provider returned a non-2xx HTTP response.
    Http,
    /// The 2xx body could not be decoded or parsed into a provider response.
    BodyParse,
    /// The provider accepted the request, then emitted a terminal
    /// `response.failed` event.
    ResponseFailed,
}

/// The purpose of one `turn_usage` record.
///
/// Historical records have no purpose and mean [`Self::Main`]. Compaction
/// summary attempts are audit data: they count toward task usage and cost, but
/// never describe the main-agent context, seed a resume, or appear in a
/// stream-json `turn_usage` event.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnUsagePurpose {
    /// A main-agent provider request whose measurement describes the context.
    Main,
    /// A compaction summary request; audit only, never a context measurement.
    Compaction,
}

/// Token usage for one main-agent provider attempt.
///
/// Persisted to the session file and, for main-agent attempts, emitted to
/// stream-json output so a machine-mode client can show how full the context
/// is. Per-attempt usage also lets a resumed session know the current
/// context size before the next provider request and makes token cost
/// reconstructible even when a response is retried or discarded.
///
/// The record also names the provider identity of the attempt, so the usage
/// can be tied to the response that produced it, and states whether the
/// provider reported every counter or only some of them. The
/// aggregate records (`task_complete.usage`) keep summing only reported
/// values. Summary and compaction-attempt usage stays session and telemetry
/// audit data and is never streamed as a context measurement.
#[derive(Serialize, Debug, Clone)]
pub struct TurnUsageData {
    pub session_id: String,
    pub task_id: String,
    /// 1-based index of the logical agent turn.
    pub turn: u32,
    pub usage: Usage,
    pub timestamp: Timestamp,
    /// 1-based provider-attempt ordinal. Absent on the original successful
    /// single-attempt shape for compatibility with existing records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Provider-attempt terminal class. Absent on the original successful
    /// single-attempt shape for compatibility with existing records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_class: Option<ApiAttemptTerminalClass>,
    /// Whether the provider reported every required counter. `complete` and
    /// `partial` are the values this record can carry, because a `turn_usage`
    /// record is written only when a usage object was parsed; `unreported`
    /// appears on `api_attempt` records, not here. Absent on records written
    /// before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_presence: Option<UsagePresence>,
    /// The configured model ID for the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model the provider reported serving the response, when its wire
    /// format supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// The provider's response ID for the attempt, when the provider supplied
    /// one, so the usage can be correlated with provider logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    /// The configured input token window for the attempt.
    ///
    /// Present only when the model configures a window and the provider
    /// reported complete usage; a partial measurement never produces a
    /// fraction a client could act on. Absent on records written before the
    /// field existed and on summary or compaction attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Input budget remaining after this attempt's request, computed as the
    /// configured window minus the provider-reported input tokens.
    ///
    /// Same presence rule as [`Self::context_window`]; the value saturates at
    /// zero rather than going negative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_context_tokens: Option<u64>,
    /// Why this attempt ran. Absent on historical and main-agent records, which
    /// both mean [`TurnUsagePurpose::Main`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<TurnUsagePurpose>,
    /// The checkpoint a compaction-purpose attempt belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_id: Option<String>,
    /// The 1-based logical summary request within a compaction operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_step: Option<u32>,
}

/// Deserialization twin for [`TurnUsageData`].
///
/// Every read path validates the record as it is parsed, so a malformed usage
/// record fails loudly in session loading, replay, and usage aggregation
/// instead of letting each consumer trust a different subset of its fields.
/// Unknown fields are ignored and historically absent optional fields remain
/// absent.
#[derive(Deserialize)]
struct TurnUsageDataWire {
    session_id: String,
    task_id: String,
    turn: u32,
    usage: Usage,
    timestamp: Timestamp,
    #[serde(default)]
    attempt: Option<u32>,
    #[serde(default)]
    terminal_class: Option<ApiAttemptTerminalClass>,
    #[serde(default)]
    usage_presence: Option<UsagePresence>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    response_model: Option<String>,
    #[serde(default)]
    provider_request_id: Option<String>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    remaining_context_tokens: Option<u64>,
    #[serde(default)]
    purpose: Option<TurnUsagePurpose>,
    #[serde(default)]
    compaction_id: Option<String>,
    #[serde(default)]
    summary_step: Option<u32>,
}

impl From<TurnUsageDataWire> for TurnUsageData {
    fn from(wire: TurnUsageDataWire) -> Self {
        Self {
            session_id: wire.session_id,
            task_id: wire.task_id,
            turn: wire.turn,
            usage: wire.usage,
            timestamp: wire.timestamp,
            attempt: wire.attempt,
            terminal_class: wire.terminal_class,
            usage_presence: wire.usage_presence,
            model: wire.model,
            response_model: wire.response_model,
            provider_request_id: wire.provider_request_id,
            context_window: wire.context_window,
            remaining_context_tokens: wire.remaining_context_tokens,
            purpose: wire.purpose,
            compaction_id: wire.compaction_id,
            summary_step: wire.summary_step,
        }
    }
}

impl<'de> Deserialize<'de> for TurnUsageData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let data = Self::from(TurnUsageDataWire::deserialize(deserializer)?);
        data.validate().map_err(serde::de::Error::custom)?;
        Ok(data)
    }
}

impl TurnUsageData {
    /// Validate the record's attempt, purpose, budget, presence, and usage
    /// detail invariants.
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.turn >= 1,
            "turn_usage turn must be 1-based, got {}",
            self.turn
        );
        anyhow::ensure!(
            self.usage_presence != Some(UsagePresence::Unreported),
            "turn_usage usage_presence cannot be unreported"
        );
        self.usage.validate_details()?;
        self.validate_budget()?;
        self.validate_purpose()?;
        self.validate_attempt()
    }

    fn validate_budget(&self) -> anyhow::Result<()> {
        match (self.context_window, self.remaining_context_tokens) {
            (None, None) => Ok(()),
            (Some(_), None) | (None, Some(_)) => anyhow::bail!(
                "turn_usage context_window and remaining_context_tokens must be present together"
            ),
            (Some(window), Some(remaining)) => {
                anyhow::ensure!(
                    !matches!(self.purpose, Some(TurnUsagePurpose::Compaction)),
                    "compaction-purpose turn_usage records cannot carry a context budget"
                );
                anyhow::ensure!(
                    self.usage_presence == Some(UsagePresence::Complete),
                    "turn_usage context budget requires complete usage_presence"
                );
                let expected = u64::from(window).saturating_sub(self.usage.input_tokens);
                anyhow::ensure!(
                    remaining == expected,
                    "turn_usage remaining_context_tokens {remaining} does not match \
                     context_window {window} minus input_tokens {} (expected {expected})",
                    self.usage.input_tokens
                );
                Ok(())
            },
        }
    }

    fn validate_purpose(&self) -> anyhow::Result<()> {
        if matches!(self.purpose, Some(TurnUsagePurpose::Compaction)) {
            let Some(compaction_id) = self.compaction_id.as_deref() else {
                anyhow::bail!("compaction-purpose turn_usage record requires compaction_id");
            };
            anyhow::ensure!(
                !compaction_id.trim().is_empty(),
                "compaction-purpose turn_usage record requires nonempty compaction_id"
            );
            let Some(step) = self.summary_step else {
                anyhow::bail!("compaction-purpose turn_usage record requires summary_step");
            };
            anyhow::ensure!(
                step >= 1,
                "compaction-purpose turn_usage summary_step must be 1-based, got {step}"
            );
        } else {
            anyhow::ensure!(
                self.compaction_id.is_none() && self.summary_step.is_none(),
                "main-agent turn_usage record cannot carry compaction_id or summary_step"
            );
        }
        Ok(())
    }

    fn validate_attempt(&self) -> anyhow::Result<()> {
        match (self.attempt, self.terminal_class) {
            (Some(attempt), Some(_)) => {
                anyhow::ensure!(
                    attempt >= 1,
                    "turn_usage attempt must be 1-based, got {attempt}"
                );
                Ok(())
            },
            (None, None) => {
                anyhow::ensure!(
                    !matches!(self.purpose, Some(TurnUsagePurpose::Compaction)),
                    "compaction-purpose turn_usage record requires attempt and terminal_class"
                );
                Ok(())
            },
            (Some(_), None) | (None, Some(_)) => {
                anyhow::bail!("turn_usage attempt and terminal_class must be present together")
            },
        }
    }
}

/// Shared data for `HookEvent` records in both `StreamRecord` and `SessionRecord`.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct HookEventData {
    pub timestamp: Timestamp,
    pub task_id: String,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input_summary: Option<String>,
    pub source_file: PathBuf,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub decision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_decision: Option<String>,
    pub fail_closed: bool,
    pub stdout: String,
    pub stderr: String,
}

/// A single line in an append-only JSONL session file.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "additive lineage fields stay directly on the session_meta variant to preserve the on-disk and stream record shape"
)]
pub enum SessionRecord {
    /// First line of every persisted session file.
    SessionMeta {
        format_version: u32,
        session_id: String,
        /// Timestamp when the session was created.
        timestamp: Timestamp,
        working_directory: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The `[[models]]` entry name the session was created with.
        /// The provider model ID in `model` is not unique when several
        /// entries share one ID with different backends or efforts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_config: Option<String>,
        /// The sanitized provider destination the session was created for.
        /// Additive to format version 4; absent on sessions written before
        /// provider identity was pinned. Boxed to keep the record enum small.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_identity: Option<Box<ProviderIdentity>>,
        tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cake_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_commit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_dirty: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        /// Additive to format version 4; absent on sessions written before
        /// run choices were recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_config: Option<SessionRunConfig>,
        /// Additive to format version 4; absent on sessions written before
        /// context identity was recorded. Boxed to keep the record enum small.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_identity: Option<Box<ContextIdentity>>,
        /// Additive to format version 4; absent on root sessions written before
        /// subagent lineage was recorded and on root lineage fields.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
        #[serde(default)]
        git: GitState,
    },

    TaskStart(TaskStartData),

    /// Initial prompt context used for one invocation.
    ///
    /// These records are append-only audit entries. They are not replayed as
    /// conversation history; a resumed invocation either reuses the stable
    /// prefix named by the latest task-start prefix metadata or rebuilds it
    /// from current AGENTS.md files, skills, and environment state.
    PromptContext {
        session_id: String,
        task_id: String,
        role: Role,
        content: String,
        timestamp: Timestamp,
    },

    Message(MessageData),

    FunctionCall(FunctionCallData),

    FunctionCallOutput(FunctionCallOutputData),

    SkillActivated {
        session_id: String,
        task_id: String,
        timestamp: Timestamp,
        name: String,
        path: PathBuf,
    },

    /// MCP tools activated by `ToolSearch` during one tool batch.
    ///
    /// The record is additive to format version 4. It stores only registered
    /// names, so resume revalidates them against the live MCP catalog instead
    /// of replaying stale schemas.
    McpToolsActivated {
        session_id: String,
        task_id: String,
        timestamp: Timestamp,
        tools: Vec<String>,
    },

    HookEvent(HookEventData),

    Reasoning(ReasoningData),

    TaskComplete(TaskCompleteData),

    /// Per-attempt token usage for a main-agent provider attempt.
    TurnUsage(TurnUsageData),

    /// A child agent run started from this parent session.
    SubagentStart(SubagentStartData),

    /// A child agent run reached a terminal outcome.
    SubagentFinish(SubagentFinishData),

    /// One automatic or explicit compaction started summary generation.
    CompactionStart(CompactionStartData),

    /// One compaction operation ended, whether or not it committed.
    CompactionEnd(CompactionEndData),

    /// One self-contained context checkpoint: a summary of retired history plus
    /// the retained tail that replaces it. The record carries its own version,
    /// so the session `format_version` does not change. Validation runs when the
    /// record is parsed or committed.
    Compaction(CompactionData),
}

/// One boundary event in the append-only session record grammar.
///
/// Conversation and audit records carry no sequence constraint and map to
/// [`Self::Other`]. The event is deliberately narrower than [`SessionRecord`]
/// so replay, diagnostics, and the writer can share one state machine without
/// deserializing full payloads twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRecordEvent<'a> {
    /// The first record in a session file.
    SessionMeta,
    /// The task identity that opens one invocation.
    TaskStart { task_id: &'a str },
    /// The terminal record for the open task.
    TaskComplete { task_id: &'a str },
    /// A prepared compaction operation opened.
    CompactionStart {
        task_id: &'a str,
        checkpoint_id: &'a str,
    },
    /// A compaction checkpoint was appended.
    CompactionCheckpoint {
        task_id: &'a str,
        checkpoint_id: &'a str,
        trigger: CompactionTrigger,
    },
    /// A compaction operation reached a terminal status.
    CompactionEnd {
        task_id: &'a str,
        checkpoint_id: &'a str,
        status: CompactionStatus,
    },
    /// Any record that does not change task or compaction sequence state.
    Other,
}

impl<'a> SessionRecordEvent<'a> {
    /// Classify a raw JSONL record for consumers that intentionally do not
    /// deserialize payloads.
    pub(crate) fn from_json(value: &'a serde_json::Value) -> Result<Self, String> {
        let record_type = json_record_type(value)?;
        match record_type {
            "session_meta" => Ok(Self::SessionMeta),
            "task_start" => Self::task_start(value, record_type),
            "task_complete" => Self::task_complete(value, record_type),
            "compaction_start" => Self::compaction_start(value, record_type),
            "compaction" => Self::compaction_checkpoint(value, record_type),
            "compaction_end" => Self::compaction_end(value, record_type),
            _ => Ok(Self::Other),
        }
    }

    fn task_start(value: &'a serde_json::Value, record_type: &str) -> Result<Self, String> {
        Ok(Self::TaskStart {
            task_id: json_record_field(value, record_type, "task_id")?,
        })
    }

    fn task_complete(value: &'a serde_json::Value, record_type: &str) -> Result<Self, String> {
        Ok(Self::TaskComplete {
            task_id: json_record_field(value, record_type, "task_id")?,
        })
    }

    fn compaction_start(value: &'a serde_json::Value, record_type: &str) -> Result<Self, String> {
        Ok(Self::CompactionStart {
            task_id: json_record_field(value, record_type, "task_id")?,
            checkpoint_id: json_record_field(value, record_type, "checkpoint_id")?,
        })
    }

    fn compaction_checkpoint(
        value: &'a serde_json::Value,
        record_type: &str,
    ) -> Result<Self, String> {
        Ok(Self::CompactionCheckpoint {
            task_id: json_record_field(value, record_type, "task_id")?,
            checkpoint_id: json_record_field(value, record_type, "checkpoint_id")?,
            trigger: json_compaction_trigger(value, record_type)?,
        })
    }

    fn compaction_end(value: &'a serde_json::Value, record_type: &str) -> Result<Self, String> {
        Ok(Self::CompactionEnd {
            task_id: json_record_field(value, record_type, "task_id")?,
            checkpoint_id: json_record_field(value, record_type, "checkpoint_id")?,
            status: json_compaction_status(value, record_type)?,
        })
    }
}

fn json_record_type(value: &serde_json::Value) -> Result<&str, String> {
    value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "record has no type".to_string())
}

fn json_record_field<'a>(
    value: &'a serde_json::Value,
    record_type: &str,
    name: &str,
) -> Result<&'a str, String> {
    value
        .get(name)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{record_type} record has no {name}"))
}

fn json_compaction_status(
    value: &serde_json::Value,
    record_type: &str,
) -> Result<CompactionStatus, String> {
    match json_record_field(value, record_type, "status")? {
        "committed" => Ok(CompactionStatus::Committed),
        "no_op" => Ok(CompactionStatus::NoOp),
        "no_fit" => Ok(CompactionStatus::NoFit),
        "failed" => Ok(CompactionStatus::Failed),
        other => Err(format!("{record_type} record has unknown status '{other}'")),
    }
}

fn json_compaction_trigger(
    value: &serde_json::Value,
    record_type: &str,
) -> Result<CompactionTrigger, String> {
    match json_record_field(value, record_type, "trigger")? {
        "manual" => Ok(CompactionTrigger::Manual),
        "threshold" => Ok(CompactionTrigger::Threshold),
        "overflow" => Ok(CompactionTrigger::Overflow),
        other => Err(format!(
            "{record_type} record has unknown trigger '{other}'"
        )),
    }
}

impl SessionRecord {
    /// Return the session identity named by this record, when its shape
    /// carries one.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::SessionMeta { session_id, .. }
            | Self::PromptContext { session_id, .. }
            | Self::SkillActivated { session_id, .. }
            | Self::McpToolsActivated { session_id, .. }
            | Self::TaskStart(TaskStartData { session_id, .. })
            | Self::TaskComplete(TaskCompleteData { session_id, .. })
            | Self::TurnUsage(TurnUsageData { session_id, .. })
            | Self::SubagentStart(SubagentStartData { session_id, .. })
            | Self::SubagentFinish(SubagentFinishData { session_id, .. })
            | Self::CompactionStart(CompactionStartData { session_id, .. })
            | Self::CompactionEnd(CompactionEndData { session_id, .. })
            | Self::Compaction(CompactionData { session_id, .. }) => Some(session_id),
            Self::FunctionCall(FunctionCallData { session_id, .. })
            | Self::FunctionCallOutput(FunctionCallOutputData { session_id, .. }) => {
                session_id.as_deref()
            },
            Self::Message(_) | Self::HookEvent(_) | Self::Reasoning(_) => None,
        }
    }

    /// Validate compaction field invariants before serialization.
    ///
    /// # Errors
    ///
    /// Rejects an invalid compaction start, end, or checkpoint record.
    pub(crate) fn validate_compaction_fields(&self) -> anyhow::Result<()> {
        match self {
            Self::CompactionStart(data) => data.validate(),
            Self::CompactionEnd(data) => data.validate(),
            Self::Compaction(checkpoint) => checkpoint.validate_structure(),
            _ => Ok(()),
        }
    }

    /// Return the sequence-relevant boundary represented by this record.
    pub(crate) fn sequence_event(&self) -> SessionRecordEvent<'_> {
        match self {
            Self::SessionMeta { .. } => SessionRecordEvent::SessionMeta,
            Self::TaskStart(data) => SessionRecordEvent::TaskStart {
                task_id: &data.task_id,
            },
            Self::TaskComplete(data) => SessionRecordEvent::TaskComplete {
                task_id: &data.task_id,
            },
            Self::CompactionStart(data) => SessionRecordEvent::CompactionStart {
                task_id: &data.task_id,
                checkpoint_id: &data.checkpoint_id,
            },
            Self::Compaction(checkpoint) => SessionRecordEvent::CompactionCheckpoint {
                task_id: &checkpoint.task_id,
                checkpoint_id: &checkpoint.checkpoint_id,
                trigger: checkpoint.trigger,
            },
            Self::CompactionEnd(data) => SessionRecordEvent::CompactionEnd {
                task_id: &data.task_id,
                checkpoint_id: &data.checkpoint_id,
                status: data.status,
            },
            Self::PromptContext { .. }
            | Self::Message(_)
            | Self::FunctionCall(_)
            | Self::FunctionCallOutput(_)
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::Reasoning(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_) => SessionRecordEvent::Other,
        }
    }
}

/// The task or compaction boundary that violates the append-only grammar.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionSequenceError {
    /// `session_meta` may appear only once, as the first record.
    #[error("session_meta may only be the first session record")]
    SessionMetaAfterFirst,
    /// The same task was started twice without a completion in between.
    #[error("task '{task_id}' was started while already open")]
    DuplicateTaskStart { task_id: String },
    /// A later `task_start` reused a task id that an earlier task had started.
    #[error("task '{task_id}' was started more than once in this session")]
    DuplicateTaskId { task_id: String },
    /// A task reached completion without an open `task_start`.
    #[error("task '{task_id}' completed without an open task_start")]
    TaskCompleteWithoutTaskStart { task_id: String },
    /// A task reached completion while a different task was open.
    #[error("task '{task_id}' completed while task '{open_task_id}' was open")]
    TaskCompleteMismatch {
        open_task_id: String,
        task_id: String,
    },
    /// Automatic compaction opened outside any task.
    #[error("compaction '{checkpoint_id}' started outside an open task")]
    CompactionStartWithoutTask { checkpoint_id: String },
    /// A compaction start named a task other than the open task.
    #[error(
        "compaction '{checkpoint_id}' started for task '{task_id}' while task \
         '{open_task_id}' was open"
    )]
    CompactionStartTaskMismatch {
        checkpoint_id: String,
        task_id: String,
        open_task_id: String,
    },
    /// A compaction operation was started while another operation was open.
    #[error(
        "compaction '{checkpoint_id}' started while compaction '{open_checkpoint_id}' was open"
    )]
    CompactionStartWhileOpen {
        open_checkpoint_id: String,
        checkpoint_id: String,
    },
    /// A lifecycle record reused a checkpoint identity already recorded.
    #[error("checkpoint id '{checkpoint_id}' was already recorded in this session")]
    CheckpointIdReuse { checkpoint_id: String },
    /// A compaction checkpoint named a task other than the open task.
    #[error(
        "checkpoint '{checkpoint_id}' named task '{task_id}' while task '{open_task_id}' was open"
    )]
    CompactionCheckpointTaskMismatch {
        checkpoint_id: String,
        task_id: String,
        open_task_id: String,
    },
    /// One compaction operation appended more than one checkpoint.
    #[error("compaction '{checkpoint_id}' appended more than one checkpoint")]
    DuplicateCompactionCheckpoint { checkpoint_id: String },
    /// An automatic checkpoint appeared inside an open task without its start.
    #[error(
        "automatic '{trigger}' checkpoint '{checkpoint_id}' has no open compaction_start while \
         task '{open_task_id}' was open"
    )]
    CompactionCheckpointWithoutStart {
        checkpoint_id: String,
        open_task_id: String,
        trigger: &'static str,
    },
    /// A compaction end arrived while a different operation was open.
    #[error(
        "compaction end '{checkpoint_id}' arrived while compaction '{open_checkpoint_id}' was open"
    )]
    CompactionEndMismatch {
        open_checkpoint_id: String,
        checkpoint_id: String,
    },
    /// A compaction end named a task other than the open task.
    #[error(
        "compaction end '{checkpoint_id}' named task '{task_id}' while task '{open_task_id}' was \
         open"
    )]
    CompactionEndTaskMismatch {
        checkpoint_id: String,
        task_id: String,
        open_task_id: String,
    },
    /// A committed end was written without the checkpoint it commits.
    #[error("compaction '{checkpoint_id}' committed without its checkpoint")]
    CommittedCompactionWithoutCheckpoint { checkpoint_id: String },
    /// A committed end was written without a prepared start.
    #[error("compaction '{checkpoint_id}' committed without a compaction_start")]
    CommittedCompactionWithoutStart { checkpoint_id: String },
    /// A checkpoint was appended and the operation then ended without committing.
    #[error("compaction '{checkpoint_id}' ended without committing after its checkpoint")]
    NonCommittedCompactionAfterCheckpoint { checkpoint_id: String },
}

/// Synthetic task id assigned to a format-3 `result` record's task boundary.
pub const LEGACY_RESULT_TASK_ID: &str = "legacy-result";

/// The open task or compaction operation in a session record sequence.
///
/// The state is advanced one record at a time. An open task or compaction at
/// the end of a file is valid: an interrupted writer may leave either without
/// its terminal record. A new task start abandons an open task and compaction;
/// a completed task closes both, because an interrupted compaction cannot
/// outlive the invocation that owned it. Only one compaction operation may be
/// open at a time, and a checkpoint identity may belong to only one operation.
/// A task id opens at most one task, except the synthetic format-3
/// `legacy-result` id that can mark several result boundaries in one legacy
/// file.
#[derive(Debug)]
pub struct SessionSequence {
    meta_seen: bool,
    task: TaskSequence,
    compaction: CompactionSequence,
    started_tasks: BTreeSet<String>,
    seen_checkpoints: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TaskSequence {
    Idle,
    Open { task_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompactionSequence {
    Idle,
    Started {
        task_id: String,
        checkpoint_id: String,
        checkpoint_seen: bool,
    },
}

impl SessionSequence {
    /// Start a sequence at the beginning of a session file or writer lifetime.
    pub(crate) fn new() -> Self {
        Self {
            meta_seen: false,
            task: TaskSequence::Idle,
            compaction: CompactionSequence::Idle,
            started_tasks: BTreeSet::new(),
            seen_checkpoints: HashSet::new(),
        }
    }

    /// Return the task opened by the most recent unmatched `task_start`.
    pub(crate) fn open_task_id(&self) -> Option<&str> {
        match &self.task {
            TaskSequence::Idle => None,
            TaskSequence::Open { task_id } => Some(task_id),
        }
    }

    /// Advance the sequence, rejecting a record that cannot follow the prior
    /// task and compaction boundaries.
    pub(crate) fn observe(
        &mut self,
        event: SessionRecordEvent<'_>,
    ) -> Result<(), SessionSequenceError> {
        match event {
            SessionRecordEvent::SessionMeta => self.observe_session_meta(),
            SessionRecordEvent::TaskStart { task_id } => self.observe_task_start(task_id),
            SessionRecordEvent::TaskComplete { task_id } => self.observe_task_complete(task_id),
            SessionRecordEvent::CompactionStart {
                task_id,
                checkpoint_id,
            } => self.observe_compaction_start(task_id, checkpoint_id),
            SessionRecordEvent::CompactionCheckpoint {
                task_id,
                checkpoint_id,
                trigger,
            } => self.observe_compaction_checkpoint(task_id, checkpoint_id, trigger),
            SessionRecordEvent::CompactionEnd {
                task_id,
                checkpoint_id,
                status,
            } => self.observe_compaction_end(task_id, checkpoint_id, status),
            SessionRecordEvent::Other => Ok(()),
        }
    }

    const fn observe_session_meta(&mut self) -> Result<(), SessionSequenceError> {
        if self.meta_seen {
            return Err(SessionSequenceError::SessionMetaAfterFirst);
        }
        self.meta_seen = true;
        Ok(())
    }

    fn observe_task_start(&mut self, task_id: &str) -> Result<(), SessionSequenceError> {
        if matches!(&self.task, TaskSequence::Open { task_id: open } if open == task_id) {
            return Err(SessionSequenceError::DuplicateTaskStart {
                task_id: task_id.to_string(),
            });
        }
        if task_id != LEGACY_RESULT_TASK_ID && !self.started_tasks.insert(task_id.to_string()) {
            return Err(SessionSequenceError::DuplicateTaskId {
                task_id: task_id.to_string(),
            });
        }
        self.task = TaskSequence::Open {
            task_id: task_id.to_string(),
        };
        self.compaction = CompactionSequence::Idle;
        Ok(())
    }

    fn observe_task_complete(&mut self, task_id: &str) -> Result<(), SessionSequenceError> {
        let Some(open_task_id) = self.open_task_id() else {
            return Err(SessionSequenceError::TaskCompleteWithoutTaskStart {
                task_id: task_id.to_string(),
            });
        };
        if open_task_id != task_id {
            return Err(SessionSequenceError::TaskCompleteMismatch {
                open_task_id: open_task_id.to_string(),
                task_id: task_id.to_string(),
            });
        }
        self.task = TaskSequence::Idle;
        self.compaction = CompactionSequence::Idle;
        Ok(())
    }

    fn observe_compaction_start(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
    ) -> Result<(), SessionSequenceError> {
        let Some(open_task_id) = self.open_task_id() else {
            return Err(SessionSequenceError::CompactionStartWithoutTask {
                checkpoint_id: checkpoint_id.to_string(),
            });
        };
        if open_task_id != task_id {
            return Err(SessionSequenceError::CompactionStartTaskMismatch {
                checkpoint_id: checkpoint_id.to_string(),
                task_id: task_id.to_string(),
                open_task_id: open_task_id.to_string(),
            });
        }
        if let CompactionSequence::Started {
            checkpoint_id: open_checkpoint_id,
            ..
        } = &self.compaction
        {
            return Err(SessionSequenceError::CompactionStartWhileOpen {
                open_checkpoint_id: open_checkpoint_id.clone(),
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        if self.seen_checkpoints.contains(checkpoint_id) {
            return Err(SessionSequenceError::CheckpointIdReuse {
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        self.seen_checkpoints.insert(checkpoint_id.to_string());
        self.compaction = CompactionSequence::Started {
            task_id: task_id.to_string(),
            checkpoint_id: checkpoint_id.to_string(),
            checkpoint_seen: false,
        };
        Ok(())
    }

    fn observe_compaction_checkpoint(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
        trigger: CompactionTrigger,
    ) -> Result<(), SessionSequenceError> {
        let continues_start = matches!(
            &self.compaction,
            CompactionSequence::Started { checkpoint_id: open, .. } if open == checkpoint_id
        );
        if continues_start {
            return self.record_started_checkpoint(task_id, checkpoint_id);
        }
        self.record_abandoned_or_orphan_checkpoint(checkpoint_id, trigger)
    }

    fn record_started_checkpoint(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
    ) -> Result<(), SessionSequenceError> {
        let CompactionSequence::Started {
            task_id: open_task_id,
            checkpoint_seen,
            ..
        } = &mut self.compaction
        else {
            return Ok(());
        };
        if open_task_id != task_id {
            return Err(SessionSequenceError::CompactionCheckpointTaskMismatch {
                checkpoint_id: checkpoint_id.to_string(),
                task_id: task_id.to_string(),
                open_task_id: open_task_id.clone(),
            });
        }
        if *checkpoint_seen {
            return Err(SessionSequenceError::DuplicateCompactionCheckpoint {
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        *checkpoint_seen = true;
        Ok(())
    }

    fn record_abandoned_or_orphan_checkpoint(
        &mut self,
        checkpoint_id: &str,
        trigger: CompactionTrigger,
    ) -> Result<(), SessionSequenceError> {
        if self.seen_checkpoints.contains(checkpoint_id) {
            return Err(SessionSequenceError::CheckpointIdReuse {
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        let abandons_start = matches!(&self.compaction, CompactionSequence::Started { .. });
        if !abandons_start {
            self.validate_orphan_checkpoint(checkpoint_id, trigger)?;
        }
        self.seen_checkpoints.insert(checkpoint_id.to_string());
        if abandons_start {
            self.compaction = CompactionSequence::Idle;
        }
        Ok(())
    }

    fn validate_orphan_checkpoint(
        &self,
        checkpoint_id: &str,
        trigger: CompactionTrigger,
    ) -> Result<(), SessionSequenceError> {
        let Some(open_task_id) = self.open_task_id() else {
            return Ok(());
        };
        if trigger == CompactionTrigger::Manual {
            return Ok(());
        }
        Err(SessionSequenceError::CompactionCheckpointWithoutStart {
            checkpoint_id: checkpoint_id.to_string(),
            open_task_id: open_task_id.to_string(),
            trigger: compaction_trigger_name(trigger),
        })
    }

    fn observe_compaction_end(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
        status: CompactionStatus,
    ) -> Result<(), SessionSequenceError> {
        let open_task_id = self.open_task_id().map(str::to_string);
        if self.observe_started_compaction_end(task_id, checkpoint_id, status)? {
            self.compaction = CompactionSequence::Idle;
        } else {
            self.observe_standalone_compaction_end(
                task_id,
                checkpoint_id,
                status,
                open_task_id.as_deref(),
            )?;
        }
        Ok(())
    }

    fn observe_started_compaction_end(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
        status: CompactionStatus,
    ) -> Result<bool, SessionSequenceError> {
        let CompactionSequence::Started {
            task_id: compaction_task_id,
            checkpoint_id: open_checkpoint_id,
            checkpoint_seen,
        } = &mut self.compaction
        else {
            return Ok(false);
        };
        if open_checkpoint_id != checkpoint_id {
            return Err(SessionSequenceError::CompactionEndMismatch {
                open_checkpoint_id: open_checkpoint_id.clone(),
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        if compaction_task_id != task_id {
            return Err(SessionSequenceError::CompactionEndTaskMismatch {
                checkpoint_id: checkpoint_id.to_string(),
                task_id: task_id.to_string(),
                open_task_id: compaction_task_id.clone(),
            });
        }
        if status == CompactionStatus::Committed && !*checkpoint_seen {
            return Err(SessionSequenceError::CommittedCompactionWithoutCheckpoint {
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        if status != CompactionStatus::Committed && *checkpoint_seen {
            return Err(
                SessionSequenceError::NonCommittedCompactionAfterCheckpoint {
                    checkpoint_id: checkpoint_id.to_string(),
                },
            );
        }
        Ok(true)
    }

    fn observe_standalone_compaction_end(
        &mut self,
        task_id: &str,
        checkpoint_id: &str,
        status: CompactionStatus,
        open_task_id: Option<&str>,
    ) -> Result<(), SessionSequenceError> {
        if status == CompactionStatus::Committed {
            return Err(SessionSequenceError::CommittedCompactionWithoutStart {
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
        if let Some(open_task_id) = open_task_id
            && open_task_id != task_id
        {
            return Err(SessionSequenceError::CompactionEndTaskMismatch {
                checkpoint_id: checkpoint_id.to_string(),
                task_id: task_id.to_string(),
                open_task_id: open_task_id.to_string(),
            });
        }
        if self.seen_checkpoints.contains(checkpoint_id) {
            return Err(
                SessionSequenceError::NonCommittedCompactionAfterCheckpoint {
                    checkpoint_id: checkpoint_id.to_string(),
                },
            );
        }
        self.seen_checkpoints.insert(checkpoint_id.to_string());
        Ok(())
    }
}

const fn compaction_trigger_name(trigger: CompactionTrigger) -> &'static str {
    match trigger {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Threshold => "threshold",
        CompactionTrigger::Overflow => "overflow",
    }
}

impl Default for SessionSequence {
    fn default() -> Self {
        Self::new()
    }
}

/// Machine-readable category for a `replay_error` stream record.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayErrorKind {
    /// The `--output-format` is not `stream-json`.
    OutputFormat,
    /// The session UUID argument is not a valid UUID.
    InvalidUuid,
    /// No session file exists for the UUID.
    SessionNotFound,
    /// The session file is unreadable or its records are corrupt.
    Corrupt,
    /// The session file's format version is unsupported.
    UnsupportedFormat,
    /// The session file could not be opened (permission denied).
    Permission,
}

/// A single line in `--output-format stream-json` output.
///
/// Live streams emit only task-scoped records and intentionally exclude
/// `session_meta` and `prompt_context`, so live output cannot be mistaken for a
/// complete resumable session file. `cake replay` reuses the same vocabulary
/// and additionally emits `session_meta`, `prompt_context`, `skill_activated`,
/// `mcp_tools_activated`, and, on failure, `replay_error`. A `task_start` may
/// carry optional prompt-prefix selection metadata; it never carries prompt
/// text. New variants and fields are additive.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "additive lineage fields stay directly on the session_meta variant to preserve the stream record shape"
)]
pub enum StreamRecord {
    SessionMeta {
        format_version: u32,
        session_id: String,
        /// Timestamp when the session was created.
        timestamp: Timestamp,
        working_directory: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The `[[models]]` entry name the session was created with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_config: Option<String>,
        /// The sanitized provider destination the session was created for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_identity: Option<Box<ProviderIdentity>>,
        tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cake_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_commit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_dirty: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        /// Additive to format version 4; absent on sessions written before
        /// run choices were recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_config: Option<SessionRunConfig>,
        /// Additive to format version 4; absent on sessions written before
        /// context identity was recorded. Boxed to keep the record enum small.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_identity: Option<Box<ContextIdentity>>,
        /// Additive to format version 4; absent on older or root sessions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
        #[serde(default)]
        git: GitState,
    },

    TaskStart(TaskStartData),

    PromptContext {
        session_id: String,
        task_id: String,
        role: Role,
        content: String,
        timestamp: Timestamp,
    },

    Message(MessageData),

    /// One incremental assistant text update from a provider stream.
    ///
    /// Live streams may emit zero or more deltas before the completed
    /// `message` record. Deltas are never persisted and replay never emits
    /// them.
    MessageDelta(MessageDeltaData),

    /// Retract the partial assistant text emitted by earlier deltas.
    ///
    /// Emitted when the attempt fails or its response is discarded before a
    /// completed `message` record. Live only; never persisted or replayed.
    MessageAborted(MessageAbortedData),

    FunctionCall(FunctionCallData),

    FunctionCallOutput(FunctionCallOutputData),

    SkillActivated {
        session_id: String,
        task_id: String,
        timestamp: Timestamp,
        name: String,
        path: PathBuf,
    },

    /// MCP tools activated by `ToolSearch` during one tool batch.
    ///
    /// The record is additive to format version 4. It stores only registered
    /// names, so resume revalidates them against the live MCP catalog instead
    /// of replaying stale schemas.
    McpToolsActivated {
        session_id: String,
        task_id: String,
        timestamp: Timestamp,
        tools: Vec<String>,
    },

    HookEvent(HookEventData),

    Reasoning(ReasoningData),

    TaskComplete(TaskCompleteData),

    /// One committed context checkpoint, emitted in physical transcript order
    /// by replay. Retained contents are never expanded into duplicate message
    /// or tool events.
    Compaction(CompactionData),

    /// One compaction operation started summary generation.
    CompactionStart(CompactionStartData),

    /// One compaction operation ended, whether or not it committed. A
    /// committed checkpoint precedes its end record in physical order.
    CompactionEnd(CompactionEndData),

    /// Per-attempt usage for a main-agent provider attempt.
    ///
    /// Live streams emit one record for every main-agent attempt that reported
    /// usage, in provider-attempt order and before that response's conversation
    /// records. Clients use the most recent complete record to measure context
    /// use; `task_complete.usage` remains the task aggregate. Summary and
    /// compaction attempts never appear here. Replay emits stored records in
    /// physical order, including records written before the optional budget
    /// fields existed.
    TurnUsage(TurnUsageData),

    /// A child agent run started from this parent session. Emitted on the
    /// parent stream and persisted to the parent session when a run is
    /// dispatched; child conversation records stay in the child session.
    SubagentStart(SubagentStartData),

    /// A child agent run reached a terminal outcome, including completions
    /// during serve idle periods and cancelled runs drained at teardown. The
    /// record names the originating parent task ID even after the active task
    /// changes.
    SubagentFinish(SubagentFinishData),

    /// Structured failure emitted by `cake replay` before the process exits
    /// non-zero, so stream-json parsers can learn why replay failed without
    /// waiting for the exit code. Never emitted by live streams.
    ReplayError {
        /// Session UUID being replayed; absent when the UUID was invalid.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// Machine-readable failure category.
        kind: ReplayErrorKind,
        /// Human-readable failure detail.
        error: String,
        /// Process exit code that accompanies this failure.
        exit_code: u8,
    },
}

impl From<StreamRecord> for SessionRecord {
    fn from(record: StreamRecord) -> Self {
        match record {
            StreamRecord::SessionMeta {
                format_version,
                session_id,
                timestamp,
                working_directory,
                model,
                model_config,
                provider_identity,
                tools,
                cake_version,
                build_commit,
                build_dirty,
                system_prompt,
                run_config,
                context_identity,
                parent_session_id,
                parent_task_id,
                parent_tool_call_id,
                subagent,
                depth,
                git,
            } => Self::SessionMeta {
                format_version,
                session_id,
                timestamp,
                working_directory,
                model,
                model_config,
                provider_identity,
                tools,
                cake_version,
                build_commit,
                build_dirty,
                system_prompt,
                run_config,
                context_identity,
                parent_session_id,
                parent_task_id,
                parent_tool_call_id,
                subagent,
                depth,
                git,
            },
            record => session_record_from_task_stream(record),
        }
    }
}

/// Convert a task-scoped stream record to its persisted counterpart.
fn session_record_from_task_stream(record: StreamRecord) -> SessionRecord {
    match record {
        StreamRecord::TaskStart(d) => SessionRecord::TaskStart(d),
        StreamRecord::PromptContext {
            session_id,
            task_id,
            role,
            content,
            timestamp,
        } => SessionRecord::PromptContext {
            session_id,
            task_id,
            role,
            content,
            timestamp,
        },
        StreamRecord::Message(d) => SessionRecord::Message(d),
        StreamRecord::FunctionCall(d) => SessionRecord::FunctionCall(d),
        StreamRecord::FunctionCallOutput(d) => SessionRecord::FunctionCallOutput(d),
        record => session_record_from_audit_stream(record),
    }
}

fn session_record_from_audit_stream(record: StreamRecord) -> SessionRecord {
    match record {
        StreamRecord::SkillActivated {
            session_id,
            task_id,
            timestamp,
            name,
            path,
        } => SessionRecord::SkillActivated {
            session_id,
            task_id,
            timestamp,
            name,
            path,
        },
        StreamRecord::McpToolsActivated {
            session_id,
            task_id,
            timestamp,
            tools,
        } => SessionRecord::McpToolsActivated {
            session_id,
            task_id,
            timestamp,
            tools,
        },
        StreamRecord::HookEvent(d) => SessionRecord::HookEvent(d),
        StreamRecord::Reasoning(d) => SessionRecord::Reasoning(d),
        StreamRecord::TaskComplete(d) => SessionRecord::TaskComplete(d),
        record => session_record_from_stream_metadata(record),
    }
}

/// Convert the stream-only metadata tail without growing the main conversion
/// match past its complexity ceiling.
fn session_record_from_stream_metadata(record: StreamRecord) -> SessionRecord {
    match record {
        StreamRecord::Compaction(d) => SessionRecord::Compaction(d),
        StreamRecord::CompactionStart(d) => SessionRecord::CompactionStart(d),
        StreamRecord::CompactionEnd(d) => SessionRecord::CompactionEnd(d),
        StreamRecord::TurnUsage(d) => SessionRecord::TurnUsage(d),
        StreamRecord::SubagentStart(d) => SessionRecord::SubagentStart(d),
        StreamRecord::SubagentFinish(d) => SessionRecord::SubagentFinish(d),
        StreamRecord::MessageDelta(_) | StreamRecord::MessageAborted(_) => {
            unreachable!("transient message stream records are never persisted to a session file")
        },
        StreamRecord::ReplayError { .. } => {
            unreachable!("replay_error stream records are never persisted to a session file")
        },
        _ => unreachable!("only stream metadata records are converted here"),
    }
}

impl From<SessionRecord> for StreamRecord {
    fn from(record: SessionRecord) -> Self {
        match record {
            SessionRecord::SessionMeta {
                format_version,
                session_id,
                timestamp,
                working_directory,
                model,
                model_config,
                provider_identity,
                tools,
                cake_version,
                build_commit,
                build_dirty,
                system_prompt,
                run_config,
                context_identity,
                parent_session_id,
                parent_task_id,
                parent_tool_call_id,
                subagent,
                depth,
                git,
            } => Self::SessionMeta {
                format_version,
                session_id,
                timestamp,
                working_directory,
                model,
                model_config,
                provider_identity,
                tools,
                cake_version,
                build_commit,
                build_dirty,
                system_prompt,
                run_config,
                context_identity,
                parent_session_id,
                parent_task_id,
                parent_tool_call_id,
                subagent,
                depth,
                git,
            },
            record => session_record_to_task_stream(record),
        }
    }
}

fn session_record_to_task_stream(record: SessionRecord) -> StreamRecord {
    match record {
        SessionRecord::TaskStart(d) => StreamRecord::TaskStart(d),
        SessionRecord::PromptContext {
            session_id,
            task_id,
            role,
            content,
            timestamp,
        } => StreamRecord::PromptContext {
            session_id,
            task_id,
            role,
            content,
            timestamp,
        },
        SessionRecord::Message(d) => StreamRecord::Message(d),
        SessionRecord::FunctionCall(d) => StreamRecord::FunctionCall(d),
        SessionRecord::FunctionCallOutput(d) => StreamRecord::FunctionCallOutput(d),
        record => session_record_to_audit_stream(record),
    }
}

fn session_record_to_audit_stream(record: SessionRecord) -> StreamRecord {
    match record {
        record @ (SessionRecord::SkillActivated { .. }
        | SessionRecord::McpToolsActivated { .. }) => session_activation_stream_record(record),
        SessionRecord::HookEvent(d) => StreamRecord::HookEvent(d),
        SessionRecord::Reasoning(d) => StreamRecord::Reasoning(d),
        SessionRecord::TaskComplete(d) => StreamRecord::TaskComplete(d),
        record => session_record_to_compaction_stream(record),
    }
}

fn session_record_to_compaction_stream(record: SessionRecord) -> StreamRecord {
    match record {
        SessionRecord::Compaction(d) => StreamRecord::Compaction(d),
        SessionRecord::CompactionStart(d) => StreamRecord::CompactionStart(d),
        SessionRecord::CompactionEnd(d) => StreamRecord::CompactionEnd(d),
        SessionRecord::TurnUsage(d) => StreamRecord::TurnUsage(d),
        SessionRecord::SubagentStart(d) => StreamRecord::SubagentStart(d),
        SessionRecord::SubagentFinish(d) => StreamRecord::SubagentFinish(d),
        _ => unreachable!("only checkpoint and usage records reach this conversion"),
    }
}

fn strip_image_content_ids(images: &mut [ImagePart]) {
    for image in images {
        image.content_id = None;
    }
}

/// Convert one activation metadata record without growing the main conversion
/// match past its complexity ceiling.
fn session_activation_stream_record(record: SessionRecord) -> StreamRecord {
    match record {
        SessionRecord::SkillActivated {
            session_id,
            task_id,
            timestamp,
            name,
            path,
        } => StreamRecord::SkillActivated {
            session_id,
            task_id,
            timestamp,
            name,
            path,
        },
        SessionRecord::McpToolsActivated {
            session_id,
            task_id,
            timestamp,
            tools,
        } => StreamRecord::McpToolsActivated {
            session_id,
            task_id,
            timestamp,
            tools,
        },
        _ => unreachable!("only activation records are converted here"),
    }
}

impl StreamRecord {
    /// Remove payload content ids from every stream payload shape.
    ///
    /// This covers message images, function-call-output text and images, and
    /// payloads retained inside a checkpoint. It keeps replayed and hydrated
    /// stream output in the shape clients received before blob storage existed.
    pub fn strip_content_ids(&mut self) {
        match self {
            Self::Message(data) => strip_image_content_ids(&mut data.images),
            Self::FunctionCallOutput(data) => data.strip_content_ids(),
            Self::Compaction(data) => data.strip_content_ids(),
            Self::SessionMeta { .. }
            | Self::TaskStart(_)
            | Self::PromptContext { .. }
            | Self::FunctionCall(_)
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::Reasoning(_)
            | Self::TaskComplete(_)
            | Self::CompactionStart(_)
            | Self::CompactionEnd(_)
            | Self::MessageDelta(_)
            | Self::MessageAborted(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_)
            | Self::ReplayError { .. } => {},
        }
    }

    /// Convert a [`ConversationItem`] into its corresponding `StreamRecord`
    /// variant without a replay declaration.
    pub fn from_conversation_item(item: &ConversationItem) -> Self {
        Self::from_conversation_item_with_replay(item, None)
    }

    /// Convert a [`ConversationItem`] into a stream record and attach the
    /// registry's execution-time replay declaration to tool call/output data.
    /// The declaration is metadata only and is not part of the provider-facing
    /// conversation item.
    pub fn from_conversation_item_with_replay(
        item: &ConversationItem,
        replay: Option<ReplaySafety>,
    ) -> Self {
        match item {
            ConversationItem::Message {
                role,
                content,
                id,
                status,
                timestamp,
                images,
            } => Self::Message(MessageData {
                role: *role,
                content: content.clone(),
                id: id.clone(),
                status: status.clone(),
                timestamp: *timestamp,
                images: images.clone(),
                undelivered: false,
                origin: None,
            }),
            ConversationItem::FunctionCall {
                id,
                call_id,
                name,
                arguments,
                timestamp,
            } => Self::FunctionCall(FunctionCallData {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                arguments_parse_error: serde_json::from_str::<serde_json::Value>(arguments)
                    .err()
                    .map(|e| e.to_string()),
                replay,
                timestamp: *timestamp,
                session_id: None,
            }),
            ConversationItem::FunctionCallOutput {
                call_id,
                output,
                timestamp,
                images,
            } => Self::FunctionCallOutput(FunctionCallOutputData {
                call_id: call_id.clone(),
                output: output.to_string(),
                content_id: None,
                replay,
                timestamp: *timestamp,
                images: images.clone(),
                session_id: None,
            }),
            ConversationItem::Reasoning {
                id,
                summary,
                encrypted_content,
                content,
                timestamp,
            } => Self::Reasoning(ReasoningData {
                id: id.clone(),
                summary: summary.clone(),
                encrypted_content: encrypted_content.clone(),
                content: content.clone(),
                timestamp: *timestamp,
            }),
        }
    }
}

/// One content id referenced by a persisted session record.
#[derive(Clone, Copy, Debug)]
pub struct ContentIdReference<'a> {
    /// Digest text carried by the record.
    pub id: &'a str,
    /// Whether the referenced bytes must decode as UTF-8 tool-output text.
    pub output_text: bool,
}

impl SessionRecord {
    /// Return every image carried by this record, including images retained
    /// inside a checkpoint.
    ///
    /// This is the shared traversal for blob references; fork provisioning and
    /// future recovery and diagnostics must use it so a new payload-bearing
    /// record cannot be missed by one caller.
    pub(crate) fn image_parts(&self) -> Vec<&ImagePart> {
        match self {
            Self::Message(data) => data.images.iter().collect(),
            Self::FunctionCallOutput(data) => data.images.iter().collect(),
            Self::Compaction(checkpoint) => {
                let mut images = Vec::new();
                for retained in &checkpoint.retained {
                    match &retained.record {
                        RetainedConversationRecord::Message(data) => {
                            images.extend(data.images.iter());
                        },
                        RetainedConversationRecord::FunctionCallOutput(data) => {
                            images.extend(data.images.iter());
                        },
                        RetainedConversationRecord::Reasoning(_)
                        | RetainedConversationRecord::FunctionCall(_) => {},
                    }
                }
                images
            },
            Self::SessionMeta { .. }
            | Self::TaskStart(_)
            | Self::PromptContext { .. }
            | Self::FunctionCall(_)
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::Reasoning(_)
            | Self::TaskComplete(_)
            | Self::CompactionStart(_)
            | Self::CompactionEnd(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_) => Vec::new(),
        }
    }

    /// Return every content id referenced by this record, including ids on
    /// images and output text retained inside a checkpoint.
    ///
    /// Recovery and blob diagnostics share this traversal so a future
    /// payload-bearing record is either visible to both or to neither.
    pub(crate) fn content_references(&self) -> impl Iterator<Item = ContentIdReference<'_>> + '_ {
        let mut output_ids = Vec::new();
        match self {
            Self::FunctionCallOutput(data) => {
                if let Some(id) = data.content_id.as_deref() {
                    output_ids.push(ContentIdReference {
                        id,
                        output_text: true,
                    });
                }
            },
            Self::Compaction(checkpoint) => {
                for retained in &checkpoint.retained {
                    if let RetainedConversationRecord::FunctionCallOutput(data) = &retained.record
                        && let Some(id) = data.content_id.as_deref()
                    {
                        output_ids.push(ContentIdReference {
                            id,
                            output_text: true,
                        });
                    }
                }
            },
            Self::SessionMeta { .. }
            | Self::TaskStart(_)
            | Self::PromptContext { .. }
            | Self::Message(_)
            | Self::FunctionCall(_)
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::Reasoning(_)
            | Self::TaskComplete(_)
            | Self::CompactionStart(_)
            | Self::CompactionEnd(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_) => {},
        }
        self.image_parts()
            .into_iter()
            .filter_map(|image| image.content_id.as_deref())
            .map(|id| ContentIdReference {
                id,
                output_text: false,
            })
            .chain(output_ids)
    }

    /// Return every content id referenced by this record, including ids on
    /// images and output text retained inside a checkpoint.
    pub(crate) fn content_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.content_references().map(|reference| reference.id)
    }

    /// Fill legacy omissions that are no longer absent in newly written sessions.
    pub(crate) fn normalize_legacy_fields(&mut self, fallback_timestamp: Timestamp) {
        match self {
            Self::Message(MessageData { timestamp, .. })
            | Self::FunctionCall(FunctionCallData { timestamp, .. })
            | Self::FunctionCallOutput(FunctionCallOutputData { timestamp, .. })
            | Self::Reasoning(ReasoningData { timestamp, .. }) => {
                timestamp.get_or_insert(fallback_timestamp);
            },
            Self::SessionMeta { .. }
            | Self::TaskStart(_)
            | Self::PromptContext { .. }
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::TaskComplete(_)
            | Self::Compaction(_)
            | Self::CompactionStart(_)
            | Self::CompactionEnd(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_) => {},
        }
    }

    /// Whether this record is a prompt that was accepted but never reached a
    /// provider request. Audit-only records are replayed but never loaded into
    /// conversation history.
    pub const fn is_undelivered_prompt(&self) -> bool {
        matches!(
            self,
            Self::Message(MessageData {
                role: Role::User,
                undelivered: true,
                ..
            })
        )
    }

    /// Convert a `SessionRecord` back into a `ConversationItem`, if applicable.
    /// Returns `None` for session metadata and task boundary records, which have no
    /// `ConversationItem` equivalent.
    pub fn to_conversation_item(&self) -> Option<ConversationItem> {
        match self {
            Self::Message(MessageData {
                role,
                content,
                id,
                status,
                timestamp,
                images,
                undelivered: _,
                origin: _,
            }) => Some(ConversationItem::Message {
                role: *role,
                content: content.clone(),
                id: id.clone(),
                status: status.clone(),
                timestamp: *timestamp,
                images: images.clone(),
            }),
            Self::FunctionCall(FunctionCallData {
                id,
                call_id,
                name,
                arguments,
                arguments_parse_error: _,
                replay: _,
                timestamp,
                session_id: _,
            }) => Some(ConversationItem::FunctionCall {
                id: id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                timestamp: *timestamp,
            }),
            Self::FunctionCallOutput(FunctionCallOutputData {
                call_id,
                output,
                content_id: _,
                replay: _,
                timestamp,
                images,
                session_id: _,
            }) => Some(ConversationItem::FunctionCallOutput {
                call_id: call_id.clone(),
                output: Arc::from(output.as_str()),
                timestamp: *timestamp,
                images: images.clone(),
            }),
            Self::Reasoning(ReasoningData {
                id,
                summary,
                encrypted_content,
                content,
                timestamp,
            }) => Some(ConversationItem::Reasoning {
                id: id.clone(),
                summary: summary.clone(),
                encrypted_content: encrypted_content.clone(),
                content: content.clone(),
                timestamp: *timestamp,
            }),
            Self::SessionMeta { .. }
            | Self::TaskStart(_)
            | Self::PromptContext { .. }
            | Self::SkillActivated { .. }
            | Self::McpToolsActivated { .. }
            | Self::HookEvent(_)
            | Self::TaskComplete(_)
            | Self::Compaction(_)
            | Self::CompactionStart(_)
            | Self::CompactionEnd(_)
            | Self::TurnUsage(_)
            | Self::SubagentStart(_)
            | Self::SubagentFinish(_) => None,
        }
    }
}
