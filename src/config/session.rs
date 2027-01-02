use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use crate::config::{
    BlobStore, owner_only,
    session_jsonl::{
        FileTail, HeaderError, JsonlWriteError, SessionFormat, SessionFramer, SessionHeader,
        SessionRecordDecoder, append_json_record, probe_header_format,
    },
    session_paths::{validate_session_parent, validate_session_target},
};

pub use crate::config::session_jsonl::CURRENT_FORMAT_VERSION;

use anyhow::Context;
use fs4::{FileExt, TryLockError};

use crate::types::ProviderIdentity;
use crate::types::compaction::{
    CompactionCause, CompactionEndData, CompactionRecord, CompactionRecordTracker,
    CompactionRecoveryEvidence, CompactionStatus, CompactionTrigger, SummaryFailureClass,
};
use crate::types::session::{SessionRecordEvent, SessionSequence};
use crate::types::{
    CompactionData, ContextIdentity, ContextProvenance, ContextSeed, GitState, Role,
    SessionLineage, SessionRecord, SessionRunConfig, StoredPromptPrefix, TaskOutcome,
    TaskStartData, TurnUsageData, Usage, prompt_prefix_hash,
};

/// Shared writer that holds the locked append handle for a session JSONL file.
///
/// Both the agent persistence callback and `HookRunner` clone a `SessionWriter`
/// so all writers append through the same file handle and advisory lock,
/// avoiding lock contention between hook records and conversation records.
///
/// The inner `File` is wrapped in a `BufWriter` so that each JSONL record
/// serialized by `serde_json::to_writer` issues a single `write()` syscall
/// instead of many small fragment writes.
///
/// A checkpoint commit is durable: it holds the same mutex through
/// serialization, newline, flush, and `File::sync_data`. Any append, flush, or
/// sync failure moves the shared state terminally to failed while the mutex is
/// held, so every clone rejects later writes instead of appending to a file
/// whose tail is unknown. The failed writer detaches its buffer without a
/// drop-time flush and keeps the locked file until every owner drops.
#[derive(Clone)]
pub struct SessionWriter {
    inner: Arc<Mutex<SessionAppend>>,
    /// The owning session's payload store. Every non-checkpoint append
    /// externalizes a clone of the record against this store before writing.
    blobs: Arc<BlobStore>,
}

/// The shared writer's durable append state.
///
/// `Healthy` owns the buffered file handle. `Failed` owns the first error and
/// retains the same locked handle, so no clone can append after a partial
/// write and the advisory lock outlives every owner. There is no closed
/// state: a writer is created healthy and can only move to failed.
enum SessionAppend {
    Healthy {
        buffer: BufWriter<File>,
        sequence: SessionSequence,
        compaction: CompactionRecordTracker,
    },
    Failed {
        cause: String,
        /// The locked append handle retained for the writer's lifetime.
        ///
        /// This is `None` only inside [`Self::fail`] while the handle moves out
        /// of the buffer; every observable failed state has it populated.
        #[expect(
            dead_code,
            reason = "the handle is held only to keep the advisory lock alive"
        )]
        locked_file: Option<File>,
    },
}

impl SessionAppend {
    fn new(file: File, state: SessionWriterState) -> Self {
        Self::Healthy {
            buffer: BufWriter::new(file),
            sequence: state.sequence,
            compaction: state.compaction,
        }
    }

    /// Borrow the append handle, rejecting a terminally failed writer.
    fn buffer(&mut self) -> anyhow::Result<&mut BufWriter<File>> {
        match self {
            Self::Healthy { buffer, .. } => Ok(buffer),
            Self::Failed { cause, .. } => anyhow::bail!(
                "Session writer is permanently failed after an earlier write error: {cause}"
            ),
        }
    }

    /// Return the preserved cause when the writer has failed terminally.
    fn failure(&self) -> Option<&str> {
        match self {
            Self::Healthy { .. } => None,
            Self::Failed { cause, .. } => Some(cause),
        }
    }

    /// Move to the terminal failed state without flushing unwritten bytes.
    fn fail(&mut self, error: &anyhow::Error) {
        let cause = format!("{error:#}");
        let previous = std::mem::replace(
            self,
            Self::Failed {
                cause: cause.clone(),
                locked_file: None,
            },
        );
        match previous {
            Self::Healthy { buffer, .. } => {
                let (file, unwritten) = buffer.into_parts();
                drop(unwritten);
                *self = Self::Failed {
                    cause,
                    locked_file: Some(file),
                };
            },
            failed @ Self::Failed { .. } => *self = failed,
        }
    }
}

/// Writer state continued from the records already written to a session file.
///
/// Pairs the task and compaction sequence with the compaction record pairing
/// state so a resumed or seeded writer validates new appends against the full
/// history of the file.
pub struct SessionWriterState {
    sequence: SessionSequence,
    compaction: CompactionRecordTracker,
}

impl SessionWriterState {
    /// Rebuild writer state by validating records in file order.
    ///
    /// # Errors
    ///
    /// Returns an error if the records violate the task or compaction sequence
    /// grammar or compaction record pairing rules.
    pub(crate) fn from_records<'a>(
        records: impl IntoIterator<Item = &'a SessionRecord>,
    ) -> anyhow::Result<Self> {
        let mut sequence = SessionSequence::new();
        let mut compaction = CompactionRecordTracker::default();
        for record in records {
            sequence.observe(record.sequence_event())?;
            compaction.observe_record(record)?;
        }
        Ok(Self {
            sequence,
            compaction,
        })
    }
}

