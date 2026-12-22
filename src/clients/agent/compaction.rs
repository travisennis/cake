//! Adaptive compaction scheduling and bounded pressure recovery.
//!
//! Persisted CLI and serve runs share one scheduler. The soft line gates
//! optional task-end compaction after the final answer and permitted `Stop`
//! follow-up, before `task_complete`. The mid-task line attempts best-effort
//! compaction before a provider request while the projection is below the
//! derived safety limit; a recoverable failure keeps full history and lets
//! that request continue. Best-effort mid-task and next-task optional retry
//! summary attempts use a shorter total budget and never immediately repeat a
//! timed-out request; mandatory safety and provider-pressure attempts keep the
//! full budget and one bounded timeout retry. At or above the safety limit Cake
//! must commit a checkpoint before sending and stops safely when no safe fit
//! exists. A classified provider pressure verdict still gets one bounded
//! `overflow` checkpoint and retry. Non-committed attempts suppress retries
//! until meaningful projection growth or task completion without dropping
//! history; consecutive transient timeout or provider failures increase the
//! required growth up to a cap, while non-transient outcomes reset it.

use std::time::{Duration, Instant};

use crate::types::Timestamp;
use uuid::Uuid;

use crate::clients::agent_state::PreparationSource;
use crate::clients::backend::ToolChoice;
use crate::clients::compaction::{
    self, AgentSummaryCaller, CompactionCancellationWatcher, ContinuationBase,
    DEFAULT_SUMMARY_TIMEOUT, FixedRequest, MAX_SAFETY_ROUNDS, Preparation, PreparationInput,
    PreparationMeasure, PrepareOutcome, PreparedCompaction, ProjectedMeasureInput,
    SUMMARY_INSTRUCTION_VERSION, SummaryBudget, SummaryFailure, SummaryStrategy,
    SummaryStrategyTrace, retry_suppression_threshold, summary_request_config,
};
use crate::clients::retry::RequestOverrides;
use crate::config::settings::{
    CompactionStrategy, SAFETY_HEADROOM_PERCENT, SEPARATE_SUMMARIZER_CONTINUATION_REASON,
    StaticStrategyResolution,
};
use crate::types::compaction::{
    CompactionCause, CompactionEndData, CompactionRecoveryEvidence, CompactionStartData,
    CompactionStatus, EffectiveCompactionStrategy, EstimateBasis, ModelIdentity,
    SummaryFailureClass, SummaryInstructionProvenance, bounded_compaction_reason,
};
use crate::types::{CutOffError, StreamRecord};

use crate::clients::agent::invocation::TurnMode;
use crate::clients::agent::{Agent, record_turn_usage};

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

/// The before estimate reused by triggered preparation.
#[derive(Debug, Clone, Copy)]
struct BeforeEstimate {
    before_tokens: u64,
    basis: EstimateBasis,
}

impl BeforeEstimate {
    const fn from_measure(measure: PreparationMeasure) -> Self {
        Self {
            before_tokens: measure.before_tokens,
            basis: measure.basis,
        }
    }
}

/// Cross-task retry suppression and the next-task optional retry latch.
#[derive(Debug, Default)]
pub(super) struct CompactionRetryState {
    pending_after_task_retry: bool,
    optional: RetryLineState,
    mid_task: RetryLineState,
}

#[derive(Debug, Default, Clone, Copy)]
struct RetryLineState {
    suppressed_at: Option<u64>,
    transient_failures: u32,
}

impl RetryLineState {
    const fn from_evidence(
        before_tokens: Option<u64>,
        transient_failures: u32,
        line_tokens: Option<u64>,
    ) -> Self {
        let suppressed_at = match (before_tokens, line_tokens) {
            (Some(before), Some(line)) => Some(retry_suppression_threshold(
                before,
                line,
                transient_failures,
            )),
            _ => None,
        };
        Self {
            suppressed_at,
            transient_failures,
        }
    }

    const fn is_suppressed(&self, before_tokens: u64) -> bool {
        match self.suppressed_at {
            Some(retry_at) => before_tokens < retry_at,
            None => false,
        }
    }

    fn record_non_commit(&mut self, before_tokens: u64, line_tokens: Option<u64>, transient: bool) {
        self.transient_failures = if transient {
            self.transient_failures.saturating_add(1)
        } else {
            0
        };
        self.suppressed_at = line_tokens
            .map(|line| retry_suppression_threshold(before_tokens, line, self.transient_failures));
    }

