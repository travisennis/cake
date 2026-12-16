//! Adaptive compaction scheduling and bounded pressure recovery.
//!
//! Persisted CLI and serve runs share one scheduler. The soft line gates
//! optional task-end compaction after the final answer and permitted `Stop`
//! follow-up, before `task_complete`. The hard line gates every logical
//! provider request: at or above it Cake must commit a checkpoint before
//! sending, and stops safely when no safe fit exists. A classified provider
//! pressure verdict still gets one bounded `overflow` checkpoint and retry.
//! Optional summary failures are retried before the next task's first request;
//! transient retry suppression prevents loops without ever dropping history.

use crate::types::Timestamp;
use uuid::Uuid;

use crate::clients::agent_state::PreparationSource;
use crate::clients::compaction::{
    self, AgentSummaryCaller, CompactionCancellationWatcher, DEFAULT_SUMMARY_TIMEOUT, FixedRequest,
    Preparation, PreparationInput, PreparationMeasure, PrepareOutcome, PreparedCompaction,
    SUMMARY_INSTRUCTION_VERSION, SummaryFailure,
};
use crate::types::compaction::{
    CompactionEndData, CompactionRecoveryEvidence, CompactionStartData, CompactionStatus,
    CompactionTrigger, EstimateBasis, ModelIdentity, SummaryFailureClass,
    bounded_compaction_reason,
};
use crate::types::{CutOffError, StreamRecord};

use crate::clients::agent::invocation::TurnMode;
use crate::clients::agent::{Agent, record_turn_usage};

/// Maximum repeated hard-line checkpoints one pre-request check may commit.
const MAX_HARD_ROUNDS: u32 = 4;

/// Fraction of the soft line the projection must grow by after a non-committed
/// optional attempt before another optional attempt is eligible.
const RETRY_GROWTH_DIVISOR: u64 = 10;

/// The source anchors of the task's latest invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TaskAnchors {
    pub(super) current_user_raw: usize,
    pub(super) invocation_start: usize,
}

impl TaskAnchors {
    pub(super) const fn new(current_user_raw: usize, invocation_start: usize) -> Self {
        Self {
            current_user_raw,
            invocation_start,
        }
    }
}

/// Cross-task retry suppression and the next-task optional retry latch.
#[derive(Debug, Default)]
pub(super) struct CompactionRetryState {
    pending_after_task_retry: bool,
    suppressed_retry_at: Option<u64>,
}

impl CompactionRetryState {
    const fn apply_evidence(
        &mut self,
        evidence: CompactionRecoveryEvidence,
        soft_tokens: Option<u64>,
    ) {
        self.pending_after_task_retry = evidence.pending_optional_retry;
        self.suppressed_retry_at = match (evidence.last_failed_before_tokens, soft_tokens) {
            (Some(before), Some(soft)) => Some(retry_at_tokens(before, soft)),
            _ => None,
        };
    }

    fn suppress_after(&mut self, before_tokens: u64, soft_tokens: Option<u64>) {
        self.suppressed_retry_at = soft_tokens.map(|soft| retry_at_tokens(before_tokens, soft));
    }

    const fn clear_on_commit(&mut self) {
        self.pending_after_task_retry = false;
        self.suppressed_retry_at = None;
    }

    const fn is_suppressed(&self, before_tokens: u64) -> bool {
        match self.suppressed_retry_at {
            Some(retry_at) => before_tokens < retry_at,
            None => false,
        }
    }
}

const fn retry_at_tokens(before_tokens: u64, soft_tokens: u64) -> u64 {
    let growth = soft_tokens / RETRY_GROWTH_DIVISOR;
    before_tokens.saturating_add(if growth == 0 { 1 } else { growth })
}

/// Per-invocation source anchors and the first-request latch.
///
/// Reset by every [`Agent::send`]. The first logical request of an invocation
/// checks for a persisted optional-retry latch; later tool-loop requests only
/// enforce the hard line.
#[derive(Debug)]
pub(super) struct InvocationCompactionState {
    anchors: TaskAnchors,
    task_id: String,
    first_request: bool,
}

impl InvocationCompactionState {
    pub(super) const fn new(
        current_user_raw: usize,
        invocation_start: usize,
        task_id: String,
    ) -> Self {
        Self {
            anchors: TaskAnchors::new(current_user_raw, invocation_start),
            task_id,
            first_request: true,
        }
    }