impl SessionWriter {
    /// Create a writer that owns the locked append handle and payload store,
    /// continuing the sequence and compaction state of the records already in
    /// the file.
    pub fn new(file: File, blobs: Arc<BlobStore>, state: SessionWriterState) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SessionAppend::new(file, state))),
            blobs,
        }
    }

    /// Append a single record using the shared file handle.
    ///
    /// A `compaction` record routes through [`Self::commit_checkpoint`] so no
    /// caller can persist a checkpoint without its durability and validation
    /// semantics. Every other record is cloned and externalized inside the
    /// write critical section, so a blob failure terminally fails the writer
    /// instead of landing a record whose payload is missing.
    pub fn append_record(&self, record: &SessionRecord) -> anyhow::Result<()> {
        match record {
            SessionRecord::Compaction(checkpoint) => self.commit_checkpoint(checkpoint),
            record => {
                record.validate_compaction_fields()?;
                let tracked = CompactionRecord::from_session_record(record);
                self.write_sequenced(tracked, record.sequence_event(), |buffer| {
                    let externalized = self.blobs.externalize_record(record)?;
                    Session::append_record(buffer, &externalized)
                })
            },
        }
    }

    /// Append one checkpoint and sync it before returning.
    ///
    /// Structural validation runs first and leaves the writer untouched on a
    /// caller error. The whole write then holds the shared mutex and the
    /// advisory lock through externalization, serialization, the newline, the
    /// flush, and `sync_data`. Retained payloads are cloned and externalized
    /// before [`CompactionData::to_record_bytes`] measures the record, so the
    /// ceiling applies to references rather than payload bytes. A blob,
    /// serialization, or size failure is an append failure that terminally
    /// fails every clone.
    pub fn commit_checkpoint(&self, checkpoint: &CompactionData) -> anyhow::Result<()> {
        checkpoint.validate_structure()?;
        self.write_sequenced(
            Some(CompactionRecord::Checkpoint(checkpoint)),
            SessionRecordEvent::CompactionCheckpoint {
                task_id: &checkpoint.task_id,
                checkpoint_id: &checkpoint.checkpoint_id,
                trigger: checkpoint.trigger,
            },
            |buffer| {
                let externalized = self.blobs.externalize_checkpoint(checkpoint)?;
                let bytes = externalized.to_record_bytes()?;
                buffer
                    .write_all(&bytes)
                    .context("Failed to write compaction checkpoint")?;
                buffer.flush().context("Failed to flush session file")?;
                buffer
                    .get_ref()
                    .sync_data()
                    .context("Failed to sync session file")
            },
        )
    }

    /// Run one append against the shared buffer, failing the writer on an I/O
    /// error and rejecting a record that breaks the session grammar.
    ///
    /// Sequence validation happens under the same mutex as the write, so
    /// concurrent clones cannot validate in a different order from the one
    /// they append in. A rejected record leaves the writer healthy because no
    /// bytes or sequence state were committed.
    fn write_sequenced(
        &self,
        tracked: Option<CompactionRecord<'_>>,
        event: SessionRecordEvent<'_>,
        append: impl FnOnce(&mut BufWriter<File>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next_tracker = None;
        let validation = match &mut *state {
            SessionAppend::Healthy {
                sequence,
                compaction,
                ..
            } => {
                if let Some(record) = tracked {
                    let mut candidate = compaction.clone();
                    if let Err(error) = candidate.observe(record) {
                        return Err(error.context(
                            "Rejected session record that violates compaction record pairing",
                        ));
                    }
                    next_tracker = Some(candidate);
                }
                Some(sequence.observe(event))
            },
            SessionAppend::Failed { .. } => None,
        };
        if let Some(Err(error)) = validation {
            return Err(anyhow::Error::new(error)
                .context("Rejected session record that violates the session record grammar"));
        }
        if let Some(candidate) = next_tracker
            && let SessionAppend::Healthy { compaction, .. } = &mut *state
        {
            *compaction = candidate;
        }
        let result = {
            let buffer = state.buffer()?;
            append(buffer)
        };
        if let Err(error) = result {
            state.fail(&error);
            drop(state);
            return Err(error);
        }
        Ok(())
    }

    /// Return the preserved cause when the shared writer has failed terminally.
    ///
    /// Callers check this before any paid provider work so a terminal append
    /// failure cannot be hidden by a disabled feature or a later retry.
    pub fn failure(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .failure()
            .map(str::to_owned)
    }

    /// Reject a terminal writer failure before another append or provider call.
    ///
    /// # Errors
    ///
    /// Returns the preserved first failure with the same cause every later
    /// append would report.
    pub fn ensure_healthy(&self) -> anyhow::Result<()> {
        if let Some(cause) = self.failure() {
            anyhow::bail!(
                "Session writer is permanently failed after an earlier write error: {cause}"
            );
        }
        Ok(())
    }
}

const SESSION_LOCK_RETRY_COUNT: usize = 2;
const SESSION_LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