    const fn clear(&mut self) {
        self.suppressed_at = None;
        self.transient_failures = 0;
    }
}

impl CompactionRetryState {
    const fn apply_evidence(
        &mut self,
        evidence: CompactionRecoveryEvidence,
        soft_tokens: Option<u64>,
        mid_task_tokens: Option<u64>,
    ) {
        self.pending_after_task_retry = evidence.pending_optional_retry;
        self.optional = RetryLineState::from_evidence(
            evidence.last_optional_failed_before_tokens,
            evidence.optional_transient_failures,
            soft_tokens,
        );
        self.mid_task = RetryLineState::from_evidence(
            evidence.last_mid_task_failed_before_tokens,
            evidence.mid_task_transient_failures,
            mid_task_tokens,
        );
    }

    pub(super) const fn clear_mid_task_on_completion(&mut self) {
        self.mid_task.clear();
    }

    const fn clear_on_commit(&mut self) {
        self.pending_after_task_retry = false;
        self.optional.clear();
        self.mid_task.clear();
    }

    const fn is_optional_suppressed(&self, before_tokens: u64) -> bool {
        self.optional.is_suppressed(before_tokens)
    }

    const fn is_mid_task_suppressed(&self, before_tokens: u64) -> bool {
        self.mid_task.is_suppressed(before_tokens)
    }

    fn record_non_commit(
        &mut self,
        cause: CompactionCause,
        status: CompactionStatus,
        failure_class: Option<SummaryFailureClass>,
        before_tokens: u64,
        soft_tokens: Option<u64>,
        mid_task_tokens: Option<u64>,
    ) {
        if cause.failure_blocks_sending() {
            return;
        }
        if cause.arms_next_task_retry() {
            self.pending_after_task_retry = status == CompactionStatus::Failed;
        }
        if cause.clears_next_task_retry() {
            self.pending_after_task_retry = false;
        }
        let transient = status == CompactionStatus::Failed
            && failure_class.is_some_and(SummaryFailureClass::is_transient);
        if cause.suppresses_optional_retry() {
            self.optional
                .record_non_commit(before_tokens, soft_tokens, transient);
        }
        if cause.suppresses_mid_task_retry() {
            self.mid_task
                .record_non_commit(before_tokens, mid_task_tokens, transient);
        }
    }
}

/// Per-invocation source anchors and the first-request latch.
///
/// Reset by every [`Agent::send`]. The first logical request of an invocation
/// checks for a persisted optional-retry latch; every logical request checks
/// the safety limit and the mid-task best-effort line.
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
    cause: CompactionCause,
    before_tokens: u64,
    basis: EstimateBasis,
    after_tokens: Option<u64>,
    retired_count: Option<usize>,
    retained_count: Option<usize>,
    strategy: Option<EffectiveCompactionStrategy>,
    strategy_fallback: bool,
    summary_target_tokens: Option<u64>,
    estimated_summary_tokens: Option<u64>,
    attempt_started: Instant,
}

impl CompactionRun {
    fn skipped(
        session_id: Uuid,
        task_id: Uuid,
        checkpoint_id: &str,
        cause: CompactionCause,
        measure: PreparationMeasure,
        attempt_started: Instant,
    ) -> Self {
        Self {
            session_id,
            task_id,
            checkpoint_id: checkpoint_id.to_string(),
            cause,
            before_tokens: measure.before_tokens,
            basis: measure.basis,
            after_tokens: None,
            retired_count: None,
            retained_count: None,
            strategy: None,
            strategy_fallback: false,
            summary_target_tokens: None,
            estimated_summary_tokens: None,
            attempt_started,
        }
    }

    fn prepared(prepared: &PreparedCompaction, attempt_started: Instant) -> Self {
        let retired_count = prepared
            .retired_exchanges
            .iter()
            .map(Vec::len)
            .fold(0_usize, usize::saturating_add);
        Self {
            session_id: prepared.session_id,
            task_id: prepared.task_id,
            checkpoint_id: prepared.checkpoint_id.clone(),
            cause: prepared.cause,
            before_tokens: prepared.estimated_input.before_tokens,
            basis: prepared.estimated_input.basis,
            after_tokens: Some(prepared.estimated_input.after_tokens),
            retired_count: Some(retired_count),
            retained_count: Some(prepared.retained.len()),
            strategy: None,
            strategy_fallback: false,
            summary_target_tokens: Some(prepared.summary_tokens),
            estimated_summary_tokens: None,
            attempt_started,
        }
    }