    const fn for_task_end(anchors: TaskAnchors, task_id: String) -> Self {
        Self {
            anchors,
            task_id,
            first_request: false,
        }
    }
}

/// How one threshold attempt was scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptKind {
    Hard,
    PreRequestRetry,
    TaskEnd,
    Overflow,
}

/// Typed result of one compaction attempt.
#[derive(Debug, Clone)]
enum AttemptOutcome {
    Committed,
    NotCommitted {
        status: CompactionStatus,
        reason: String,
    },
    Cancelled,
}

/// Metadata shared by one compaction attempt's lifecycle records.
///
/// A skipped run has only pre-attempt timing. A prepared run is wrapped by
/// [`PreparedCompactionRun`] and becomes a [`StartedCompactionRun`] only after
/// the start record is written, so a prepared attempt cannot emit an end
/// record without one. A skipped attempt emits only its end record.
#[derive(Debug)]
struct CompactionRun {
    session_id: Uuid,
    task_id: Uuid,
    checkpoint_id: String,
    trigger: CompactionTrigger,
    before_tokens: u64,
    basis: EstimateBasis,
    after_tokens: Option<u64>,
    retired_count: Option<usize>,
    retained_count: Option<usize>,
}

impl CompactionRun {
    fn skipped(
        session_id: Uuid,
        task_id: Uuid,
        checkpoint_id: &str,
        trigger: CompactionTrigger,
        measure: PreparationMeasure,
    ) -> Self {
        Self {
            session_id,
            task_id,
            checkpoint_id: checkpoint_id.to_string(),
            trigger,
            before_tokens: measure.before_tokens,
            basis: measure.basis,
            after_tokens: None,
            retired_count: None,
            retained_count: None,
        }
    }

    fn prepared(prepared: &PreparedCompaction) -> Self {
        let retired_count = prepared
            .retired_exchanges
            .iter()
            .map(Vec::len)
            .fold(0_usize, usize::saturating_add);
        Self {
            session_id: prepared.session_id,
            task_id: prepared.task_id,
            checkpoint_id: prepared.checkpoint_id.clone(),
            trigger: prepared.trigger,
            before_tokens: prepared.estimated_input.before_tokens,
            basis: prepared.estimated_input.basis,
            after_tokens: Some(prepared.estimated_input.after_tokens),
            retired_count: Some(retired_count),
            retained_count: Some(prepared.retained.len()),
        }
    }

    fn start_data(&self, context_window: Option<u32>) -> CompactionStartData {
        CompactionStartData {
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            checkpoint_id: self.checkpoint_id.clone(),
            timestamp: Timestamp::now(),
            trigger: self.trigger,
            estimated_before_tokens: self.before_tokens,
            context_window,
            summary_instruction_version: SUMMARY_INSTRUCTION_VERSION,
        }
    }

    fn end_data(
        &self,
        status: CompactionStatus,
        reason: Option<String>,
        failure_class: Option<SummaryFailureClass>,
    ) -> CompactionEndData {
        CompactionEndData {
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            checkpoint_id: self.checkpoint_id.clone(),
            timestamp: Timestamp::now(),
            trigger: self.trigger,
            status,
            estimated_before_tokens: Some(self.before_tokens),
            estimated_after_tokens: self.after_tokens,
            basis: Some(self.basis),
            retired_count: self.retired_count,
            retained_count: self.retained_count,
            reason,
            failure_class,
        }
    }
}

/// A prepared candidate that has not emitted its start record.
#[derive(Debug)]
struct PreparedCompactionRun {
    metadata: CompactionRun,
    prepared: Box<PreparedCompaction>,
}

impl PreparedCompactionRun {
    fn new(prepared: Box<PreparedCompaction>) -> Self {
        let metadata = CompactionRun::prepared(&prepared);
        Self { metadata, prepared }
    }

    const fn before_tokens(&self) -> u64 {
        self.metadata.before_tokens
    }

    fn start_data(&self, context_window: Option<u32>) -> CompactionStartData {
        self.metadata.start_data(context_window)
    }

    fn into_started(self) -> (StartedCompactionRun, Box<PreparedCompaction>) {
        (
            StartedCompactionRun {
                metadata: self.metadata,
            },
            self.prepared,
        )
    }
}

/// A compaction attempt whose start record is already queued to the writer.
#[derive(Debug)]
struct StartedCompactionRun {
    metadata: CompactionRun,
}