/// In-memory session state reconstructed from a JSONL file.
///
/// A session represents a conversation with the AI, including its unique ID,
/// working directory, model used, and full record history.
///
/// # Examples
///
/// ```ignore
/// let session = Session::new(uuid::Uuid::new_v4(), PathBuf::from("/project"));
/// assert!(session.records.is_empty());
/// ```
#[derive(Debug, Clone)]
pub struct Session {
    /// Unique session identifier (UUID v4)
    pub id: uuid::Uuid,
    /// Working directory where session was created
    pub working_dir: PathBuf,
    /// Provider model ID used for the session (e.g. `gpt-5.6-luna`).
    pub model: Option<String>,
    /// The `[[models]]` entry name the session was created with
    /// (e.g. `deepseek-flash-max`). Preferred resume identity: the model
    /// ID alone is ambiguous when entries share one ID.
    pub model_config: Option<String>,
    /// Sanitized provider destination pinned when the session was created.
    /// Absent on sessions written before provider identity was recorded.
    pub provider_identity: Option<ProviderIdentity>,
    /// Full system prompt used when the session was created.
    pub system_prompt: Option<String>,
    /// Run choices stored with the session and reapplied on resume.
    pub run_config: Option<SessionRunConfig>,
    /// Sanitized context identity captured when the session was created.
    pub context_identity: Option<ContextIdentity>,
    /// Additive subagent lineage; old sessions decode every field as `None`.
    pub lineage: SessionLineage,
    /// Git repository state captured when the session was created.
    pub git: Option<GitState>,
    /// Full record history (`SessionMeta`, task boundaries, messages, tool calls, etc.)
    pub records: Vec<SessionRecord>,
}

#[derive(Debug, Default)]
struct RecoveryRetryLine {
    last_before_tokens: Option<u64>,
    transient_failures: u32,
}

impl RecoveryRetryLine {
    const fn clear(&mut self) {
        self.last_before_tokens = None;
        self.transient_failures = 0;
    }

    fn update(&mut self, data: &CompactionEndData) {
        let Some(before_tokens) = data.estimated_before_tokens else {
            self.clear();
            return;
        };
        self.last_before_tokens = Some(before_tokens);
        let transient = data.status == CompactionStatus::Failed
            && data
                .failure_class
                .is_some_and(SummaryFailureClass::is_transient);
        self.transient_failures = if transient {
            self.transient_failures.saturating_add(1)
        } else {
            0
        };
    }
}

impl Session {
    /// Creates a new empty session.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let id = uuid::Uuid::new_v4();
    /// let session = Session::new(id, PathBuf::from("/project"));
    /// assert_eq!(session.id, id);
    /// ```
    pub const fn new(id: uuid::Uuid, working_dir: PathBuf) -> Self {
        Self {
            id,
            working_dir,
            model: None,
            model_config: None,
            provider_identity: None,
            system_prompt: None,
            run_config: None,
            context_identity: None,
            lineage: SessionLineage::root(),
            git: None,
            records: Vec::new(),
        }
    }

    /// Replace the root lineage written for a delegated child session.
    #[must_use]
    pub fn with_lineage(mut self, lineage: SessionLineage) -> Self {
        self.lineage = lineage;
        self
    }

    /// Returns the full raw conversation and the latest checkpoint's boundary.
    ///
    /// Restore uses this seed, so the request projector can replace every
    /// conversation item before the latest checkpoint record's position. The boundary is a count
    /// of conversation items, derived by scanning records in order, so it stays
    /// stable across resume and fork without storing an index. Audit-only
    /// undelivered prompts are not conversation items and do not advance it.
    pub fn context_seed(&self) -> ContextSeed {
        let latest = self.latest_checkpoint_index();
        let mut seed = ContextSeed::default();
        for (index, record) in self.records.iter().enumerate() {
            match record {
                SessionRecord::Compaction(checkpoint) if latest == Some(index) => {
                    seed.checkpoint = Some(checkpoint.clone());
                    seed.boundary = Some(seed.messages.len());
                },
                SessionRecord::Compaction(_) => {},
                record if record.is_undelivered_prompt() => {},
                record => {
                    if let Some(item) = record.to_conversation_item() {
                        let replay = match record {
                            SessionRecord::FunctionCall(data) => data.replay,
                            SessionRecord::FunctionCallOutput(data) => data.replay,
                            _ => None,
                        };
                        seed.messages.push(item);
                        seed.provenance.push(ContextProvenance { replay });
                    }
                },
            }
        }
        seed
    }

    /// Returns the durable scheduler recovery evidence for a resumed session.
    ///
    /// A successful task whose final optional threshold attempt failed leaves
    /// a pending retry for the next task's first request. The latest
    /// non-committed optional and mid-task threshold estimates and consecutive
    /// transient timeout or provider failure counts after the newest checkpoint
    /// feed bounded increasing retry suppression so repeated resume attempts do
    /// not loop. Non-transient outcomes reset the transient streak, a
    /// successful task completion clears mid-task suppression while preserving
    /// a pending optional retry, and a committed checkpoint clears all failure
    /// history. Records carrying a compaction cause are classified directly;
    /// older records without one retain the task-end position heuristic.
    pub fn compaction_recovery_evidence(&self) -> CompactionRecoveryEvidence {
        let mut optional = RecoveryRetryLine::default();
        let mut mid_task = RecoveryRetryLine::default();
        for (index, record) in self.records.iter().enumerate() {
            match record {
                SessionRecord::Compaction(_) => {
                    optional.clear();
                    mid_task.clear();
                },
                SessionRecord::CompactionEnd(data)
                    if data.trigger == CompactionTrigger::Threshold =>
                {
                    self.apply_recovery_end(index, data, &mut optional, &mut mid_task);
                },
                SessionRecord::TaskComplete(data)
                    if matches!(data.outcome, TaskOutcome::Success { .. }) =>
                {
                    mid_task.clear();
                },
                _ => {},
            }
        }
        CompactionRecoveryEvidence {
            pending_optional_retry: self.pending_optional_retry(),
            last_optional_failed_before_tokens: optional.last_before_tokens,
            last_mid_task_failed_before_tokens: mid_task.last_before_tokens,
            optional_transient_failures: optional.transient_failures,
            mid_task_transient_failures: mid_task.transient_failures,
        }
    }