    const fn set_strategy(&mut self, strategy: EffectiveCompactionStrategy, fallback: bool) {
        self.strategy = Some(strategy);
        self.strategy_fallback = fallback;
    }

    fn reduction_tokens(&self) -> Option<u64> {
        self.after_tokens
            .map(|after| self.before_tokens.saturating_sub(after))
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.attempt_started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn start_data(
        &self,
        context_window: Option<u32>,
        summary_instruction_provenance: Option<Box<SummaryInstructionProvenance>>,
    ) -> CompactionStartData {
        CompactionStartData {
            session_id: self.session_id.to_string(),
            task_id: self.task_id.to_string(),
            checkpoint_id: self.checkpoint_id.clone(),
            timestamp: Timestamp::now(),
            trigger: self.cause.trigger(),
            estimated_before_tokens: self.before_tokens,
            estimated_after_tokens: self.after_tokens,
            estimated_reduction_tokens: self.reduction_tokens(),
            context_window,
            cause: Some(self.cause),
            strategy: self.strategy,
            strategy_fallback: self.strategy_fallback,
            summary_target_tokens: self.summary_target_tokens,
            summary_instruction_version: SUMMARY_INSTRUCTION_VERSION,
            summary_instruction_provenance,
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
            trigger: self.cause.trigger(),
            status,
            estimated_before_tokens: Some(self.before_tokens),
            estimated_after_tokens: self.after_tokens,
            estimated_reduction_tokens: self.reduction_tokens(),
            basis: Some(self.basis),
            retired_count: self.retired_count,
            retained_count: self.retained_count,
            cause: Some(self.cause),
            strategy: self.strategy,
            strategy_fallback: self.strategy_fallback,
            summary_target_tokens: self.summary_target_tokens,
            estimated_summary_tokens: self.estimated_summary_tokens,
            elapsed_ms: Some(self.elapsed_ms()),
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
    fn new(prepared: Box<PreparedCompaction>, attempt_started: Instant) -> Self {
        let metadata = CompactionRun::prepared(&prepared, attempt_started);
        Self { metadata, prepared }
    }

    const fn before_tokens(&self) -> u64 {
        self.metadata.before_tokens
    }

    fn start_data(&self, context_window: Option<u32>) -> CompactionStartData {
        let summary_instruction_provenance = Some(Box::new(
            SummaryInstructionProvenance::from_base(self.prepared.summary_instructions.as_deref()),
        ));
        self.metadata
            .start_data(context_window, summary_instruction_provenance)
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

/// The resolved summary strategy and its initial effective trace.
struct ResolvedSummaryStrategy {
    strategy: SummaryStrategy,
    trace: SummaryStrategyTrace,
}

/// The result of one summary stage and the trace of the path it took.
struct SummarizeOutcome {
    result: Result<crate::types::CompactionData, SummaryFailure>,
    trace: Option<SummaryStrategyTrace>,
}

impl Agent {
    /// Restore durable scheduler retry evidence from a resumed session.
    pub(crate) const fn apply_compaction_recovery(&mut self, evidence: CompactionRecoveryEvidence) {
        let (soft_tokens, mid_task_tokens) = self.compaction_retry_limits();
        self.compaction_retry
            .apply_evidence(evidence, soft_tokens, mid_task_tokens);
    }

    const fn compaction_retry_limits(&self) -> (Option<u64>, Option<u64>) {
        match self.resolved_compaction_policy {
            Some(policy) => (policy.soft_tokens, policy.mid_task_tokens),
            None => (None, None),
        }
    }

    /// Check the safety limit, a pending optional retry, and the mid-task
    /// best-effort line before the next provider request.
    ///
    /// At or above the derived safety limit this commits a checkpoint before
    /// sending, repeating when a commit leaves the projection at or above the
    /// limit, and stops safely with a recoverable error when compaction cannot
    /// commit. The first logical request of a task consumes the pending
    /// optional-retry latch; below safety, it retries a previously failed
    /// optional task-end summarization once, and any logical request at or
    /// above the mid-task line attempts best-effort compaction. A recoverable
    /// mid-task failure keeps full history and lets the pending request
    /// continue automatically.
    ///
    /// # Errors
    ///
    /// Returns a terminal writer cause, a preparation error, a checkpoint
    /// persistence error, an actionable safety-limit error, or a cancellation
    /// error.
    pub(super) async fn maybe_compact_before_request(
        &mut self,
        turn_mode: TurnMode,
        invocation: &mut InvocationCompactionState,
    ) -> anyhow::Result<()> {
        let mut pending_optional_retry = if invocation.first_request {
            std::mem::take(&mut self.compaction_retry.pending_after_task_retry)
        } else {
            false
        };
        invocation.first_request = false;
        if !self.automatic_compaction_ready()? {
            return Ok(());
        }
        self.compact_before_request_loop(turn_mode, invocation, &mut pending_optional_retry)
            .await
    }

    async fn compact_before_request_loop(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        pending_optional_retry: &mut bool,
    ) -> anyhow::Result<()> {
        let mut safety_rounds = 0_u32;
        let mut mid_task_attempted = false;
        loop {
            let measure =
                self.measure_for_request(turn_mode, invocation, CompactionCause::Safety)?;
            if let Some(safety_tokens) = measure.safety_crossing() {
                safety_rounds = self
                    .run_safety_step(
                        turn_mode,
                        invocation,
                        BeforeEstimate::from_measure(measure),
                        safety_tokens,
                        safety_rounds,
                    )
                    .await?;
                *pending_optional_retry = false;
                continue;
            }
            if !self
                .try_best_effort_step(
                    turn_mode,
                    invocation,
                    measure,
                    pending_optional_retry,
                    &mut mid_task_attempted,
                )
                .await?
            {
                return Ok(());
            }
        }
    }

    async fn try_best_effort_step(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        measure: PreparationMeasure,
        pending_optional_retry: &mut bool,
        mid_task_attempted: &mut bool,
    ) -> anyhow::Result<bool> {
        if *pending_optional_retry {
            *pending_optional_retry = false;
            if let Some(committed) = self
                .retry_pending_optional_before_request(turn_mode, invocation, measure)
                .await?
            {
                return Ok(committed);
            }
        }
        if *mid_task_attempted {
            return Ok(false);
        }
        let committed = self
            .try_mid_task_round(turn_mode, invocation, measure)
            .await?;
        *mid_task_attempted = committed;
        Ok(committed)
    }

    async fn run_safety_step(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        before: BeforeEstimate,
        safety_tokens: u64,
        completed_rounds: u32,
    ) -> anyhow::Result<u32> {
        if completed_rounds >= MAX_SAFETY_ROUNDS {
            return Err(self.safety_limit_error(
                before.before_tokens,
                safety_tokens,
                "repeated safety-line checkpoints did not reduce the projected request below the safety limit",
                invocation,
            ));
        }
        self.enforce_safety_round(turn_mode, invocation, before, safety_tokens)
            .await?;
        Ok(completed_rounds.saturating_add(1))
    }

    async fn enforce_safety_round(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        before: BeforeEstimate,
        safety_tokens: u64,
    ) -> anyhow::Result<()> {
        let before_tokens = before.before_tokens;
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                CompactionCause::Safety,
                checkpoint_id,
                before,
                None,
            )
            .await?;
        match outcome {
            AttemptOutcome::Committed => Ok(()),
            AttemptOutcome::NotCommitted { status, reason } => Err(self.safety_limit_error(
                before_tokens,
                safety_tokens,
                &format!("{reason} (status {})", status.as_str()),
                invocation,
            )),
            AttemptOutcome::Cancelled => Err(self.safety_limit_error(
                before_tokens,
                safety_tokens,
                "compaction was cancelled before commit",
                invocation,
            )),
        }
    }

    async fn try_mid_task_round(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        measure: PreparationMeasure,
    ) -> anyhow::Result<bool> {
        let cause = CompactionCause::MidTask;
        let threshold_tokens = cause.threshold_tokens(
            measure.soft_tokens,
            measure.mid_task_tokens,
            measure.safety_tokens,
        );
        if !cause.trigger_reached(measure.before_tokens, threshold_tokens)
            || self
                .compaction_retry
                .is_mid_task_suppressed(measure.before_tokens)
        {
            return Ok(false);
        }
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                cause,
                checkpoint_id,
                BeforeEstimate::from_measure(measure),
                None,
            )
            .await?;
        match outcome {
            AttemptOutcome::Committed => Ok(true),
            AttemptOutcome::NotCommitted { .. } => Ok(false),
            AttemptOutcome::Cancelled => anyhow::bail!(
                "Context compaction was cancelled before commit. Task: {}. Session: {}.",
                invocation.task_id,
                self.session_id
            ),
        }
    }

    async fn retry_pending_optional_before_request(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        measure: PreparationMeasure,
    ) -> anyhow::Result<Option<bool>> {
        let cause = CompactionCause::PreRequestRetry;
        let threshold_tokens = cause.threshold_tokens(
            measure.soft_tokens,
            measure.mid_task_tokens,
            measure.safety_tokens,
        );
        if !cause.trigger_reached(measure.before_tokens, threshold_tokens) {
            return Ok(None);
        }
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                cause,
                checkpoint_id,
                BeforeEstimate::from_measure(measure),
                None,
            )
            .await?;
        Ok(Some(matches!(outcome, AttemptOutcome::Committed)))
    }

    /// Run optional compaction after a successful task's final answer and
    /// permitted `Stop` follow-up, before `task_complete`.
    ///
    /// The call is a no-op when compaction is disabled, the policy is absent,
    /// the projection is below the soft line, or a prior optional failure is
    /// still suppressed. Cancellation can win only during summary generation
    /// before the durable checkpoint append; once the append begins,
    /// validation, activation, and the committed end record complete
    /// synchronously. A failed or cancelled attempt keeps the task successful;
    /// writer and stream failures propagate.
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
        let measure =
            self.measure_for_request(TurnMode::Normal, &invocation, CompactionCause::TaskEnd)?;
        if !measure.trigger_reached
            || self
                .compaction_retry
                .is_optional_suppressed(measure.before_tokens)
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
                CompactionCause::TaskEnd,
                checkpoint_id,
                BeforeEstimate::from_measure(measure),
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
    /// request. A committed overflow checkpoint always lands at or below the
    /// mid-task-derived recovery target, below the safety limit.
    pub(super) async fn compact_after_pressure(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
    ) -> anyhow::Result<bool> {
        if !self.automatic_compaction_ready()? || self.context_window().is_none() {
            return Ok(false);
        }
        let measure = self.measure_for_request(turn_mode, invocation, CompactionCause::Overflow)?;
        let checkpoint_id = Uuid::new_v4().to_string();
        let outcome = self
            .attempt_threshold(
                turn_mode,
                invocation,
                CompactionCause::Overflow,
                checkpoint_id,
                BeforeEstimate::from_measure(measure),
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

    async fn attempt_threshold(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        cause: CompactionCause,
        checkpoint_id: String,
        before: BeforeEstimate,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> anyhow::Result<AttemptOutcome> {
        let attempt_started = Instant::now();
        if cancel
            .as_deref()
            .is_some_and(CompactionCancellationWatcher::is_cancelled)
        {
            return Ok(AttemptOutcome::Cancelled);
        }
        let preparation =
            self.prepare_for_request(turn_mode, invocation, checkpoint_id.clone(), cause, before)?;
        let measure = preparation.measure;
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
                    cause,
                    CompactionStatus::NoOp,
                    measure,
                    &reason,
                    attempt_started,
                )?;
                Ok(AttemptOutcome::NotCommitted {
                    status: CompactionStatus::NoOp,
                    reason,
                })
            },
            PrepareOutcome::NoFit { reason } => {
                self.record_compaction_skip(
                    &checkpoint_id,
                    cause,
                    CompactionStatus::NoFit,
                    measure,
                    &reason,
                    attempt_started,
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
                    PreparedCompactionRun::new(prepared, attempt_started),
                    cause,
                    turn_mode,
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
            self.summary_lookup.as_ref(),
        )
    }

    fn prepare_for_request(
        &self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        checkpoint_id: String,
        cause: CompactionCause,
        before: BeforeEstimate,
    ) -> anyhow::Result<Preparation> {
        let source = self.preparation_source(turn_mode, invocation)?;
        let input = self.preparation_input(&source, turn_mode, invocation, checkpoint_id, cause)?;
        compaction::prepare_with_before(input, before.before_tokens, before.basis)
    }

    fn measure_for_request(
        &mut self,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        cause: CompactionCause,
    ) -> anyhow::Result<PreparationMeasure> {
        let Some(policy) = self.compaction_policy else {
            anyhow::bail!("automatic compaction requires a configured policy");
        };
        let fixed_tokens = self.fixed_tokens_for_turn(turn_mode);
        let project_tool_outputs = self.tool_projection_available(turn_mode);
        let projection = self.conversation.measurement_source(
            invocation.anchors.current_user_raw,
            invocation.anchors.invocation_start,
            project_tool_outputs,
            self.summary_lookup.as_ref(),
        )?;
        let surface = self.request_surface(turn_mode);
        compaction::measure_projection(ProjectedMeasureInput {
            items: projection.items.as_ref(),
            prompt_prefix_len: projection.prompt_prefix_len,
            fixed_tokens,
            surface: &surface,
            context_window: self.context_window(),
            measured: self.last_measurement.as_ref(),
            supports_images: self.config.model_config.supports_images,
            image_policy: &self.image_policy,
            cause,
            policy,
            metadata_tokens_from: |start| projection.metadata_tokens_from(start),
        })
    }

    fn preparation_input<'a>(
        &'a self,
        source: &'a PreparationSource,
        turn_mode: TurnMode,
        invocation: &InvocationCompactionState,
        checkpoint_id: String,
        cause: CompactionCause,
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
            cause,
            policy,
            summary_instructions: self.compaction_summary_instructions.as_deref(),
            summary_lookup: self.summary_lookup.as_ref(),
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

    /// Record a no-op or no-fit lifecycle end and update retry suppression.
    fn record_compaction_skip(
        &mut self,
        checkpoint_id: &str,
        cause: CompactionCause,
        status: CompactionStatus,
        measure: PreparationMeasure,
        reason: &str,
        attempt_started: Instant,
    ) -> anyhow::Result<()> {
        let run = CompactionRun::skipped(
            self.session_id,
            self.task_id,
            checkpoint_id,
            cause,
            measure,
            attempt_started,
        );
        self.update_retry_state(cause, status, None, run.before_tokens);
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
        cause: CompactionCause,
        status: CompactionStatus,
        failure_class: Option<SummaryFailureClass>,
        before_tokens: u64,
    ) {
        let (soft_tokens, mid_task_tokens) = self.compaction_retry_limits();
        self.compaction_retry.record_non_commit(
            cause,
            status,
            failure_class,
            before_tokens,
            soft_tokens,
            mid_task_tokens,
        );
    }

    fn start_prepared(
        &mut self,
        mut run: PreparedCompactionRun,
        strategy: Option<EffectiveCompactionStrategy>,
        strategy_fallback: bool,
    ) -> anyhow::Result<(StartedCompactionRun, Box<PreparedCompaction>)> {
        if let Some(strategy) = strategy {
            run.metadata.set_strategy(strategy, strategy_fallback);
        }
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
        cause: CompactionCause,
        turn_mode: TurnMode,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> anyhow::Result<AttemptOutcome> {
        let resolution = self.resolve_summary_strategy(turn_mode);
        let (initial_strategy, initial_fallback) =
            resolution.as_ref().map_or((None, false), |resolved| {
                (Some(resolved.trace.strategy), resolved.trace.fallback)
            });
        let (mut started, prepared) =
            self.start_prepared(run, initial_strategy, initial_fallback)?;
        let Some(outcome) = self
            .summarize_with_cancellation(*prepared, turn_mode, cause, resolution, cancel)
            .await
        else {
            tracing::info!(
                target: "cake",
                "Context compaction cancelled before commit"
            );
            return Ok(AttemptOutcome::Cancelled);
        };
        if let Some(trace) = outcome.trace {
            started
                .metadata
                .set_strategy(trace.strategy, trace.fallback);
        }
        let checkpoint = match outcome.result {
            Ok(mut checkpoint) => {
                checkpoint.strategy = started.metadata.strategy;
                checkpoint.strategy_fallback = started.metadata.strategy_fallback;
                checkpoint.summary_target_tokens = started.metadata.summary_target_tokens;
                checkpoint
            },
            Err(error) => {
                return self.summary_failure_outcome(&mut started, cause, &error);
            },
        };
        if let Err(error) = checkpoint.validate_structure() {
            return self.validation_failure_outcome(&started, cause, &error);
        }
        started.metadata.after_tokens = Some(checkpoint.estimated_input.after_tokens);
        started.metadata.estimated_summary_tokens = checkpoint.estimated_summary_tokens;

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
        started: &mut StartedCompactionRun,
        cause: CompactionCause,
        error: &SummaryFailure,
    ) -> anyhow::Result<AttemptOutcome> {
        tracing::warn!(target: "cake", %error, "Context compaction summary failed");
        started.metadata.estimated_summary_tokens = error.estimated_visible_tokens();
        let reason = match error.class() {
            SummaryFailureClass::Unsupported
            | SummaryFailureClass::LimitExceeded
            | SummaryFailureClass::OverBudget => bounded_compaction_reason(&format!(
                "summary generation failed: {}",
                error.message()
            )),
            _ => "summary generation failed".to_string(),
        };
        self.record_prepared_failure(started, cause, &reason, Some(error.class()))?;
        Ok(AttemptOutcome::NotCommitted {
            status: CompactionStatus::Failed,
            reason: format!("{reason} ({:?})", error.class()),
        })
    }

    fn validation_failure_outcome(
        &mut self,
        started: &StartedCompactionRun,
        cause: CompactionCause,
        error: &anyhow::Error,
    ) -> anyhow::Result<AttemptOutcome> {
        tracing::warn!(
            target: "cake",
            %error,
            "Context compaction candidate failed structural validation"
        );
        let reason = "candidate validation failed";
        self.record_prepared_failure(started, cause, reason, None)?;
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
        turn_mode: TurnMode,
        cause: CompactionCause,
        resolution: Result<ResolvedSummaryStrategy, SummaryFailure>,
        cancel: Option<&mut CompactionCancellationWatcher>,
    ) -> Option<SummarizeOutcome> {
        match cancel {
            Some(watcher) => tokio::select! {
                biased;
                () = watcher.cancelled() => None,
                outcome = self.summarize_prepared(prepared, turn_mode, cause, resolution) => Some(outcome),
            },
            None => Some(
                self.summarize_prepared(prepared, turn_mode, cause, resolution)
                    .await,
            ),
        }
    }

    async fn summarize_prepared(
        &mut self,
        prepared: PreparedCompaction,
        turn_mode: TurnMode,
        cause: CompactionCause,
        resolution: Result<ResolvedSummaryStrategy, SummaryFailure>,
    ) -> SummarizeOutcome {
        let ResolvedSummaryStrategy {
            strategy,
            mut trace,
        } = match resolution {
            Ok(resolved) => resolved,
            Err(error) => {
                return SummarizeOutcome {
                    result: Err(error),
                    trace: None,
                };
            },
        };
        let result = self
            .summarize_resolved(prepared, turn_mode, cause, strategy, &mut trace)
            .await;
        SummarizeOutcome {
            result,
            trace: Some(trace),
        }
    }

    async fn summarize_resolved(
        &mut self,
        prepared: PreparedCompaction,
        turn_mode: TurnMode,
        cause: CompactionCause,
        strategy: SummaryStrategy,
        trace: &mut SummaryStrategyTrace,
    ) -> Result<crate::types::CompactionData, SummaryFailure> {
        let summarizer = self.compaction_summarizer_config.as_deref();
        let summary_config = summary_request_config(&self.config, summarizer)
            .map_err(|error| SummaryFailure::new(SummaryFailureClass::Unsupported, error))?;
        let continuation = match strategy {
            SummaryStrategy::Transcript => None,
            SummaryStrategy::Continuation { .. } => {
                Some(self.build_continuation_base(turn_mode, &summary_config)?)
            },
        };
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
        .map_err(|error| SummaryFailure::new(SummaryFailureClass::Unsupported, error))?
        .with_continuation(continuation);
        let timeout = self
            .resolved_compaction_policy
            .map_or(DEFAULT_SUMMARY_TIMEOUT, |policy| policy.summary_timeout);
        let budget = summary_budget(cause, timeout);
        compaction::summarize(prepared, strategy, &mut caller, budget, trace).await
    }

    fn resolve_summary_strategy(
        &self,
        turn_mode: TurnMode,
    ) -> Result<ResolvedSummaryStrategy, SummaryFailure> {
        let configured = self
            .resolved_compaction_policy
            .map_or(CompactionStrategy::Auto, |policy| policy.strategy);
        let incompatibility = self.continuation_incompatibility(turn_mode);
        match configured.resolve_static(incompatibility) {
            StaticStrategyResolution::Transcript { fallback } => Ok(ResolvedSummaryStrategy {
                strategy: SummaryStrategy::Transcript,
                trace: SummaryStrategyTrace::new(EffectiveCompactionStrategy::Transcript, fallback),
            }),
            StaticStrategyResolution::Continuation {
                fallback_to_transcript,
            } => Ok(ResolvedSummaryStrategy {
                strategy: SummaryStrategy::Continuation {
                    fallback_to_transcript,
                },
                trace: SummaryStrategyTrace::new(EffectiveCompactionStrategy::Continuation, false),
            }),
            StaticStrategyResolution::Unsupported(reason) => Err(SummaryFailure::new(
                SummaryFailureClass::Unsupported,
                reason,
            )),
        }
    }

    fn continuation_incompatibility(&self, turn_mode: TurnMode) -> Option<&'static str> {
        if self.compaction_summarizer_config.is_some() {
            return Some(SEPARATE_SUMMARIZER_CONTINUATION_REASON);
        }
        if self.native_constraint_attached(turn_mode) {
            return Some(
                "a native output-schema constraint is attached to this request; continuation cannot preserve that prefix while requesting summary prose. Set `[compaction] strategy = \"transcript\"` or retry without `--output-schema`",
            );
        }
        let has_tools = !turn_mode.tools_disabled() && !self.tools.definitions().is_empty();
        if has_tools && matches!(self.tool_choice, Some(ToolChoice::Required)) {
            return Some(
                "this run forces a tool call (`--tool-choice required`); continuation preserves compatible tool definitions without executing tools. Use automatic tool choice or set `[compaction] strategy = \"transcript\"`",
            );
        }
        None
    }

    fn build_continuation_base(
        &self,
        turn_mode: TurnMode,
        summary_config: &crate::config::model::ResolvedModelConfig,
    ) -> Result<ContinuationBase, SummaryFailure> {
        let overrides = RequestOverrides::new(
            summary_config.model_config.max_output_tokens,
            summary_config.model_config.reasoning_max_tokens,
        );
        let (body, history_items) = self
            .build_live_request_body(turn_mode, summary_config, &overrides)
            .map_err(|error| {
                SummaryFailure::new(
                    SummaryFailureClass::Unsupported,
                    format!("failed to build the continuation request prefix: {error}"),
                )
            })?;
        Ok(ContinuationBase {
            body,
            history_items: history_items.saturating_add(1),
        })
    }

    /// Emit a failed end record, which is best-effort only when the writer is
    /// still healthy; a terminal write returns the writer's preserved cause.
    fn record_prepared_failure(
        &mut self,
        run: &StartedCompactionRun,
        cause: CompactionCause,
        reason: &str,
        failure_class: Option<SummaryFailureClass>,
    ) -> anyhow::Result<()> {
        self.update_retry_state(
            cause,
            CompactionStatus::Failed,
            failure_class,
            run.metadata.before_tokens,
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

    fn safety_limit_error(
        &self,
        estimated_before_tokens: u64,
        safety_tokens: u64,
        reason: &str,
        invocation: &InvocationCompactionState,
    ) -> anyhow::Error {
        let window = self.context_window().map_or_else(
            || "unknown".to_string(),
            |window| format!("{window} tokens"),
        );
        let (soft_tokens, mid_task_tokens) = self.compaction_retry_limits();
        let soft =
            soft_tokens.map_or_else(|| "unset".to_string(), |tokens| format!("{tokens} tokens"));
        let mid_task = mid_task_tokens
            .map_or_else(|| "unset".to_string(), |tokens| format!("{tokens} tokens"));
        let detail = format!(
            "Context compaction could not commit at the derived safety limit ({safety_tokens} \
             tokens, with at least {SAFETY_HEADROOM_PERCENT}% of the context window reserved) \
             before sending a provider request. Estimated input: {estimated_before_tokens} tokens; \
             context window: {window}; effective soft line: {soft}; effective mid-task line: \
             {mid_task}. {reason}. No provider request was sent and raw history was preserved. \
             Resume rechecks the safety limit before sending; lower `soft_tokens` or \
             `mid_task_tokens` to compact earlier, raise the model's `context_window`, or start a \
             new session. Task: {}. Session: {}.",
            invocation.task_id, self.session_id
        );
        CutOffError::new(detail).into()
    }
}

/// Best-effort mid-task and next-task optional retry attempts get half the
/// configured summary deadline and never immediately repeat a timed-out
/// request while history can continue below the safety limit. Every other
/// attempt keeps the full deadline and its bounded timeout retry.
fn summary_budget(cause: CompactionCause, timeout: Duration) -> SummaryBudget {
    if matches!(
        cause,
        CompactionCause::MidTask | CompactionCause::PreRequestRetry
    ) {
        SummaryBudget::best_effort(timeout)
    } else {
        SummaryBudget::full(timeout)
    }
}