impl Agent {
    /// Restore durable scheduler retry evidence from a resumed session.
    pub(crate) fn apply_compaction_recovery(&mut self, evidence: CompactionRecoveryEvidence) {
        let soft_tokens = self
            .resolved_compaction_policy
            .and_then(|policy| policy.soft_tokens);
        self.compaction_retry.apply_evidence(evidence, soft_tokens);
    }

    /// Check the hard line and a pending optional retry before the next
    /// provider request.
    ///
    /// At or above the hard line this commits a checkpoint before sending,
    /// repeating when a commit leaves the projection at or above the hard
    /// line, and stops safely with a recoverable error when compaction cannot
    /// commit. Below the hard line, the first logical request of a task
    /// retries a previously failed optional task-end summarization once before
    /// sending; that retry is nonfatal while the request remains under hard.
    ///
    /// # Errors
    ///
    /// Returns a terminal writer cause, a preparation error, a checkpoint
    /// persistence error, or an actionable hard-limit error.
    pub(super) async fn maybe_compact_before_request(
        &mut self,
        turn_mode: TurnMode,
        invocation: &mut InvocationCompactionState,
    ) -> anyhow::Result<()> {
        if !self.automatic_compaction_ready()? {
            invocation.first_request = false;
            return Ok(());
        }
        let first_call = invocation.first_request;
        invocation.first_request = false;
        let mut hard_rounds = 0_u32;
        loop {
            let measure = self.measure_for_request(
                turn_mode,
                invocation,
                CompactionTrigger::Threshold,
                None,
            )?;
            let Some(hard_tokens) = measure.hard_tokens else {
                return Ok(());
            };
            if measure.before_tokens < hard_tokens {
                if first_call {
                    self.retry_pending_optional_before_request(turn_mode, invocation, measure)
                        .await?;
                }
                return Ok(());
            }
            if hard_rounds >= MAX_HARD_ROUNDS {
                return Err(hard_limit_error(
                    self.session_id,
                    measure.before_tokens,
                    hard_tokens,
                    self.context_window(),
                    "repeated hard-line checkpoints did not reduce the projected request below the \
                     hard limit",
                    invocation,
                ));
            }
            hard_rounds = hard_rounds.saturating_add(1);
            self.enforce_hard_round(turn_mode, invocation, measure.before_tokens, hard_tokens)
                .await?;
        }
    }