    fn apply_recovery_end(
        &self,
        index: usize,
        data: &CompactionEndData,
        optional: &mut RecoveryRetryLine,
        mid_task: &mut RecoveryRetryLine,
    ) {
        if data.status == CompactionStatus::Committed {
            optional.clear();
            mid_task.clear();
            return;
        }
        match data.cause {
            Some(cause) => {
                if cause.failure_blocks_sending() {
                    return;
                }
                if cause.suppresses_optional_retry() {
                    optional.update(data);
                }
                if cause.suppresses_mid_task_retry() {
                    mid_task.update(data);
                }
            },
            None => {
                if self.is_task_end_threshold_end(index, data) {
                    optional.update(data);
                } else {
                    mid_task.update(data);
                }
            },
        }
    }

    fn is_task_end_threshold_end(&self, index: usize, data: &CompactionEndData) -> bool {
        let Some((complete_index, complete)) = self
            .records
            .iter()
            .enumerate()
            .skip(index.saturating_add(1))
            .find_map(|(index, record)| match record {
                SessionRecord::TaskComplete(complete) => Some((index, complete)),
                _ => None,
            })
        else {
            return false;
        };
        if complete.task_id != data.task_id
            || !matches!(complete.outcome, TaskOutcome::Success { .. })
        {
            return false;
        }
        !self.records[index.saturating_add(1)..complete_index]
            .iter()
            .any(|record| {
                !record.is_undelivered_prompt() && record.to_conversation_item().is_some()
            })
    }

    fn pending_optional_retry(&self) -> bool {
        let Some((complete_index, complete)) =
            self.records
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, record)| match record {
                    SessionRecord::TaskComplete(data) => Some((index, data)),
                    _ => None,
                })
        else {
            return false;
        };
        if !matches!(complete.outcome, TaskOutcome::Success { .. })
            || self.records_after_completion_reset_pending(complete_index + 1)
        {
            return false;
        }
        let Some(start_index) = self.records[..complete_index].iter().rposition(|record| {
            matches!(
                record,
                SessionRecord::TaskStart(task) if task.task_id == complete.task_id
            )
        }) else {
            return false;
        };
        let task = &self.records[start_index..complete_index];
        let last_conversation = task.iter().rposition(|record| {
            !record.is_undelivered_prompt() && record.to_conversation_item().is_some()
        });
        let tail_start = last_conversation.map_or(0, |index| index.saturating_add(1));
        Self::task_tail_arms_optional_retry(&task[tail_start..], &complete.task_id)
    }

    fn task_tail_arms_optional_retry(tail: &[SessionRecord], task_id: &str) -> bool {
        for record in tail.iter().rev() {
            match record {
                SessionRecord::Compaction(_) => return false,
                SessionRecord::CompactionEnd(data)
                    if data.task_id == task_id
                        && data.trigger == CompactionTrigger::Threshold
                        && data.cause.is_none_or(CompactionCause::arms_next_task_retry) =>
                {
                    return data.status == CompactionStatus::Failed
                        && data.estimated_before_tokens.is_some();
                },
                _ => {},
            }
        }
        false
    }

    fn records_after_completion_reset_pending(&self, start: usize) -> bool {
        self.records[start..].iter().any(|record| {
            matches!(
                record,
                SessionRecord::TaskStart(_) | SessionRecord::Compaction(_)
            )
        })
    }

    /// Returns the record index of the latest `compaction` checkpoint.
    ///
    /// Restore, fork seeding, and [`Self::context_seed`] all select the newest
    /// checkpoint through this one rule, so they cannot disagree about which
    /// summary is active.
    pub fn latest_checkpoint_index(&self) -> Option<usize> {
        self.records
            .iter()
            .rposition(|record| matches!(record, SessionRecord::Compaction(_)))
    }

    /// Returns the usage of the most recent provider attempt that reported it
    /// after the newest checkpoint.
    ///
    /// Scans from the end of the record history so later task-boundary
    /// records (for example `TaskComplete`) do not hide the last usage audit.
    /// A checkpoint starts a new projected context, so usage written before it
    /// describes retired history and never seeds a resume. Lets a resumed
    /// session know its current context size before the first new provider
    /// request.
    pub fn last_turn_usage(&self) -> Option<Usage> {
        self.records
            .iter()
            .rev()
            .take_while(|record| !matches!(record, SessionRecord::Compaction(_)))
            .find_map(|record| match record {
                SessionRecord::TurnUsage(TurnUsageData {
                    usage,
                    purpose: None | Some(crate::types::TurnUsagePurpose::Main),
                    usage_presence,
                    ..
                }) if !matches!(
                    usage_presence,
                    Some(
                        crate::types::UsagePresence::Partial
                            | crate::types::UsagePresence::Unreported
                    )
                ) =>
                {
                    Some(*usage)
                },
                _ => None,
            })
    }

    /// Reconstruct stored stable prompt-prefix candidates, newest first.
    ///
    /// The prompt text stays in `session_meta.system_prompt` and the first task
    /// of each owner's stable `PromptContext` records. Later hook and
    /// output-schema context stays audit-only. Each `task_start` consumes the
    /// Developer contents accumulated for its task id, so a repeated task id
    /// cannot merge context from an earlier task. Missing prefix metadata, a
    /// missing system prompt, an incomplete stable group, or a hash mismatch
    /// skips that candidate so older complete candidates remain available.
    pub fn stored_prompt_prefixes(&self) -> Vec<StoredPromptPrefix> {
        let Some(system_prompt) = self.system_prompt.as_deref() else {
            return Vec::new();
        };
        let mut developer_by_task: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut candidates = Vec::new();
        for record in &self.records {
            match record {
                SessionRecord::PromptContext {
                    task_id,
                    role: Role::Developer,
                    content,
                    ..
                } => developer_by_task
                    .entry(task_id.as_str())
                    .or_default()
                    .push(content.as_str()),
                SessionRecord::TaskStart(task) => {
                    let contents = developer_by_task
                        .remove(task.task_id.as_str())
                        .unwrap_or_default();
                    if let Some(candidate) = prompt_prefix_candidate(task, system_prompt, &contents)
                    {
                        candidates.push(candidate);
                    }
                },
                _ => {},
            }
        }
        candidates.reverse();
        candidates
    }

    /// Returns the names of skills activated during this session.
    pub fn activated_skills(&self) -> HashSet<String> {
        self.records
            .iter()
            .filter_map(|record| match record {
                SessionRecord::SkillActivated { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    }

    /// Returns the MCP tool names activated by `ToolSearch` in this session.
    ///
    /// Records are additive, so the union of every activation batch is the
    /// current set. Resume and fork revalidate each name against the live MCP
    /// catalog and the current tool allowlist before registering it.
    pub fn activated_mcp_tools(&self) -> HashSet<String> {
        self.records
            .iter()
            .flat_map(|record| match record {
                SessionRecord::McpToolsActivated { tools, .. } => tools.as_slice(),
                _ => &[],
            })
            .cloned()
            .collect()
    }

    /// Loads an append-only session from a JSONL file as raw records.
    ///
    /// Current format-4 sessions and read-only legacy formats 2 and 3 decode
    /// through the shared header and record codec. Payload references are not
    /// resolved here. Callers that build provider input must hydrate through
    /// [`crate::config::DataDir`] or [`crate::config::BlobStore::hydrate_session`]
    /// first.
    ///
    /// The session path and its parent must be safe before any record is read:
    /// a symlinked or non-regular session file and a symlinked or non-directory
    /// parent are rejected, and the file is opened without following a final
    /// symlink where the platform supports it.
    ///
    /// # Errors
    ///
    /// Returns an error if the path is unsafe, the file cannot be opened, any
    /// line cannot be parsed as valid JSON, or the records violate the session
    /// record sequence.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        validate_session_parent(path, false, "load")?;
        validate_session_target(path, "load")?;
        let mut options = OpenOptions::new();
        options.read(true);
        owner_only::apply_session_options(&mut options);
        let file = options
            .open(path)
            .with_context(|| format!("Failed to open session file: {}", path.display()))?;
        if !file
            .metadata()
            .with_context(|| format!("Failed to inspect session file: {}", path.display()))?
            .is_file()
        {
            anyhow::bail!(
                "Failed to load session file '{}': path is not a regular file",
                path.display()
            );
        }
        Self::read_from(BufReader::new(file), path)
    }

    /// Load a session through a file already opened for append as raw records.
    ///
    /// [`Self::load`] opens its own handle. A caller that must lock first ---
    /// such as the checkpoint append command --- uses this instead, so the
    /// identity check, the derived boundary, and the append all happen under
    /// one advisory lock without opening a second handle. The handle is rewound
    /// to the start of the file before it is read. Payload references are not
    /// resolved here; provider-bound callers must hydrate first.
    pub fn load_from_append_handle(file: &File, path: &Path) -> anyhow::Result<Self> {
        let mut reader = file;
        reader
            .seek(std::io::SeekFrom::Start(0))
            .with_context(|| format!("Failed to read session file: {}", path.display()))?;
        Self::read_from(BufReader::new(reader), path)
    }

    /// Read a session from an open stream, the shared body of [`Self::load`]
    /// and [`Self::load_from_append_handle`].
    fn read_from(reader: impl BufRead, path: &Path) -> anyhow::Result<Self> {
        let mut framer = SessionFramer::new(reader);
        let header =
            SessionHeader::read_framed(&mut framer).map_err(|error| header_error(error, path))?;
        let id = header
            .parsed_session_id()
            .with_context(|| format!("Invalid session UUID '{}'", header.session_id))?;
        let mut decoder = SessionRecordDecoder::new(&header);
        let SessionHeader {
            meta,
            timestamp,
            working_directory,
            model,
            model_config,
            provider_identity,
            system_prompt,
            run_config,
            context_identity,
            lineage,
            git,
            ..
        } = header;
        let records = read_session_records(&mut framer, path, timestamp, meta, id, &mut decoder)?;

        Ok(Self {
            id,
            working_dir: working_directory,
            model,
            model_config,
            provider_identity,
            system_prompt,
            run_config,
            context_identity,
            lineage,
            git: Some(git),
            records,
        })
    }

    /// Create a new session file, write its metadata record, and return a locked append handle.
    ///
    /// The session file and any directory created for it are owner-only on
    /// Unix, independent of the process umask. A symlinked or non-directory
    /// parent, or a symlinked final component, is rejected.
    pub fn create_on_disk(path: &Path, meta: &SessionRecord) -> anyhow::Result<File> {
        if !matches!(meta, SessionRecord::SessionMeta { .. }) {
            anyhow::bail!("First record in a new session file must be session_meta");
        }
        validate_session_parent(path, true, "create")?;
        validate_session_target(path, "create")?;

        let mut options = OpenOptions::new();
        options.read(true).append(true).create_new(true);
        owner_only::apply_session_options(&mut options);
        let mut file = options
            .open(path)
            .with_context(|| format!("Failed to create session file: {}", path.display()))?;
        owner_only::set_file_owner_only(&file).with_context(|| {
            format!(
                "Failed to create session file '{}': cannot set owner-only mode {:04o}",
                path.display(),
                owner_only::OWNER_ONLY_FILE_MODE
            )
        })?;
        lock_session_file(&file, path)?;
        Self::append_record(&mut file, meta)?;
        Ok(file)
    }

    /// Open an existing session file for append and acquire an advisory lock.
    ///
    /// The final component must be a regular file, not a symlink, and its
    /// parent must be a real directory. A legacy format-2 or format-3 header
    /// is rejected with [`LegacySessionWriteError`] before any mode change or
    /// tail repair. On Unix a broader file mode is tightened to `0600` before
    /// the caller can write. An incomplete final record left by an interrupted
    /// writer is repaired under the lock after the mode check, so the next
    /// append starts at a record boundary. See [`repair_partial_tail`].
    pub fn open_for_append(path: &Path) -> anyhow::Result<File> {
        validate_session_parent(path, false, "open")?;
        validate_session_target(path, "open")?;

        let mut options = OpenOptions::new();
        options.read(true).append(true);
        owner_only::apply_session_options(&mut options);
        let file = options
            .open(path)
            .with_context(|| format!("Failed to open session file: {}", path.display()))?;
        if !file
            .metadata()
            .with_context(|| format!("Failed to inspect session file: {}", path.display()))?
            .is_file()
        {
            anyhow::bail!(
                "Failed to open session file '{}': path is not a regular file (required mode {:04o})",
                path.display(),
                owner_only::OWNER_ONLY_FILE_MODE
            );
        }
        lock_session_file(&file, path)?;
        ensure_appendable_format(&file, path)?;
        owner_only::set_file_owner_only(&file).with_context(|| {
            format!(
                "Failed to open session file '{}': cannot set owner-only mode {:04o}",
                path.display(),
                owner_only::OWNER_ONLY_FILE_MODE
            )
        })?;
        repair_partial_tail(&file, path).map(|()| file)
    }

    /// Append one JSONL session record and flush it to disk.
    ///
    /// Accepts any `Write` implementor so callers can pass a `File` directly
    /// (e.g., during session creation) or a `BufWriter<File>` (shared writer).
    pub fn append_record(file: &mut impl Write, record: &SessionRecord) -> anyhow::Result<()> {
        record.validate_compaction_fields()?;
        append_json_record(file, record).map_err(|error| match error {
            JsonlWriteError::Serialize(source) => {
                anyhow::Error::new(source).context("Failed to serialize session record")
            },
            JsonlWriteError::Newline(source) => {
                anyhow::Error::new(source).context("Failed to write newline")
            },
            JsonlWriteError::Flush(source) => {
                anyhow::Error::new(source).context("Failed to flush session file")
            },
        })
    }

    /// Append multiple JSONL session records.
    pub fn append_records(file: &mut impl Write, records: &[SessionRecord]) -> anyhow::Result<()> {
        for record in records {
            Self::append_record(file, record)?;
        }
        Ok(())
    }
}

fn prompt_prefix_candidate(
    task: &TaskStartData,
    system_prompt: &str,
    developer_contents: &[&str],
) -> Option<StoredPromptPrefix> {
    let data = task.prompt_prefix.as_deref()?;
    let developer_messages = developer_contents
        .get(..data.stable_developer_count)?
        .iter()
        .map(|content| String::from(*content))
        .collect::<Vec<_>>();
    let stable_len = prompt_prefix_stable_len(data.runtime_context, data.stable_developer_count)?;
    if prompt_prefix_hash(system_prompt, &developer_messages[..stable_len])
        != data.stable_prompt_hash
    {
        return None;
    }
    Some(StoredPromptPrefix {
        system_prompt: system_prompt.to_owned(),
        developer_messages,
        runtime_context: data.runtime_context,
        stable_prompt_hash: data.stable_prompt_hash.clone(),
        context_fingerprint: data.context_fingerprint.clone(),
    })
}

const fn prompt_prefix_stable_len(runtime_context: bool, count: usize) -> Option<usize> {
    if runtime_context {
        count.checked_sub(1)
    } else {
        Some(count)
    }
}

/// Reject a legacy session file before an append can change its mode or tail.
fn ensure_appendable_format(file: &File, path: &Path) -> anyhow::Result<()> {
    let mut reader = BufReader::new(file);
    let probe = probe_header_format(&mut reader).map_err(|error| header_error(error, path))?;
    let legacy = probe
        .format
        .filter(|format| format.is_legacy())
        .or_else(|| {
            probe
                .format_version
                .and_then(SessionFormat::from_legacy_version)
        });
    let Some(legacy) = legacy else {
        return Ok(());
    };
    Err(LegacySessionWriteError {
        session_id: path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("<unknown>")
            .to_owned(),
        version: probe.format_version.unwrap_or_else(|| legacy.version()),
    }
    .into())
}

/// Restore a record boundary in a session file whose last write was interrupted.
///
/// [`Session::load`] tolerates an incomplete final record, but the file itself
/// stays unframed: the next append would concatenate its record onto the
/// partial bytes and leave a malformed interior line that no later load can
/// read. This runs under the writer lock, before the append handle is used, and
/// it touches only the unterminated final line:
///
/// - A [`FileTail::CompleteObject`] that decodes as a current session record
///   lost only its terminating newline, so the newline is appended and the
///   record is kept.
/// - A [`FileTail::Partial`], [`FileTail::PartialUtf8`], or complete JSON
///   object that is not a current session record is an incomplete fragment and
///   is truncated. The `PartialUtf8` shape is left when the writer stopped
///   inside a multibyte character.
///
/// Complete records are never modified, and a [`FileTail::AtBoundary`] leaves
/// the file byte-for-byte unchanged. A malformed line that is terminated by a
/// newline, wherever it appears, is never treated as a recoverable tail: the
/// repair cannot tell where the writer meant to stop, so loading reports it
/// instead. The telemetry sidecar deliberately has the opposite policy for a
/// complete unterminated object: it truncates every unterminated tail because
/// a telemetry record is not committed until its newline is written.
fn repair_partial_tail(file: &File, path: &Path) -> anyhow::Result<()> {
    let len = file
        .metadata()
        .with_context(|| format!("Failed to inspect session file: {}", path.display()))?
        .len();
    let tail = FileTail::read(file, len)
        .with_context(|| format!("Failed to read session file: {}", path.display()))?;

    let mut handle = file;
    match tail {
        FileTail::AtBoundary => Ok(()),
        FileTail::CompleteObject { len: tail_len } => {
            if !complete_tail_is_session_record(file, len, tail_len, path)? {
                return truncate_incomplete_tail(file, path, len, tail_len);
            }
            tracing::warn!(
                "Session file {} ends with a complete record missing its trailing newline; terminating the record",
                path.display()
            );
            handle
                .write_all(b"\n")
                .with_context(|| format!("Failed to repair session file: {}", path.display()))
        },
        FileTail::Partial { len: tail_len } | FileTail::PartialUtf8 { len: tail_len } => {
            truncate_incomplete_tail(file, path, len, tail_len)
        },
    }
}

/// Check whether an unterminated complete JSON object is a decodable session
/// record rather than an ignored final fragment.
fn complete_tail_is_session_record(
    file: &File,
    len: u64,
    tail_len: u64,
    path: &Path,
) -> anyhow::Result<bool> {
    let offset = len.checked_sub(tail_len).ok_or_else(|| {
        anyhow::anyhow!(
            "Session file {} tail length {tail_len} exceeds file length {len}",
            path.display()
        )
    })?;
    let size = usize::try_from(tail_len)
        .with_context(|| format!("Session file {} tail is too large", path.display()))?;
    let mut bytes = vec![0; size];
    let mut handle = file;
    handle
        .seek(std::io::SeekFrom::Start(offset))
        .with_context(|| format!("Failed to read session file: {}", path.display()))?;
    handle
        .read_exact(&mut bytes)
        .with_context(|| format!("Failed to read session file: {}", path.display()))?;
    Ok(serde_json::from_slice::<SessionRecord>(&bytes).is_ok())
}

fn truncate_incomplete_tail(
    file: &File,
    path: &Path,
    len: u64,
    tail_len: u64,
) -> anyhow::Result<()> {
    if tail_len == len {
        anyhow::bail!(
            "Session file {} has no complete record to recover; the first record was never written",
            path.display()
        );
    }

    tracing::warn!(
        "Truncating {tail_len} incomplete byte(s) from the final record of session file {}",
        path.display()
    );
    file.set_len(len - tail_len)
        .with_context(|| format!("Failed to repair session file: {}", path.display()))
}

fn header_error(error: HeaderError, path: &Path) -> anyhow::Error {
    match error {
        HeaderError::Empty => anyhow::anyhow!("Session file is empty"),
        HeaderError::NotUtf8 => anyhow::anyhow!(
            "Session file {} begins with a record that is not valid UTF-8",
            path.display()
        ),
        HeaderError::Read(source) => anyhow::Error::new(source)
            .context(format!("Failed to read session file: {}", path.display())),
        HeaderError::NotSessionMeta => anyhow::anyhow!(
            "Unsupported session file format: expected session_meta, session_start, or init as first record in {}",
            path.display()
        ),
        HeaderError::UnsupportedVersion { found, expected } => anyhow::anyhow!(
            "Unsupported session format_version: {found} (expected {expected}). Session file: {}",
            path.display()
        ),
        HeaderError::Parse(source) => anyhow::Error::new(source).context(format!(
            "Failed to parse session_meta record of session file: {}",
            path.display()
        )),
        HeaderError::InvalidSnapshot(message) => anyhow::anyhow!(
            "Invalid session_meta snapshot in session file {}: {message}",
            path.display()
        ),
    }
}

fn read_session_records<R: std::io::BufRead>(
    framer: &mut SessionFramer<R>,
    path: &Path,
    session_timestamp: crate::types::Timestamp,
    meta: SessionRecord,
    session_id: uuid::Uuid,
    decoder: &mut SessionRecordDecoder,
) -> anyhow::Result<Vec<SessionRecord>> {
    let mut sequence = SessionSequence::new();
    sequence
        .observe(meta.sequence_event())
        .map_err(|error| anyhow::anyhow!("invalid session record sequence: {error}"))?;
    let mut records = vec![meta];
    let session_id = session_id.to_string();
    let mut compaction = CompactionRecordTracker::default();

    while let Some(line) = framer
        .next_record()
        .with_context(|| format!("Failed to read session file: {}", path.display()))?
    {
        let Some(text) = line.text.as_deref() else {
            tracing::warn!(
                "Ignoring partial final session record in {}: line {} ends inside a multibyte character",
                path.display(),
                line.line_number
            );
            break;
        };
        match decoder.decode(text) {
            Ok(parsed) => {
                for mut record in parsed {
                    validate_decoded_record(
                        &mut record,
                        line.line_number,
                        session_timestamp,
                        &session_id,
                        path,
                        &mut sequence,
                        &mut compaction,
                    )?;
                    records.push(record);
                }
            },
            Err(error) if line.partial_tail => {
                tracing::warn!(
                    "Ignoring partial final session record in {}: {}",
                    path.display(),
                    error
                );
                break;
            },
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to parse line {} of session file: {}",
                        line.line_number,
                        path.display()
                    )
                });
            },
        }
    }

    Ok(records)
}