    async fn enforce_hard_round(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        before_tokens: u64,
        hard_tokens: u64,
    ) -> anyhow::Result<()> {
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                Some(hard_tokens),
                CompactionTrigger::Threshold,
                AttemptKind::Hard,
                checkpoint_id,
                None,
            )
            .await?;
        match outcome {
            AttemptOutcome::Committed => Ok(()),
            AttemptOutcome::NotCommitted { status, reason } => Err(hard_limit_error(
                self.session_id,
                before_tokens,
                hard_tokens,
                self.context_window(),
                &format!("{reason} (status {})", status.as_str()),
                invocation,
            )),
            AttemptOutcome::Cancelled => Err(hard_limit_error(
                self.session_id,
                before_tokens,
                hard_tokens,
                self.context_window(),
                "compaction was cancelled before commit",
                invocation,
            )),
        }
    }

    async fn retry_pending_optional_before_request(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        measure: PreparationMeasure,
    ) -> anyhow::Result<()> {
        if !self.compaction_retry.pending_after_task_retry {
            return Ok(());
        }
        self.compaction_retry.pending_after_task_retry = false;
        let Some(soft_tokens) = measure.soft_tokens else {
            return Ok(());
        };
        if measure.before_tokens < soft_tokens {
            return Ok(());
        }
        let checkpoint_id = Uuid::new_v4().to_string();
        let _outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                Some(soft_tokens),
                CompactionTrigger::Threshold,
                AttemptKind::PreRequestRetry,
                checkpoint_id,
                None,
            )
            .await?;
        Ok(())
    }

    /// Run optional compaction after a successful task's final answer and
    /// permitted `Stop` follow-up, before `task_complete`.
    ///
    /// The call is a no-op when compaction is disabled, the policy is absent,
    /// the projection is below the soft line, or a prior failure is still
    /// suppressed. Cancellation can win only during summary generation before
    /// the durable checkpoint append; once the append begins, validation,
    /// activation, and the committed end record complete synchronously. A
    /// failed or cancelled attempt keeps the task successful; writer and
    /// stream failures propagate.
    ///
    /// # Errors
    ///
    /// Returns a terminal writer or output-stream error.
    pub(crate) async fn compact_after_task(
        &mut self,
        mut cancel: CompactionCancellationWatcher,
    ) -> anyhow::Result<()> {
        if !self.automatic_compaction_ready()? {
            return Ok(());
        }
        let Some(anchors) = self.compaction_anchors else {
            return Ok(());
        };
        if cancel.is_cancelled() {
            return Ok(());
        }
        let invocation = InvocationCompactionState::for_task_end(anchors, self.task_id.to_string());
        let measure = self.measure_for_request(
            TurnMode::Normal,
            &invocation,
            CompactionTrigger::Threshold,
            None,
        )?;
        let Some(soft_tokens) = measure.soft_tokens else {
            return Ok(());
        };
        if measure.before_tokens < soft_tokens
            || self.compaction_retry.is_suppressed(measure.before_tokens)
        {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                TurnMode::Normal,
                &invocation,
                Some(soft_tokens),
                CompactionTrigger::Threshold,
                AttemptKind::TaskEnd,
                checkpoint_id,
                Some(&mut cancel),
            )
            .await?;
        if matches!(outcome, AttemptOutcome::Committed) {
            self.refresh_request_capture();
        }
        Ok(())
    }

    /// Prepare, summarize, and commit one overflow-triggered checkpoint.
    ///
    /// Returns whether a checkpoint was committed. A missing or disabled
    /// policy, an unknown context window, a no-fit selection, cancellation, or
    /// a failed summary returns `false`; the caller then ends the invocation
    /// with the neutral context-pressure error instead of retrying the same
    /// request.
    pub(super) async fn compact_after_pressure(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
    ) -> anyhow::Result<bool> {
        if !self.automatic_compaction_ready()? || self.context_window().is_none() {
            return Ok(false);
        }
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                None,
                CompactionTrigger::Overflow,
                AttemptKind::Overflow,
                checkpoint_id,
                None,
            )
            .await?;
        Ok(matches!(outcome, AttemptOutcome::Committed))
    }

    fn automatic_compaction_ready(&self) -> anyhow::Result<bool> {
        if self.compaction_policy.is_none() {
            return Ok(false);
        }
        self.ensure_healthy()?;
        Ok(self
            .resolved_compaction_policy
            .is_some_and(|resolved| resolved.enabled))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the attempt carries its source, schedule, trigger, and optional cancellation"
    )]
    async fn attempt_threshold(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        threshold_tokens: Option<u64>,
        trigger: CompactionTrigger,
        kind: AttemptKind,
        checkpoint_id: String,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> anyhow::Result<AttemptOutcome> {
        if cancel
            .as_deref()
            .is_some_and(CompactionCancellationWatcher::is_cancelled)
        {
            return Ok(AttemptOutcome::Cancelled);
        }
        let recovery = matches!(kind, AttemptKind::Hard | AttemptKind::Overflow);
        let preparation = self.prepare_for_request(
            turn_mode,
            invocation,
            checkpoint_id.clone(),
            trigger,
            threshold_tokens,
            recovery,
        )?;
        let measure = preparation.measure;
        let soft_tokens = self
            .resolved_compaction_policy
            .and_then(|policy| policy.soft_tokens)
            .or(measure.soft_tokens);
        match preparation.outcome {
            PrepareOutcome::NoOp { reason } => {
                if !measure.trigger_reached {
                    return Ok(AttemptOutcome::NotCommitted {
                        status: CompactionStatus::NoOp,
                        reason,
                    });
                }
                self.record_compaction_skip(
                    &checkpoint_id,
                    kind,
                    trigger,
                    CompactionStatus::NoOp,
                    measure,
                    &reason,
                    soft_tokens,
                )?;
                Ok(AttemptOutcome::NotCommitted {
                    status: CompactionStatus::NoOp,
                    reason,
                })
            },
            PrepareOutcome::NoFit { reason } => {
                self.record_compaction_skip(
                    &checkpoint_id,
                    kind,
                    trigger,
                    CompactionStatus::NoFit,
                    measure,
                    &reason,
                    soft_tokens,
                )?;
                Ok(AttemptOutcome::NotCommitted {
                    status: CompactionStatus::NoFit,
                    reason,
                })
            },
            PrepareOutcome::Prepared(prepared) => {
                if cancel
                    .as_deref()
                    .is_some_and(CompactionCancellationWatcher::is_cancelled)
                {
                    return Ok(AttemptOutcome::Cancelled);
                }
                self.commit_prepared(
                    PreparedCompactionRun::new(prepared),
                    kind,
                    soft_tokens,
                    cancel,
                )
                .await
            },
        }
    }

    /// Build the exact preparation source for the coming request.
    fn preparation_source(
        &self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
    ) -> anyhow::Result<PreparationSource> {
        self.conversation.preparation_source(
            invocation.anchors.current_user_raw,
            invocation.anchors.invocation_start,
            &invocation.task_id,
            self.tool_projection_available(turn_mode),
        )
    }

    fn prepare_for_request(
        &self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        checkpoint_id: String,
        trigger: CompactionTrigger,
        threshold_tokens: Option<u64>,
        recovery: bool,
    ) -> anyhow::Result<Preparation> {
        let source = self.preparation_source(turn_mode, invocation)?;
        let mut input = self.preparation_input(
            &source,
            turn_mode,
            invocation,
            checkpoint_id,
            trigger,
            threshold_tokens,
        )?;
        input.recovery = recovery;
        compaction::prepare(input)
    }

    fn measure_for_request(
        &self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        trigger: CompactionTrigger,
        threshold_tokens: Option<u64>,
    ) -> anyhow::Result<PreparationMeasure> {
        let source = self.preparation_source(turn_mode, invocation)?;
        let input = self.preparation_input(
            &source,
            turn_mode,
            invocation,
            String::new(),
            trigger,
            threshold_tokens,
        )?;
        compaction::measure(&input)
    }

    fn preparation_input<'a>(
        &'a self,
        source: &'a PreparationSource,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        checkpoint_id: String,
        trigger: CompactionTrigger,
        threshold_tokens: Option<u64>,
    ) -> anyhow::Result<PreparationInput<'a>> {
        let Some(policy) = self.compaction_policy else {
            anyhow::bail!("automatic compaction requires a configured policy");
        };
        Ok(PreparationInput {
            source: &source.records,
            prompt_prefix_len: source.prompt_prefix_len,
            current_user_input: source.current_user_input,
            invocation_pins: &source.invocation_pins,
            image_consumption: &source.image_consumption,
            current_task_id: invocation.task_id.clone(),
            fixed: self.fixed_request_surface(turn_mode),
            surface: self.request_surface(turn_mode),
            context_window: self.context_window(),
            measured: self.last_measurement().cloned(),
            supports_images: self.config.model_config.supports_images,
            image_policy: &self.image_policy,
            projections: &source.projections,
            checkpoint_id,
            session_id: self.session_id,
            task_id: self.task_id,
            model: self.model_identity(),
            trigger,
            threshold_tokens,
            recovery: false,
            policy,
        })
    }

    /// The fixed token surface the coming request will carry.
    fn fixed_request_surface(&self, turn_mode: TurnMode) -> FixedRequest<'_> {
        let tool_schemas = if turn_mode.tools_disabled() {
            &[]
        } else {
            self.tools.definitions()
        };
        let native_constraint_attached = turn_mode.tools_disabled()
            && self.native_constraint.is_enabled()
            && self.output_schema.is_some();
        let output_schema = if native_constraint_attached {
            self.output_schema.as_deref().map(|schema| &schema.raw)
        } else {
            None
        };
        FixedRequest {
            tool_schemas,
            output_schema,
        }
    }

    fn model_identity(&self) -> ModelIdentity {
        ModelIdentity {
            model: self.config.model_config.model.clone(),
            model_config: self.model_config_name.clone(),
            reasoning_effort: self
                .config
                .model_config
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
        }
    }

    /// Record a no-op or no-fit lifecycle end, update retry suppression, and
    /// return the schedule's typed non-committed outcome.
    #[expect(
        clippy::too_many_arguments,
        reason = "a skip threads the checkpoint identity, attempt kind, trigger, status, estimate, and retry line"
    )]
    fn record_compaction_skip(
        &mut self,
        checkpoint_id: &str,
        kind: AttemptKind,
        trigger: CompactionTrigger,
        status: CompactionStatus,
        measure: PreparationMeasure,
        reason: &str,
        soft_tokens: Option<u64>,
    ) -> anyhow::Result<()> {
        let run = CompactionRun::skipped(
            self.session_id,
            self.task_id,
            checkpoint_id,
            trigger,
            measure,
        );
        self.update_retry_state(kind, status, run.before_tokens, soft_tokens);
        let reason = bounded_compaction_reason(reason);
        self.stream_record(StreamRecord::CompactionEnd(run.end_data(
            status,
            Some(reason.clone()),
            None,
        )))?;
        self.report_progress(&format!("Context compaction skipped: {reason}"));
        Ok(())
    }

    fn update_retry_state(
        &mut self,
        kind: AttemptKind,
        status: CompactionStatus,
        before_tokens: u64,
        soft_tokens: Option<u64>,
    ) {
        match kind {
            AttemptKind::Hard | AttemptKind::Overflow => {},
            AttemptKind::PreRequestRetry => {
                self.compaction_retry.pending_after_task_retry = false;
                self.compaction_retry
                    .suppress_after(before_tokens, soft_tokens);
            },
            AttemptKind::TaskEnd => {
                self.compaction_retry.pending_after_task_retry = status == CompactionStatus::Failed;
                self.compaction_retry
                    .suppress_after(before_tokens, soft_tokens);
            },
        }
    }

    fn start_prepared(
        &mut self,
        run: PreparedCompactionRun,
    ) -> anyhow::Result<(StartedCompactionRun, Box<PreparedCompaction>)> {
        let before_tokens = run.before_tokens();
        self.stream_record(StreamRecord::CompactionStart(
            run.start_data(self.context_window()),
        ))?;
        self.report_progress(&format!(
            "Compacting context: approximately {before_tokens} input tokens"
        ));
        Ok(run.into_started())
    }

    /// Summarize a started candidate, persist it, activate it in memory, and
    /// emit the committed end record.
    ///
    /// A summary or validation failure emits exactly one failed end record; a
    /// commit emits the checkpoint, activates it, and only then emits the
    /// committed end record. Cancellation during summary drops the in-flight
    /// summary before any durable append and leaves the start without a
    /// terminal record; after the summary returns, commit is synchronous.
    async fn commit_prepared(
        &mut self,
        run: PreparedCompactionRun,
        kind: AttemptKind,
        soft_tokens: Option<u64>,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> anyhow::Result<AttemptOutcome> {
        let (started, prepared) = self.start_prepared(run)?;
        let Some(summary_result) = self.summarize_with_cancellation(*prepared, cancel).await else {
            tracing::info!(
                target: "cake",
                "Context compaction cancelled before commit"
            );
            return Ok(AttemptOutcome::Cancelled);
        };
        let checkpoint = match summary_result {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                return self.summary_failure_outcome(&started, kind, soft_tokens, &error);
            },
        };
        if let Err(error) = checkpoint.validate_structure() {
            return self.validation_failure_outcome(&started, kind, soft_tokens, &error);
        }

        let (recorded, stream_result) = self
            .observer
            .stream_record_with_status(StreamRecord::Compaction(checkpoint.clone()));
        if let Err(error) = stream_result {
            if recorded {
                self.finish_committed_checkpoint(&started, checkpoint)?;
            }
            return Err(error);
        }
        self.finish_committed_checkpoint(&started, checkpoint)?;
        Ok(AttemptOutcome::Committed)
    }

    fn summary_failure_outcome(
        &mut self,
        started: &StartedCompactionRun,
        kind: AttemptKind,
        soft_tokens: Option<u64>,
        error: &SummaryFailure,
    ) -> anyhow::Result<AttemptOutcome> {
        tracing::warn!(target: "cake", %error, "Context compaction summary failed");
        let reason = "summary generation failed";
        self.record_prepared_failure(started, kind, reason, Some(error.class()), soft_tokens)?;
        Ok(AttemptOutcome::NotCommitted {
            status: CompactionStatus::Failed,
            reason: format!("{reason} ({:?})", error.class()),
        })
    }

    fn validation_failure_outcome(
        &mut self,
        started: &StartedCompactionRun,
        kind: AttemptKind,
        soft_tokens: Option<u64>,
        error: &anyhow::Error,
    ) -> anyhow::Result<AttemptOutcome> {
        tracing::warn!(
            target: "cake",
            %error,
            "Context compaction candidate failed structural validation"
        );
        let reason = "candidate validation failed";
        self.record_prepared_failure(started, kind, reason, None, soft_tokens)?;
        Ok(AttemptOutcome::NotCommitted {
            status: CompactionStatus::Failed,
            reason: reason.to_string(),
        })
    }

    fn finish_committed_checkpoint(
        &mut self,
        started: &StartedCompactionRun,
        checkpoint: crate::types::CompactionData,
    ) -> anyhow::Result<()> {
        self.activate_checkpoint(checkpoint)?;
        self.compaction_retry.clear_on_commit();
        let after_tokens = started
            .metadata
            .after_tokens
            .unwrap_or(started.metadata.before_tokens);
        let end = StreamRecord::CompactionEnd(started.metadata.end_data(
            CompactionStatus::Committed,
            None,
            None,
        ));
        if let Err(error) = self.stream_record(end) {
            self.ensure_healthy()?;
            return Err(error);
        }
        self.report_progress(&format!(
            "Context compacted: approximately {} -> {after_tokens} tokens",
            started.metadata.before_tokens
        ));
        Ok(())
    }

    async fn summarize_with_cancellation(
        &mut self,
        prepared: PreparedCompaction,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> Option<Result<crate::types::CompactionData, SummaryFailure>> {
        match cancel {
            Some(watcher) => tokio::select! {
                biased;
                () = watcher.cancelled() => None,
                result = self.summarize_prepared(prepared) => Some(result),
            },
            None => Some(self.summarize_prepared(prepared).await),
        }
    }

    async fn summarize_prepared(
        &mut self,
        prepared: PreparedCompaction,
    ) -> Result<crate::types::CompactionData, SummaryFailure> {
        let health = self.health_callback();
        let telemetry_sink = self.runner_telemetry_sink();
        let mut telemetry = move |event| {
            if let Some(sink) = &telemetry_sink {
                sink.record(event);
            }
        };
        let session_id = self.session_id;
        let task_id = self.task_id;
        let context_window = self.context_window();
        let config = &self.config;
        let summarizer = self.compaction_summarizer_config.as_deref();
        let mut settle = |settlement| {
            record_turn_usage(
                &mut self.observer,
                &mut self.total_usage,
                &mut self.last_usage,
                context_window,
                settlement,
            );
        };
        let mut caller = AgentSummaryCaller::new(
            config,
            summarizer,
            session_id,
            task_id,
            health,
            &mut telemetry,
            &mut settle,
        )
        .map_err(|error| SummaryFailure::new(SummaryFailureClass::Unsupported, error))?;
        let timeout = self
            .resolved_compaction_policy
            .map_or(DEFAULT_SUMMARY_TIMEOUT, |policy| policy.summary_timeout);
        compaction::summarize(prepared, &mut caller, timeout).await
    }

    /// Emit a failed end record, which is best-effort only when the writer is
    /// still healthy; a terminal write returns the writer's preserved cause.
    fn record_prepared_failure(
        &mut self,
        run: &StartedCompactionRun,
        kind: AttemptKind,
        reason: &str,
        failure_class: Option<SummaryFailureClass>,
        soft_tokens: Option<u64>,
    ) -> anyhow::Result<()> {
        self.update_retry_state(
            kind,
            CompactionStatus::Failed,
            run.metadata.before_tokens,
            soft_tokens,
        );
        let end = StreamRecord::CompactionEnd(run.metadata.end_data(
            CompactionStatus::Failed,
            Some(reason.to_string()),
            failure_class,
        ));
        if let Err(error) = self.stream_record(end) {
            self.ensure_healthy()?;
            return Err(error);
        }
        self.report_progress(&format!("Context compaction failed: {reason}"));
        Ok(())
    }
}

fn hard_limit_error(
    session_id: Uuid,
    estimated_before_tokens: u64,
    hard_tokens: u64,
    context_window: Option<u32>,
    reason: &str,
    invocation: &InvocationCompactionState,
) -> anyhow::Error {
    let window = context_window.map_or_else(
        || "unknown".to_string(),
        |window| format!("{window} tokens"),
    );
    let detail = format!(
        "Context compaction could not commit at the hard limit ({hard_tokens} tokens) before \
         sending a provider request. Estimated input: {estimated_before_tokens} tokens; context \
         window: {window}. {reason}. No provider request was sent and raw history was preserved. \
         Resume rechecks the hard limit before sending; raise the hard limit or the model's \
         `context_window`, or start a new session. Task: {}. Session: {session_id}.",
        invocation.task_id
    );
    CutOffError::new(detail).into()
}