fn validate_decoded_record(
    record: &mut SessionRecord,
    line_number: usize,
    session_timestamp: crate::types::Timestamp,
    session_id: &str,
    path: &Path,
    sequence: &mut SessionSequence,
    compaction: &mut CompactionRecordTracker,
) -> anyhow::Result<()> {
    record.normalize_legacy_fields(session_timestamp);
    validate_record_session_id(record, session_id, line_number, path)?;
    compaction.observe_record(record).with_context(|| {
        format!(
            "Failed to validate compaction record on line {line_number} of session file: {}",
            path.display()
        )
    })?;
    sequence.observe(record.sequence_event()).map_err(|error| {
        anyhow::anyhow!("invalid session record sequence on line {line_number}: {error}")
    })
}

fn validate_record_session_id(
    record: &SessionRecord,
    session_id: &str,
    line_number: usize,
    path: &Path,
) -> anyhow::Result<()> {
    let Some(found) = record.session_id() else {
        return Ok(());
    };
    if found == session_id {
        return Ok(());
    }
    if let SessionRecord::Compaction(checkpoint) = record {
        ensure_checkpoint_matches_session(checkpoint, session_id).with_context(|| {
            format!(
                "Failed to validate compaction checkpoint in session file: {} (line {line_number})",
                path.display()
            )
        })?;
    }
    anyhow::bail!(
        "Invalid session record on line {line_number} of session file {}: session_id '{found}' does not match session {session_id}",
        path.display()
    )
}

/// Reject a checkpoint recorded for a different session.
///
/// Fork seeding must re-envelope the copied checkpoint for the new session.
/// A checkpoint that still names the source session means that step was
/// skipped, so loading fails loudly instead of projecting another session's
/// summary.
pub fn ensure_checkpoint_matches_session(
    checkpoint: &CompactionData,
    session_id: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        checkpoint.session_id == session_id,
        "Compaction checkpoint '{}' belongs to session {}, not {session_id}",
        checkpoint.checkpoint_id,
        checkpoint.session_id
    );
    Ok(())
}

fn lock_session_file(file: &File, path: &Path) -> anyhow::Result<()> {
    if try_lock_session_file_with_retries(file, path)? {
        return Ok(());
    }

    Err(session_lock_conflict_error(path))
}

fn try_lock_session_file_with_retries(file: &File, path: &Path) -> anyhow::Result<bool> {
    for _ in 0..SESSION_LOCK_RETRY_COUNT {
        if try_lock_session_file(file, path)? {
            return Ok(true);
        }
        thread::sleep(SESSION_LOCK_RETRY_DELAY);
    }

    try_lock_session_file(file, path)
}

/// The result of a non-blocking check for an active session writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLiveness {
    /// Another process holds the session's append lock.
    Live,
    /// The lock is free, so no writer is currently appending.
    NotLive,
    /// The file could not be opened or its lock state could not be inspected.
    Unknown,
}

/// Probe whether a session file is held by an active writer.
///
/// The probe opens the regular file read-only without following a symlink and
/// makes one non-blocking advisory lock attempt. The lock is released as soon
/// as the probe returns. A missing, unreadable, symlinked, or non-regular file,
/// or an unsupported lock operation, reports `Unknown` rather than waiting or
/// mutating the session.
pub fn probe_session_liveness(path: &Path) -> SessionLiveness {
    let Ok(file) = crate::config::session_metadata::open_regular(path) else {
        return SessionLiveness::Unknown;
    };
    match FileExt::try_lock(&file) {
        Ok(()) => SessionLiveness::NotLive,
        Err(TryLockError::WouldBlock) => SessionLiveness::Live,
        Err(TryLockError::Error(_)) => SessionLiveness::Unknown,
    }
}

/// The session file uses a legacy format that cannot be appended in place.
#[derive(Debug, thiserror::Error)]
#[error(
    "Session {session_id} uses legacy format_version {version} and cannot be appended in place; use --read-only to resume it or --fork to create a current-format session"
)]
pub struct LegacySessionWriteError {
    /// Session id from the legacy header.
    pub session_id: String,
    /// Legacy header format version.
    pub version: u32,
}

/// The session file is locked by another cake invocation.
///
/// This is an operational conflict rather than an input error: the caller's
/// input is valid and can succeed once the other invocation finishes. Callers
/// that report structured failures downcast this type instead of matching the
/// message.
#[derive(Debug, thiserror::Error)]
#[error(
    "Another cake invocation is currently writing to session {session_id}. Wait for it to finish or run in a different directory."
)]
pub struct SessionLockedError {
    /// Session id from the session file name, or `<unknown>`.
    pub session_id: String,
}

fn session_lock_conflict_error(path: &Path) -> anyhow::Error {
    let session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("<unknown>")
        .to_string();
    SessionLockedError { session_id }.into()
}

fn try_lock_session_file(file: &File, path: &Path) -> anyhow::Result<bool> {
    match FileExt::try_lock(file) {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("Failed to lock session file: {}", path.display()))
        },
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
