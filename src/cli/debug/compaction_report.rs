//! `cake debug compaction`: read-only compaction configuration and session
//! diagnostics.
//!
//! The report explains the effective compaction policy and every scheduling
//! point, and optionally correlates the compaction lifecycle records and
//! observed usage of one stored session. It never calls a model, locks or
//! mutates a session, or starts an agent, provider, gate, hook, or toolbox.
//! Diagnostics are independent of `[compaction].enabled`, so a disabled
//! policy can still be inspected before enabling it.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;

use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::cli::debug::{print_project_trust_warning, project_trust_warning_message};
use crate::cli::report::SelectedModel;
use crate::cli::settings::load_settings;
use crate::cli::{
    CHECK_COMPACTION_INCOMPLETE_OPERATION, CHECK_COMPACTION_POLICY, CHECK_COMPACTION_PROJECTION,
    CHECK_COMPACTION_SESSION_HYDRATION, CHECK_COMPACTION_WINDOW, CHECK_CONFIG_MODEL,
    CHECK_CONFIG_PROJECT_TRUST, CHECK_SESSION_INPUT, CHECK_SESSION_TRANSCRIPT_CORRUPT,
    CHECK_SESSION_TRANSCRIPT_UNREADABLE, CommandRunOptions, DiagnosticCheck, DiagnosticDocument,
    report_failure, settings_warnings,
};
use crate::clients::compaction::{
    self, BEST_EFFORT_SUMMARY_TIMEOUT_DIVISOR, MAX_OVER_BUDGET_CORRECTIONS, MAX_SAFETY_ROUNDS,
    MAX_SUMMARY_OUTPUT_TOKENS, MAX_SUMMARY_PROMPT_BYTES, MAX_SUMMARY_REQUESTS,
    MAX_TRANSIENT_RETRY_GROWTH_MULTIPLIER, MIN_REDUCTION_DIVISOR, ProjectionDiagnosticInput,
    RETRY_GROWTH_DIVISOR, SUMMARY_ATTEMPTS_PER_BATCH, SchedulingDecisionDiagnostic,
    retry_growth_tokens, retry_suppression_threshold, summary_generation_cap_for,
    summary_reservation_bytes, validate_summary_generation_limits,
};
use crate::config::DataDir;
use crate::config::session::Session;
use crate::config::session_paths::{validate_session_parent, validate_session_target};
use crate::config::settings::{
    CompactionPolicy, CompactionSummarizerSelection, DEFAULT_MID_TASK_PERCENT,
    DEFAULT_RETAINED_TOKENS, DEFAULT_SOFT_CEILING_TOKENS, DEFAULT_SOFT_PERCENT,
    DEFAULT_SUMMARY_TIMEOUT_SECS, DEFAULT_SUMMARY_TOKENS, LoadedSettings, ResolvedCompactionPolicy,
    ResolvedImagePolicy, SAFETY_HEADROOM_PERCENT, SEPARATE_SUMMARIZER_CONTINUATION_REASON,
    SettingsLoad, StaticStrategyResolution,
};
use crate::types::compaction::{
    CompactionCause, CompactionData, CompactionEndData, CompactionStartData, CompactionStatus,
    CompactionTrigger, EffectiveCompactionStrategy, EstimateBasis, HistoricalSummaryLookup,
    MAX_CHECKPOINT_RECORD_BYTES, MAX_COMPACTION_REASON_BYTES, ModelIdentity, SummaryFailureClass,
    SummaryInstructionProvenance, SummaryUsage, bounded_compaction_reason,
};
use crate::types::session::{
    ApiAttemptTerminalClass, SessionRecord, TurnUsageData, TurnUsagePurpose,
};
use crate::types::{Timestamp, Usage, UsagePresence};

/// Live-state facts a stored-session diagnostic cannot establish.
const UNAVAILABLE_LIVE_STATE: [&str; 6] = [
    "fresh prompt-context tokens and prompt prefix are live state and are not stored as conversation records",
    "tool-schema and native-constraint fixed request tokens are live state and are not reconstructed",
    "cached live tool-output projections are not persisted; estimates use canonical hydrated or retained text",
    "invocation-time exact pins (current user input, synthetic input, developer context, skill instructions) and per-record task/origin provenance are live state; only checkpoint-recorded pins are known",
    "raw-history image-consumption state is not persisted; image-bearing raw records are treated as unknown and protected",
    "pending in-memory projection and the current provider request shape are unavailable from a stored session",
];

/// Local flags for the compaction diagnostic command.
pub(super) struct CompactionInputs<'a> {
    pub session: Option<&'a str>,
}

/// Failures the command reports before it can produce a diagnostic document.
#[derive(Debug, thiserror::Error)]
pub enum CompactionDiagnosticError {
    /// The session UUID argument is not a valid UUID.
    #[error("invalid session UUID '{0}'")]
    InvalidUuid(String),
    /// No session file exists for the UUID.
    #[error("session not found: {0}")]
    MissingSession(String),
    /// The session file could not be opened or read.
    #[error("cannot read session {0}: {1}")]
    Unreadable(String, String),
    /// The session file could not be parsed as a session transcript.
    #[error("session {0} could not be parsed: {1}")]
    Corrupt(String, String),
}

impl CompactionDiagnosticError {
    /// The process exit code that accompanies this failure.
    pub const fn exit_code(&self) -> u8 {
        use crate::exit_code::code;
        match self {
            Self::InvalidUuid(_) | Self::MissingSession(_) => code::INPUT_ERROR,
            Self::Unreadable(_, _) | Self::Corrupt(_, _) => code::AGENT_ERROR,
        }
    }

    const fn check_id(&self) -> &'static str {
        match self {
            Self::InvalidUuid(_) | Self::MissingSession(_) => CHECK_SESSION_INPUT,
            Self::Unreadable(_, _) => CHECK_SESSION_TRANSCRIPT_UNREADABLE,
            Self::Corrupt(_, _) => CHECK_SESSION_TRANSCRIPT_CORRUPT,
        }
    }
}

/// Inspect effective compaction configuration and optionally one stored session.
pub(super) fn run_compaction(
    inputs: &CompactionInputs<'_>,
    json_output: bool,
    data_dir: &DataDir,
    options: &CommandRunOptions<'_>,
) -> anyhow::Result<()> {
    let load = load_settings("debug compaction", json_output, options)?;
    if !json_output {
        load.settings.print_warnings();
        print_project_trust_warning(&load.trust);
    }
    let selected = SelectedModel::resolve(&load.settings, options.model);
    let model = ModelSummary::from_selected(&selected);
    let summary_backend = SummaryBackendReport::from_selected(&load.settings, &selected);
    let resolved = load.settings.compaction.validate(model.context_window);
    let mut checks = configuration_checks(&load, &model, &resolved);
    let configuration =
        ConfigurationReport::build(&load.settings, model.clone(), summary_backend, &resolved);
    let scheduling = SchedulingReport::build(&load.settings.compaction, &resolved);

    let session = match inputs.session {
        Some(raw) => {
            let Ok(uuid) = Uuid::parse_str(raw) else {
                return Err(fail_compaction(
                    json_output,
                    CompactionDiagnosticError::InvalidUuid(raw.to_string()),
                ));
            };
            let report = build_session_report(
                &load.settings,
                &model,
                resolved.as_ref().ok(),
                data_dir,
                uuid,
                &mut checks,
            )
            .map_err(|error| fail_compaction(json_output, error))?;
            Some(report)
        },
        None => None,
    };

    let summary = json!({
        "mode": if session.is_some() { "session" } else { "configuration" },
        "enabled": configuration.enabled,
        "policy_valid": configuration.effective.is_some(),
        "configured_strategy": configuration.configured.strategy,
        "effective_window": configuration
            .effective
            .as_ref()
            .and_then(|effective| effective.context_window),
        "session_id": session.as_ref().map(|report| report.session_id.clone()),
        "operation_count": session.as_ref().map_or(0, |report| report.operations.len()),
        "warning_count": checks.len(),
    });
    let data = CompactionDebugData {
        configuration,
        scheduling,
        session,
    };
    if json_output {
        print!(
            "{}",
            DiagnosticDocument::new("debug compaction", summary, checks, data).render()?
        );
    } else {
        print!("{}", format_report(&data));
    }
    Ok(())
}

fn fail_compaction(json_output: bool, error: CompactionDiagnosticError) -> anyhow::Error {
    let check_id = error.check_id();
    report_failure(json_output, "debug compaction", check_id, error.into())
}

#[derive(Debug, Serialize)]
struct CompactionDebugData {
    configuration: ConfigurationReport,
    scheduling: SchedulingReport,
    session: Option<SessionReport>,
}

#[derive(Debug, Clone, Serialize)]
struct ModelSummary {
    name: Option<String>,
    source: Option<&'static str>,
    provider_model: Option<String>,
    configured: bool,
    context_window: Option<u32>,
    supports_images: bool,
}

impl ModelSummary {
    fn from_selected(selected: &SelectedModel<'_>) -> Self {
        let definition = selected.definition;
        Self {
            name: selected.name.clone(),
            source: selected.source,
            provider_model: definition.map(|definition| definition.model.clone()),
            configured: definition.is_some(),
            context_window: definition.and_then(|definition| definition.context_window),
            supports_images: definition.is_some_and(|definition| definition.supports_images),
        }
    }
}

#[derive(Debug, Serialize)]
struct ConfigurationReport {
    diagnostics_independent_of_enabled: bool,
    enabled: bool,
    model: ModelSummary,
    summary_backend: SummaryBackendReport,
    configured: ConfiguredPolicy,
    effective: Option<EffectivePolicyReport>,
    validation_error: Option<String>,
    strategy: StrategyReport,
    defaults: DefaultsReport,
    limits: LimitsReport,
    legacy_aliases: LegacyAliasesReport,
}

impl ConfigurationReport {
    fn build(
        loaded: &LoadedSettings,
        model: ModelSummary,
        summary_backend: SummaryBackendReport,
        resolved: &anyhow::Result<ResolvedCompactionPolicy>,
    ) -> Self {
        let policy = &loaded.compaction;
        let (effective, validation_error) = match resolved {
            Ok(resolved) => (
                Some(EffectivePolicyReport::from_resolved(
                    resolved,
                    model.context_window,
                )),
                None,
            ),
            Err(error) => (None, Some(format!("{error:#}"))),
        };
        Self {
            diagnostics_independent_of_enabled: true,
            enabled: policy.enabled,
            model,
            summary_backend,
            configured: ConfiguredPolicy::from(loaded),
            effective,
            validation_error,
            strategy: StrategyReport::from(loaded),
            defaults: DefaultsReport::defaults(),
            limits: LimitsReport::build(resolved),
            legacy_aliases: LegacyAliasesReport::defaults(),
        }
    }
}

#[derive(Debug, Serialize)]
struct SummaryBackendReport {
    source: &'static str,
    name: Option<String>,
    configured: bool,
    max_output_tokens: Option<u32>,
    generation_cap: Option<u32>,
    reasoning_max_tokens: Option<u32>,
    reasoning_cap_valid: Option<bool>,
    validation_error: Option<String>,
}

impl SummaryBackendReport {
    fn from_selected(loaded: &LoadedSettings, selected: &SelectedModel<'_>) -> Self {
        let (source, name, definition) = match loaded.resolve_compaction_summarizer_selection() {
            Some(CompactionSummarizerSelection::Model { name, .. }) => {
                let definition = loaded.models.get(&name);
                ("separate_model", Some(name), definition)
            },
            Some(CompactionSummarizerSelection::ReasoningEffort(_)) | None => {
                ("conversation", selected.name.clone(), selected.definition)
            },
        };
        let configured = definition.is_some();
        let max_output_tokens = definition.and_then(|definition| definition.max_output_tokens);
        let generation_cap =
            definition.map(|definition| summary_generation_cap_for(definition.max_output_tokens));
        let reasoning_max_tokens =
            definition.and_then(|definition| definition.reasoning_max_tokens);
        let (reasoning_cap_valid, validation_error) = definition.map_or(
            (None, None),
            |definition| match validate_summary_generation_limits(
                definition.max_output_tokens,
                definition.reasoning_max_tokens,
            ) {
                Ok(_) => (Some(true), None),
                Err(error) => (Some(false), Some(format!("{error:#}"))),
            },
        );
        Self {
            source,
            name,
            configured,
            max_output_tokens,
            generation_cap,
            reasoning_max_tokens,
            reasoning_cap_valid,
            validation_error,
        }
    }
}

#[derive(Debug, Serialize)]
struct ConfiguredPolicy {
    strategy: &'static str,
    soft_tokens: Option<u64>,
    soft_percent: Option<u8>,
    mid_task_tokens: Option<u64>,
    mid_task_percent: Option<u8>,
    retained_tokens: u64,
    summary_tokens: u64,
    summary_timeout_secs: u64,
    summarizer_model: Option<String>,
    summarizer_profile: Option<String>,
    summarizer_reasoning_effort: Option<String>,
    summary_instructions_file: Option<String>,
}

impl ConfiguredPolicy {
    fn from(loaded: &LoadedSettings) -> Self {
        let policy = &loaded.compaction;
        let summarizer = &loaded.compaction_summarizer;
        Self {
            strategy: policy.strategy.as_str(),
            soft_tokens: policy.soft_tokens,
            soft_percent: policy.soft_percent,
            mid_task_tokens: policy.mid_task_tokens,
            mid_task_percent: policy.mid_task_percent,
            retained_tokens: policy.retained_tokens,
            summary_tokens: policy.summary_tokens,
            summary_timeout_secs: policy.summary_timeout_secs,
            summarizer_model: summarizer.model.clone(),
            summarizer_profile: summarizer.profile.clone(),
            summarizer_reasoning_effort: summarizer
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
            summary_instructions_file: loaded.compaction_summary_instructions_file.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
struct EffectivePolicyReport {
    context_window: Option<u32>,
    soft_tokens: Option<u64>,
    mid_task_tokens: Option<u64>,
    safety_tokens: Option<u64>,
    preferred_target_tokens: Option<u64>,
    recovery_target_tokens: Option<u64>,
    retained_tokens: u64,
    summary_tokens: u64,
    summary_timeout_secs: u64,
    best_effort_timeout_secs: u64,
}

impl EffectivePolicyReport {
    fn from_resolved(resolved: &ResolvedCompactionPolicy, context_window: Option<u32>) -> Self {
        Self {
            context_window,
            soft_tokens: resolved.soft_tokens,
            mid_task_tokens: resolved.mid_task_tokens,
            safety_tokens: resolved.safety_tokens,
            preferred_target_tokens: resolved.target_tokens,
            recovery_target_tokens: resolved.recovery_target_tokens,
            retained_tokens: resolved.retained_tokens,
            summary_tokens: resolved.summary_tokens,
            summary_timeout_secs: resolved.summary_timeout.as_secs(),
            best_effort_timeout_secs: (resolved.summary_timeout
                / BEST_EFFORT_SUMMARY_TIMEOUT_DIVISOR)
                .as_secs(),
        }
    }
}

#[derive(Debug, Serialize)]
struct StrategyReport {
    configured: &'static str,
    separate_summarizer_configured: bool,
    static_resolution: &'static str,
    strategy_fallback: bool,
    compatibility_rules: Vec<&'static str>,
    runtime_checks: Vec<&'static str>,
}

impl StrategyReport {
    fn from(loaded: &LoadedSettings) -> Self {
        let configured = loaded.compaction.strategy;
        let summarizer_configured = loaded.resolve_compaction_summarizer_selection().is_some();
        let incompatibility =
            summarizer_configured.then_some(SEPARATE_SUMMARIZER_CONTINUATION_REASON);
        let (static_resolution, strategy_fallback) =
            match configured.resolve_static(incompatibility) {
                StaticStrategyResolution::Transcript { fallback } => {
                    (EffectiveCompactionStrategy::Transcript.as_str(), fallback)
                },
                StaticStrategyResolution::Continuation { .. } => {
                    (EffectiveCompactionStrategy::Continuation.as_str(), false)
                },
                StaticStrategyResolution::Unsupported(_) => ("unsupported", false),
            };
        Self {
            configured: configured.as_str(),
            separate_summarizer_configured: summarizer_configured,
            static_resolution,
            strategy_fallback,
            compatibility_rules: vec![
                "an effective separate summarizer override (explicit model, a profile whose effective default_model is set, or reasoning_effort) forces transcript under auto and fails as unsupported under explicit continuation; a profile with no effective default_model and no reasoning_effort override leaves the conversation configuration in place",
                "explicit continuation rejects configured model, profile, or reasoning_effort keys at settings validation, even when a profile resolves to no override",
                "a native output-schema constraint fails continuation; auto falls back to transcript",
                "forced tool choice (--tool-choice required) with tools fails continuation; auto falls back to transcript",
                "continuation requires a configured context window and a live request prefix that fits the summary allowance; exceeding it fails with limit_exceeded and falls back to transcript only under auto",
                "runtime fallback to transcript happens only for limit_exceeded; every other summary failure stays failed",
            ],
            runtime_checks: vec![
                "native output-schema constraints are attached per request and are not part of static configuration",
                "forced tool choice (--tool-choice required) with tools is attached per request and is not part of static configuration",
                "the live request prefix fit against the context window is checked at runtime",
                "provider pressure and summary backend credentials are runtime state; diagnostics never resolve credentials",
            ],
        }
    }
}

#[derive(Debug, Serialize)]
struct DefaultsReport {
    soft_percent: u8,
    soft_ceiling_tokens: u64,
    mid_task_percent: u8,
    safety_headroom_percent: u64,
    retained_tokens: u64,
    summary_tokens: u64,
    summary_timeout_secs: u64,
    best_effort_timeout_divisor: u32,
}

impl DefaultsReport {
    const fn defaults() -> Self {
        Self {
            soft_percent: DEFAULT_SOFT_PERCENT,
            soft_ceiling_tokens: DEFAULT_SOFT_CEILING_TOKENS,
            mid_task_percent: DEFAULT_MID_TASK_PERCENT,
            safety_headroom_percent: SAFETY_HEADROOM_PERCENT,
            retained_tokens: DEFAULT_RETAINED_TOKENS,
            summary_tokens: DEFAULT_SUMMARY_TOKENS,
            summary_timeout_secs: DEFAULT_SUMMARY_TIMEOUT_SECS,
            best_effort_timeout_divisor: BEST_EFFORT_SUMMARY_TIMEOUT_DIVISOR,
        }
    }
}

#[derive(Debug, Serialize)]
struct LimitsReport {
    max_summary_requests: u32,
    summary_attempts_per_batch: u32,
    best_effort_attempts_per_batch: u32,
    max_over_budget_corrections: u32,
    min_reduction_divisor: u64,
    max_summary_output_tokens: u32,
    max_summary_prompt_bytes: usize,
    summary_reservation_bytes: Option<usize>,
    max_checkpoint_record_bytes: usize,
    max_compaction_reason_bytes: usize,
    max_safety_rounds: u32,
    retry_growth_divisor: u64,
    max_transient_retry_growth_multiplier: u64,
}

impl LimitsReport {
    fn build(resolved: &anyhow::Result<ResolvedCompactionPolicy>) -> Self {
        Self {
            max_summary_requests: MAX_SUMMARY_REQUESTS,
            summary_attempts_per_batch: SUMMARY_ATTEMPTS_PER_BATCH,
            best_effort_attempts_per_batch: 1,
            max_over_budget_corrections: MAX_OVER_BUDGET_CORRECTIONS,
            min_reduction_divisor: MIN_REDUCTION_DIVISOR,
            max_summary_output_tokens: MAX_SUMMARY_OUTPUT_TOKENS,
            max_summary_prompt_bytes: MAX_SUMMARY_PROMPT_BYTES,
            summary_reservation_bytes: resolved
                .as_ref()
                .ok()
                .map(|policy| summary_reservation_bytes(policy.summary_tokens)),
            max_checkpoint_record_bytes: MAX_CHECKPOINT_RECORD_BYTES,
            max_compaction_reason_bytes: MAX_COMPACTION_REASON_BYTES,
            max_safety_rounds: MAX_SAFETY_ROUNDS,
            retry_growth_divisor: RETRY_GROWTH_DIVISOR,
            max_transient_retry_growth_multiplier: MAX_TRANSIENT_RETRY_GROWTH_MULTIPLIER,
        }
    }
}

#[derive(Debug, Serialize)]
struct LegacyAliasesReport {
    soft: [&'static str; 2],
    mid_task: [&'static str; 4],
    precedence: &'static str,
}

impl LegacyAliasesReport {
    const fn defaults() -> Self {
        Self {
            soft: ["trigger_tokens", "threshold_percent"],
            mid_task: [
                "hard_tokens",
                "hard_percent",
                "hard_limit_tokens",
                "hard_limit_percent",
            ],
            precedence: "canonical keys win over their same-source aliases, and an absolute token key wins over a percentage for the same line",
        }
    }
}

#[derive(Debug, Serialize)]
struct SchedulingReport {
    points: Vec<SchedulingPoint>,
    recovery_headroom: RecoveryHeadroomReport,
    retry_suppression: RetrySuppressionReport,
    no_fit_and_no_op: NoFitReport,
    automatic_continuation_vs_safe_stop: Vec<OutcomeRule>,
}

impl SchedulingReport {
    fn build(
        policy: &CompactionPolicy,
        resolved: &anyhow::Result<ResolvedCompactionPolicy>,
    ) -> Self {
        let effective = resolved.as_ref().ok();
        let full_timeout = effective.map_or(policy.summary_timeout_secs, |policy| {
            policy.summary_timeout.as_secs()
        });
        let best_effort_timeout = effective.map_or_else(
            || policy.summary_timeout_secs / u64::from(BEST_EFFORT_SUMMARY_TIMEOUT_DIVISOR),
            |policy| (policy.summary_timeout / BEST_EFFORT_SUMMARY_TIMEOUT_DIVISOR).as_secs(),
        );
        let soft = effective.and_then(|policy| policy.soft_tokens);
        let mid_task = effective.and_then(|policy| policy.mid_task_tokens);
        let safety = effective.and_then(|policy| policy.safety_tokens);
        let preferred = effective.and_then(|policy| policy.target_tokens);
        let recovery = effective.and_then(|policy| policy.recovery_target_tokens);
        let budgets = BudgetLabels::new(full_timeout, best_effort_timeout);
        Self {
            points: scheduling_points(soft, mid_task, safety, recovery, &budgets),
            recovery_headroom: RecoveryHeadroomReport::build(
                effective,
                safety,
                preferred,
                recovery,
                best_effort_timeout,
            ),
            retry_suppression: RetrySuppressionReport::build(soft, mid_task),
            no_fit_and_no_op: NoFitReport::defaults(),
            automatic_continuation_vs_safe_stop: outcome_rules(),
        }
    }
}

struct BudgetLabels {
    full: String,
    best_effort: String,
}

impl BudgetLabels {
    fn new(full_timeout: u64, best_effort_timeout: u64) -> Self {
        Self {
            full: format!(
                "full timeout ({full_timeout}s), up to {MAX_SUMMARY_REQUESTS} logical requests, {SUMMARY_ATTEMPTS_PER_BATCH} attempts per request, {MAX_OVER_BUDGET_CORRECTIONS} over-budget correction"
            ),
            best_effort: format!(
                "best effort (mid_task and pre_request_retry): half timeout ({best_effort_timeout}s), up to {MAX_SUMMARY_REQUESTS} logical requests, 1 attempt per request (no immediate timeout retry), {MAX_OVER_BUDGET_CORRECTIONS} over-budget correction"
            ),
        }
    }
}

#[derive(Debug, Serialize)]
struct SchedulingPoint {
    cause: Option<&'static str>,
    trigger: &'static str,
    when: &'static str,
    condition: &'static str,
    threshold_tokens: Option<u64>,
    recovery_target_tokens: Option<u64>,
    budget: String,
    strategy: &'static str,
    failure_decision: &'static str,
    retry_suppression: &'static str,
    client_continuation: &'static str,
    cancellation: &'static str,
}

fn scheduling_points(
    soft: Option<u64>,
    mid_task: Option<u64>,
    safety: Option<u64>,
    recovery: Option<u64>,
    budgets: &BudgetLabels,
) -> Vec<SchedulingPoint> {
    let threshold = |cause: CompactionCause| cause.threshold_tokens(soft, mid_task, safety);
    let recovery_target = |cause: CompactionCause| {
        if cause.allows_recovery_target() {
            recovery
        } else {
            None
        }
    };
    vec![
        SchedulingPoint {
            cause: Some(CompactionCause::TaskEnd.as_str()),
            trigger: trigger_label(CompactionCause::TaskEnd.trigger()),
            when: "after a successful task's final answer and any permitted Stop follow-up, before task_complete",
            condition: "projected input >= soft_tokens and optional suppression is not active; successful task completion clears mid-task suppression before the next task",
            threshold_tokens: threshold(CompactionCause::TaskEnd),
            recovery_target_tokens: recovery_target(CompactionCause::TaskEnd),
            budget: budgets.full.clone(),
            strategy: "resolved effective strategy (continuation with auto fallback, or transcript)",
            failure_decision: "failure keeps the task successful; a failed attempt arms the next-task retry and suppresses optional retries; no_op/no_fit does not arm retry; timeout/provider failures increase the retry growth streak",
            retry_suppression: "a non-committed attempt suppresses optional attempts until projected input reaches before + growth; base growth is max(soft/10, 1), doubles after consecutive timeout/provider failures up to 4x base, and resets after a non-transient outcome; optional suppression survives task completion, while successful task completion clears mid-task suppression and its streak",
            client_continuation: "a committed checkpoint continues automatically and is used by the next request; cancellation before the checkpoint append drops the attempt",
            cancellation: "optional: cancellation can win until the durable checkpoint append begins",
        },
        SchedulingPoint {
            cause: Some(CompactionCause::PreRequestRetry.as_str()),
            trigger: trigger_label(CompactionCause::PreRequestRetry.trigger()),
            when: "first logical provider request of the next task when the persisted optional-retry latch is armed",
            condition: "projected input >= soft_tokens; the latch is consumed when the first request is scheduled",
            threshold_tokens: threshold(CompactionCause::PreRequestRetry),
            recovery_target_tokens: recovery_target(CompactionCause::PreRequestRetry),
            budget: budgets.best_effort.clone(),
            strategy: "resolved effective strategy (continuation with auto fallback, or transcript)",
            failure_decision: "a non-committed best-effort attempt suppresses optional and mid-task retries until growth; the prior answer and pending input stay intact and the request proceeds with full history; no second compaction attempt runs on the same unchanged request",
            retry_suppression: "uses the same optional suppression threshold as task_end, with increasing growth after consecutive timeout/provider failures and a reset after a non-transient outcome",
            client_continuation: "a committed checkpoint continues the pending request automatically with the new projection",
            cancellation: "not cancellable",
        },
        SchedulingPoint {
            cause: Some(CompactionCause::MidTask.as_str()),
            trigger: trigger_label(CompactionCause::MidTask.trigger()),
            when: "before any logical provider request at or above the mid-task line while below the safety limit",
            condition: "projected input >= mid_task_tokens, safety is not crossed, and mid-task suppression has cleared; at most one mid-task attempt per pre-request check",
            threshold_tokens: threshold(CompactionCause::MidTask),
            recovery_target_tokens: recovery_target(CompactionCause::MidTask),
            budget: budgets.best_effort.clone(),
            strategy: "resolved effective strategy (continuation with auto fallback, or transcript)",
            failure_decision: "a recoverable failure keeps full history and lets the pending request continue below the safety limit; it suppresses mid-task retries until growth; timeout/provider failures increase the growth streak",
            retry_suppression: "non-committed mid-task attempts suppress mid-task retries until before + growth; base growth is max(mid_task/10, 1), doubles after consecutive timeout/provider failures up to 4x base, and resets after a non-transient outcome",
            client_continuation: "a committed checkpoint continues automatically; failed/no_op/no_fit continues with unchanged context",
            cancellation: "not cancellable",
        },
        SchedulingPoint {
            cause: Some(CompactionCause::Safety.as_str()),
            trigger: trigger_label(CompactionCause::Safety.trigger()),
            when: "before any provider request at or above the derived safety limit",
            condition: "projected input >= safety_tokens; mandatory",
            threshold_tokens: threshold(CompactionCause::Safety),
            recovery_target_tokens: recovery_target(CompactionCause::Safety),
            budget: budgets.full.clone(),
            strategy: "resolved effective strategy (continuation with auto fallback, or transcript)",
            failure_decision: "a non-committed attempt stops safely with an actionable safety-limit error; no provider request is sent and raw history is preserved",
            retry_suppression: "mandatory and independent of optional/mid-task suppression and backoff; safety non-commits do not update suppression or transient streaks; at most 4 repeated safety checkpoints run per pre-request check",
            client_continuation: "repeats committed checkpoints until the projection is below safety, then continues automatically",
            cancellation: "not cancellable",
        },
        SchedulingPoint {
            cause: Some(CompactionCause::Overflow.as_str()),
            trigger: trigger_label(CompactionCause::Overflow.trigger()),
            when: "after a provider request is rejected or terminated under classified context pressure",
            condition: "provider pressure verdict and a configured context window; one bounded overflow checkpoint and retry",
            threshold_tokens: threshold(CompactionCause::Overflow),
            recovery_target_tokens: recovery_target(CompactionCause::Overflow),
            budget: budgets.full.clone(),
            strategy: "resolved effective strategy (continuation with auto fallback, or transcript)",
            failure_decision: "a non-committed attempt ends the invocation with the neutral context-pressure error; the provider request is not retried",
            retry_suppression: "mandatory and independent of optional/mid-task suppression and backoff; overflow non-commits do not update suppression or transient streaks",
            client_continuation: "a committed checkpoint retries the provider request once under the recovery allowance",
            cancellation: "not cancellable",
        },
    ]
}

const fn trigger_label(trigger: CompactionTrigger) -> &'static str {
    match trigger {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Threshold => "threshold",
        CompactionTrigger::Overflow => "overflow",
    }
}

#[derive(Debug, Serialize)]
struct RecoveryHeadroomReport {
    safety_headroom_percent: u64,
    safety_rule: &'static str,
    soft_default_rule: &'static str,
    mid_task_default_rule: &'static str,
    preferred_target_rule: &'static str,
    recovery_target_rule: &'static str,
    retained_clamp_rule: &'static str,
    summary_clamp_rule: &'static str,
    safety_tokens: Option<u64>,
    preferred_target_tokens: Option<u64>,
    recovery_target_tokens: Option<u64>,
    best_effort_timeout_secs: Option<u64>,
}

impl RecoveryHeadroomReport {
    fn build(
        effective: Option<&ResolvedCompactionPolicy>,
        safety: Option<u64>,
        preferred: Option<u64>,
        recovery: Option<u64>,
        best_effort_timeout: u64,
    ) -> Self {
        Self {
            safety_headroom_percent: SAFETY_HEADROOM_PERCENT,
            safety_rule: "safety_tokens = context_window - max(floor(context_window * 10 / 100), 1)",
            soft_default_rule: "default soft line = min(floor(window * 25 / 100), 80000); explicit soft_tokens wins over soft_percent",
            mid_task_default_rule: "default mid-task line = min(floor(window * 80 / 100), safety - 1), or the smallest integer above soft that fits below safety when the default would not exceed soft",
            preferred_target_rule: "preferred post-compaction target = floor(3 * soft_tokens / 4)",
            recovery_target_rule: "mid-task, safety, and overflow recovery may fall back to floor(3 * mid_task_tokens / 4), leaving a quarter of the mid-task line as headroom",
            retained_clamp_rule: "retained tail target clamps to window / 4 (default 20000)",
            summary_clamp_rule: "summary text target clamps to window / 16 (default 4096)",
            safety_tokens: safety,
            preferred_target_tokens: preferred,
            recovery_target_tokens: recovery,
            best_effort_timeout_secs: effective.map(|_| best_effort_timeout),
        }
    }
}

#[derive(Debug, Serialize)]
struct RetrySuppressionReport {
    retry_growth_divisor: u64,
    max_transient_retry_growth_multiplier: u64,
    growth_rule: &'static str,
    transient_failure_rule: &'static str,
    reset_rule: &'static str,
    optional_line_tokens: Option<u64>,
    mid_task_line_tokens: Option<u64>,
    optional_growth_tokens: Option<u64>,
    mid_task_growth_tokens: Option<u64>,
    optional_max_growth_tokens: Option<u64>,
    mid_task_max_growth_tokens: Option<u64>,
    task_completion_clears_mid_task: bool,
    commit_clears_all: bool,
    next_task_retry: &'static str,
    persisted_evidence: &'static str,
}

impl RetrySuppressionReport {
    fn build(soft: Option<u64>, mid_task: Option<u64>) -> Self {
        Self {
            retry_growth_divisor: RETRY_GROWTH_DIVISOR,
            max_transient_retry_growth_multiplier: MAX_TRANSIENT_RETRY_GROWTH_MULTIPLIER,
            growth_rule: "base growth is max(line_tokens / 10, 1); consecutive transient timeout/provider failures double growth up to 4x base (40% of the line), then keep the cap",
            transient_failure_rule: "timeout and provider_error failures increase the streak; no_op, no_fit, invalid output, validation failures, and missing failure_class use base growth and reset the streak; cancellation leaves suppression unchanged; safety and overflow do not update optional or mid-task suppression",
            reset_rule: "a committed checkpoint clears both lines and the pending retry latch; successful task completion clears mid-task suppression and its streak while preserving optional suppression and the pending latch",
            optional_line_tokens: soft,
            mid_task_line_tokens: mid_task,
            optional_growth_tokens: soft.map(growth_for),
            mid_task_growth_tokens: mid_task.map(growth_for),
            optional_max_growth_tokens: soft.map(max_growth_for),
            mid_task_max_growth_tokens: mid_task.map(max_growth_for),
            task_completion_clears_mid_task: true,
            commit_clears_all: true,
            next_task_retry: "a successful task whose optional task-end attempt failed arms one best-effort optional retry before the next task's first provider request when projected input is still at or above the soft line; the latch is consumed once and a failed retry does not run a second attempt on the same unchanged request",
            persisted_evidence: "suppression, transient streaks, and the pending retry latch are derived from durable compaction_end records; records without a cause use the task-end position heuristic and records without a transient failure_class reset the streak",
        }
    }
}

const fn growth_for(line: u64) -> u64 {
    let growth = line / RETRY_GROWTH_DIVISOR;
    if growth == 0 { 1 } else { growth }
}

const fn max_growth_for(line: u64) -> u64 {
    retry_growth_tokens(line, u32::MAX)
}

#[derive(Debug, Serialize)]
struct NoFitReport {
    no_op: &'static str,
    no_fit: &'static str,
    minimum_reduction: &'static str,
    all_pinned: &'static str,
    recovery_fallback: &'static str,
}

impl NoFitReport {
    const fn defaults() -> Self {
        Self {
            no_op: "nothing useful can be retired: below the trigger, no retirable history, or zero measurable content",
            no_fit: "the bounds cannot be met without dropping pinned or incomplete content or violating hard limits",
            minimum_reduction: "a commit must reduce estimated input by at least ceil(before_tokens / 10)",
            all_pinned: "when every retirable exchange is pinned, preparation reports no_fit instead of dropping pins",
            recovery_fallback: "optional task-end and retry attempts keep only the preferred target; mid-task, safety, and overflow may use the recovery target",
        }
    }
}

#[derive(Debug, Serialize)]
struct OutcomeRule {
    situation: &'static str,
    outcome: &'static str,
}

fn outcome_rules() -> Vec<OutcomeRule> {
    vec![
        OutcomeRule {
            situation: "committed checkpoint",
            outcome: "automatic continuation with the new projection; the client sees the committed lifecycle record and keeps running",
        },
        OutcomeRule {
            situation: "mid-task no_op, no_fit, or recoverable failure below safety",
            outcome: "automatic continuation with full history; the pending request is sent and history is not dropped",
        },
        OutcomeRule {
            situation: "task-end no_op, no_fit, or failure",
            outcome: "the task remains successful; only Failed arms the optional next-task retry",
        },
        OutcomeRule {
            situation: "safety-line non-commit",
            outcome: "safe stop with an actionable error; no provider request is sent and raw history is preserved",
        },
        OutcomeRule {
            situation: "overflow non-commit",
            outcome: "safe stop with the neutral context-pressure error; no provider retry",
        },
        OutcomeRule {
            situation: "consecutive timeout/provider summary failures below safety",
            outcome: "required projection growth doubles up to 4x base; history and the pending request continue, while safety and overflow recovery remain mandatory and independent of backoff",
        },
        OutcomeRule {
            situation: "cancelled optional task-end summary",
            outcome: "no checkpoint or terminal end record; the task remains successful, durable history and suppression state are unchanged",
        },
    ]
}

fn configuration_checks(
    load: &SettingsLoad,
    model: &ModelSummary,
    resolved: &anyhow::Result<ResolvedCompactionPolicy>,
) -> Vec<DiagnosticCheck> {
    let mut checks = settings_warnings(&load.settings.warnings);
    if let Some(message) = project_trust_warning_message(&load.trust) {
        checks.push(DiagnosticCheck::warning(
            CHECK_CONFIG_PROJECT_TRUST,
            message,
        ));
    }
    if let Some(name) = &model.name
        && !model.configured
    {
        checks.push(DiagnosticCheck::warning(
            CHECK_CONFIG_MODEL,
            format!("selected model '{name}' is not configured in settings.toml"),
        ));
    }
    if let Err(error) = resolved {
        checks.push(DiagnosticCheck::warning(
            CHECK_COMPACTION_POLICY,
            format!("compaction policy is invalid for the effective context window: {error:#}"),
        ));
    } else if model.context_window.is_none() {
        checks.push(DiagnosticCheck::warning(
            CHECK_COMPACTION_WINDOW,
            "no context window is configured for the selected model; threshold lines and window-clamped budgets are unavailable, and default adaptive creation stays disabled",
        ));
    }
    checks
}

#[derive(Debug, Serialize)]
struct SessionReport {
    session_id: String,
    recorded_model: Option<String>,
    recorded_model_config: Option<String>,
    hydration: HydrationReport,
    operations: Vec<OperationReport>,
    observed: ObservedMeasurements,
    retry_state: RetryStateReport,
    projection: ProjectionReport,
    unavailable_live_state: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct HydrationReport {
    attempted: bool,
    hydrated: bool,
    error: Option<String>,
}

fn build_session_report(
    loaded: &LoadedSettings,
    model: &ModelSummary,
    resolved: Option<&ResolvedCompactionPolicy>,
    data_dir: &DataDir,
    uuid: Uuid,
    checks: &mut Vec<DiagnosticCheck>,
) -> Result<SessionReport, CompactionDiagnosticError> {
    let mut session = load_session(data_dir, uuid)?;
    let hydration = hydrate_session(&mut session, data_dir, uuid);
    if let Some(error) = &hydration.error {
        checks.push(DiagnosticCheck::warning(
            CHECK_COMPACTION_SESSION_HYDRATION,
            format!("session {uuid}: payload hydration failed: {error}"),
        ));
    }
    let (observed, attempt_counts) = observed_measurements(&session.records);
    let operations = collect_operations(&session.records, &attempt_counts);
    for operation in &operations {
        if operation.incomplete {
            checks.push(DiagnosticCheck::warning(
                CHECK_COMPACTION_INCOMPLETE_OPERATION,
                format!(
                    "compaction operation '{}' is incomplete ({})",
                    operation.checkpoint_id, operation.status
                ),
            ));
        }
    }
    let retry_state = RetryStateReport::build(&session, resolved);
    let projection = build_projection_report(&session, loaded, model, data_dir, uuid);
    if let Some(error) = &projection.error {
        checks.push(DiagnosticCheck::warning(
            CHECK_COMPACTION_PROJECTION,
            format!("session {uuid}: projection diagnostic unavailable: {error}"),
        ));
    }
    Ok(SessionReport {
        session_id: uuid.to_string(),
        recorded_model: session.model.clone(),
        recorded_model_config: session.model_config.clone(),
        hydration,
        operations,
        observed,
        retry_state,
        projection: projection.report,
        unavailable_live_state: UNAVAILABLE_LIVE_STATE.to_vec(),
    })
}

fn load_session(data_dir: &DataDir, uuid: Uuid) -> Result<Session, CompactionDiagnosticError> {
    let session_id = uuid.to_string();
    let path = data_dir.session_path(uuid);
    if let Err(error) = validate_session_parent(&path, false, "read")
        .and_then(|()| validate_session_target(&path, "read"))
    {
        return Err(CompactionDiagnosticError::Unreadable(
            session_id,
            format!("{error:#}"),
        ));
    }
    match fs::File::open(&path) {
        Ok(_) => {},
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(CompactionDiagnosticError::MissingSession(session_id));
        },
        Err(error) => {
            return Err(CompactionDiagnosticError::Unreadable(
                session_id,
                error.to_string(),
            ));
        },
    }
    let session = Session::load(&path).map_err(|error| {
        CompactionDiagnosticError::Corrupt(session_id.clone(), format!("{error:#}"))
    })?;
    if session.id != uuid {
        return Err(CompactionDiagnosticError::Corrupt(
            session_id,
            format!(
                "session_meta session_id '{}' does not match requested session {uuid}",
                session.id
            ),
        ));
    }
    Ok(session)
}

fn hydrate_session(session: &mut Session, data_dir: &DataDir, uuid: Uuid) -> HydrationReport {
    let store = data_dir.session_blob_store(uuid);
    match store.hydrate_session(&uuid.to_string(), &mut session.records) {
        Ok(()) => HydrationReport {
            attempted: true,
            hydrated: true,
            error: None,
        },
        Err(error) => HydrationReport {
            attempted: true,
            hydrated: false,
            error: Some(format!("{error:#}")),
        },
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "the flags distinguish record presence and lifecycle completeness for consumers"
)]
#[derive(Debug, Serialize)]
struct OperationReport {
    checkpoint_id: String,
    task_id: Option<String>,
    trigger: Option<CompactionTrigger>,
    cause: Option<CompactionCause>,
    strategy: Option<EffectiveCompactionStrategy>,
    strategy_fallback: Option<bool>,
    status: &'static str,
    recorded_status: Option<CompactionStatus>,
    incomplete: bool,
    start_present: bool,
    checkpoint_present: bool,
    end_present: bool,
    start_timestamp: Option<Timestamp>,
    checkpoint_timestamp: Option<Timestamp>,
    end_timestamp: Option<Timestamp>,
    estimated_before_tokens: Option<u64>,
    estimated_after_tokens: Option<u64>,
    estimated_reduction_tokens: Option<u64>,
    basis: Option<EstimateBasis>,
    context_window: Option<u32>,
    retired_count: Option<usize>,
    retained_count: Option<usize>,
    summary_target_tokens: Option<u64>,
    estimated_summary_tokens: Option<u64>,
    summary_instruction_version: Option<u32>,
    summary_instruction_provenance: Option<SummaryInstructionProvenance>,
    elapsed_ms: Option<u64>,
    wall_elapsed_ms: Option<u64>,
    summary_time_ms: Option<u64>,
    failure_class: Option<SummaryFailureClass>,
    reason: Option<String>,
    summary_usage: Option<SummaryUsageReport>,
    observed_compaction_usage_attempts: usize,
}

#[derive(Debug, Default)]
struct OperationBuilder {
    checkpoint_id: String,
    start: Option<CompactionStartData>,
    checkpoint: Option<CompactionData>,
    end: Option<CompactionEndData>,
}

impl OperationBuilder {
    fn into_report(self, attempts: usize) -> OperationReport {
        let (status, incomplete) = operation_status(
            self.end.as_ref(),
            self.checkpoint.is_some(),
            self.start.is_some(),
        );
        let start = self.start.as_ref();
        let checkpoint = self.checkpoint.as_ref();
        let end = self.end.as_ref();
        let before = merge_before(start, checkpoint, end);
        let after = merge_after(start, checkpoint, end);
        let strategy = merge_strategy(start, checkpoint, end);
        let summary_usage = checkpoint.and_then(|checkpoint| checkpoint.summary_usage);
        OperationReport {
            checkpoint_id: self.checkpoint_id,
            task_id: merge_task_id(start, checkpoint, end),
            trigger: merge_trigger(start, checkpoint, end),
            cause: merge_cause(start, checkpoint, end),
            strategy,
            strategy_fallback: strategy.map(|_| merge_strategy_fallback(start, checkpoint, end)),
            status,
            recorded_status: end.map(|end| end.status),
            incomplete,
            start_present: start.is_some(),
            checkpoint_present: checkpoint.is_some(),
            end_present: end.is_some(),
            start_timestamp: start.map(|start| start.timestamp),
            checkpoint_timestamp: checkpoint.map(|checkpoint| checkpoint.timestamp),
            end_timestamp: end.map(|end| end.timestamp),
            estimated_before_tokens: before,
            estimated_after_tokens: after,
            estimated_reduction_tokens: merge_reduction(start, checkpoint, end, before, after),
            basis: merge_basis(checkpoint, end),
            context_window: start.and_then(|start| start.context_window),
            retired_count: end.and_then(|end| end.retired_count),
            retained_count: end
                .and_then(|end| end.retained_count)
                .or_else(|| checkpoint.map(|checkpoint| checkpoint.retained.len())),
            summary_target_tokens: merge_summary_target(start, checkpoint, end),
            estimated_summary_tokens: end
                .and_then(|end| end.estimated_summary_tokens)
                .or_else(|| checkpoint.and_then(|checkpoint| checkpoint.estimated_summary_tokens)),
            summary_instruction_version: checkpoint
                .map(|checkpoint| checkpoint.summary_instruction_version)
                .or_else(|| start.map(|start| start.summary_instruction_version)),
            summary_instruction_provenance: merge_summary_instruction_provenance(start, checkpoint),
            elapsed_ms: end.and_then(|end| end.elapsed_ms),
            wall_elapsed_ms: wall_elapsed_ms(
                start.map(|start| start.timestamp),
                end.map(|end| end.timestamp),
            ),
            summary_time_ms: checkpoint.and_then(|checkpoint| checkpoint.summary_time_ms),
            failure_class: end.and_then(|end| end.failure_class),
            reason: end
                .and_then(|end| end.reason.as_deref())
                .map(bounded_compaction_reason),
            summary_usage: summary_usage.map(SummaryUsageReport::from),
            observed_compaction_usage_attempts: attempts,
        }
    }
}

const fn operation_status(
    end: Option<&CompactionEndData>,
    checkpoint_present: bool,
    start_present: bool,
) -> (&'static str, bool) {
    if let Some(end) = end {
        return (end.status.as_str(), false);
    }
    match (checkpoint_present, start_present) {
        (true, true) => ("checkpoint_without_end", true),
        (true, false) => ("checkpoint_only", false),
        (false, true) => ("started_without_end", true),
        (false, false) => ("unknown", false),
    }
}

fn merge_task_id(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<String> {
    end.map(|end| end.task_id.clone())
        .or_else(|| start.map(|start| start.task_id.clone()))
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.task_id.clone()))
}

fn merge_trigger(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<CompactionTrigger> {
    end.map(|end| end.trigger)
        .or_else(|| start.map(|start| start.trigger))
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.trigger))
}

fn merge_cause(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<CompactionCause> {
    end.and_then(|end| end.cause)
        .or_else(|| start.and_then(|start| start.cause))
        .or_else(|| checkpoint.and_then(|checkpoint| checkpoint.cause))
}

fn merge_strategy(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<EffectiveCompactionStrategy> {
    end.and_then(|end| end.strategy)
        .or_else(|| checkpoint.and_then(|checkpoint| checkpoint.strategy))
        .or_else(|| start.and_then(|start| start.strategy))
}

fn merge_strategy_fallback(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> bool {
    end.map(|end| end.strategy_fallback)
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.strategy_fallback))
        .or_else(|| start.map(|start| start.strategy_fallback))
        .unwrap_or(false)
}

fn merge_before(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<u64> {
    end.and_then(|end| end.estimated_before_tokens)
        .or_else(|| start.map(|start| start.estimated_before_tokens))
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.estimated_input.before_tokens))
}

fn merge_after(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<u64> {
    end.and_then(|end| end.estimated_after_tokens)
        .or_else(|| start.and_then(|start| start.estimated_after_tokens))
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.estimated_input.after_tokens))
}

fn merge_reduction(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
    before: Option<u64>,
    after: Option<u64>,
) -> Option<u64> {
    end.and_then(|end| end.estimated_reduction_tokens)
        .or_else(|| start.and_then(|start| start.estimated_reduction_tokens))
        .or_else(|| {
            let checkpoint = checkpoint?;
            Some(
                checkpoint
                    .estimated_input
                    .before_tokens
                    .saturating_sub(checkpoint.estimated_input.after_tokens),
            )
        })
        .or_else(|| Some(before?.saturating_sub(after?)))
}

fn merge_basis(
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<EstimateBasis> {
    end.and_then(|end| end.basis)
        .or_else(|| checkpoint.map(|checkpoint| checkpoint.estimated_input.basis))
}

fn merge_summary_target(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
    end: Option<&CompactionEndData>,
) -> Option<u64> {
    end.and_then(|end| end.summary_target_tokens)
        .or_else(|| start.and_then(|start| start.summary_target_tokens))
        .or_else(|| checkpoint.and_then(|checkpoint| checkpoint.summary_target_tokens))
}

fn merge_summary_instruction_provenance(
    start: Option<&CompactionStartData>,
    checkpoint: Option<&CompactionData>,
) -> Option<SummaryInstructionProvenance> {
    checkpoint
        .and_then(|checkpoint| {
            checkpoint
                .summary_instruction_provenance
                .as_deref()
                .cloned()
        })
        .or_else(|| {
            start.and_then(|start| start.summary_instruction_provenance.as_deref().cloned())
        })
}

fn wall_elapsed_ms(start: Option<Timestamp>, end: Option<Timestamp>) -> Option<u64> {
    let delta = end?.as_nanosecond().checked_sub(start?.as_nanosecond())?;
    if delta < 0 {
        return None;
    }
    u64::try_from(delta / 1_000_000).ok()
}

#[derive(Debug, Serialize)]
struct SummaryUsageReport {
    input_tokens: u64,
    cached_tokens: u64,
    cached_tokens_reported: Option<bool>,
    output_tokens: u64,
    reasoning_tokens: u64,
    reasoning_tokens_reported: Option<bool>,
    summary_visible_tokens: u64,
    total_tokens: u64,
}

impl From<SummaryUsage> for SummaryUsageReport {
    fn from(usage: SummaryUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_tokens: usage.cached_tokens,
            cached_tokens_reported: usage.cached_tokens_reported,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            reasoning_tokens_reported: usage.reasoning_tokens_reported,
            summary_visible_tokens: usage.summary_visible_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

fn collect_operations(
    records: &[SessionRecord],
    attempt_counts: &BTreeMap<String, usize>,
) -> Vec<OperationReport> {
    let mut builders: Vec<OperationBuilder> = Vec::new();
    for record in records {
        match record {
            SessionRecord::CompactionStart(data) => {
                builders.push(OperationBuilder {
                    checkpoint_id: data.checkpoint_id.clone(),
                    start: Some(data.clone()),
                    checkpoint: None,
                    end: None,
                });
            },
            SessionRecord::Compaction(data) => {
                attach_checkpoint(&mut builders, data);
            },
            SessionRecord::CompactionEnd(data) => {
                attach_end(&mut builders, data);
            },
            _ => {},
        }
    }
    builders
        .into_iter()
        .map(|builder| {
            let attempts = attempt_counts
                .get(&builder.checkpoint_id)
                .copied()
                .unwrap_or_default();
            builder.into_report(attempts)
        })
        .collect()
}

fn attach_checkpoint(builders: &mut Vec<OperationBuilder>, data: &CompactionData) {
    if let Some(builder) = builders
        .iter_mut()
        .rev()
        .find(|builder| builder.checkpoint_id == data.checkpoint_id && builder.checkpoint.is_none())
    {
        builder.checkpoint = Some(data.clone());
        return;
    }
    builders.push(OperationBuilder {
        checkpoint_id: data.checkpoint_id.clone(),
        start: None,
        checkpoint: Some(data.clone()),
        end: None,
    });
}

fn attach_end(builders: &mut Vec<OperationBuilder>, data: &CompactionEndData) {
    if let Some(builder) = builders
        .iter_mut()
        .rev()
        .find(|builder| builder.checkpoint_id == data.checkpoint_id && builder.end.is_none())
    {
        builder.end = Some(data.clone());
        return;
    }
    builders.push(OperationBuilder {
        checkpoint_id: data.checkpoint_id.clone(),
        start: None,
        checkpoint: None,
        end: Some(data.clone()),
    });
}

#[derive(Debug, Serialize)]
struct ObservedMeasurements {
    main_usage_after_latest_checkpoint: Option<ObservedMainUsage>,
    compaction_usage_attempts: Vec<ObservedCompactionAttempt>,
    compaction_usage_attempt_count: usize,
    note: &'static str,
}

#[derive(Debug, Serialize)]
struct ObservedMainUsage {
    turn: u32,
    timestamp: Timestamp,
    model: Option<String>,
    response_model: Option<String>,
    attempt: Option<u32>,
    usage_presence: Option<UsagePresence>,
    context_window: Option<u32>,
    remaining_context_tokens: Option<u64>,
    usage: UsageReport,
}

#[derive(Debug, Serialize)]
struct ObservedCompactionAttempt {
    checkpoint_id: Option<String>,
    summary_step: Option<u32>,
    turn: u32,
    attempt: Option<u32>,
    terminal_class: Option<ApiAttemptTerminalClass>,
    timestamp: Timestamp,
    model: Option<String>,
    response_model: Option<String>,
    usage_presence: Option<UsagePresence>,
    usage: UsageReport,
}

#[expect(
    clippy::struct_field_names,
    reason = "the fields mirror the provider usage vocabulary"
)]
#[derive(Debug, Serialize)]
struct UsageReport {
    input_tokens: u64,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    output_tokens: u64,
    reasoning_tokens: Option<u64>,
    total_tokens: u64,
}

impl From<&Usage> for UsageReport {
    fn from(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_tokens: usage.input_tokens_details.cached_tokens,
            cache_write_tokens: usage.input_tokens_details.cache_write_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.output_tokens_details.reasoning_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

fn observed_measurements(
    records: &[SessionRecord],
) -> (ObservedMeasurements, BTreeMap<String, usize>) {
    let mut attempts = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for record in records {
        let SessionRecord::TurnUsage(data) = record else {
            continue;
        };
        if data.purpose != Some(TurnUsagePurpose::Compaction) {
            continue;
        }
        if let Some(checkpoint_id) = &data.compaction_id {
            let count = counts.entry(checkpoint_id.clone()).or_insert(0);
            *count = (*count).saturating_add(1);
        }
        attempts.push(compaction_attempt_report(data));
    }
    let count = attempts.len();
    let report = ObservedMeasurements {
        main_usage_after_latest_checkpoint: latest_main_usage(records),
        compaction_usage_attempts: attempts,
        compaction_usage_attempt_count: count,
        note: "observed values are provider-reported turn_usage records; attempt timing (request_ms, first_token_ms, parse_ms, total_ms) lives in the session telemetry sidecar",
    };
    (report, counts)
}

fn latest_main_usage(records: &[SessionRecord]) -> Option<ObservedMainUsage> {
    let start = records
        .iter()
        .rposition(|record| matches!(record, SessionRecord::Compaction(_)))
        .map_or(0, |index| index.saturating_add(1));
    records[start..].iter().rev().find_map(|record| {
        let SessionRecord::TurnUsage(data) = record else {
            return None;
        };
        let is_main = matches!(data.purpose, None | Some(TurnUsagePurpose::Main));
        let complete = !matches!(
            data.usage_presence,
            Some(UsagePresence::Partial | UsagePresence::Unreported)
        );
        (is_main && complete).then(|| ObservedMainUsage {
            turn: data.turn,
            timestamp: data.timestamp,
            model: data.model.clone(),
            response_model: data.response_model.clone(),
            attempt: data.attempt,
            usage_presence: data.usage_presence,
            context_window: data.context_window,
            remaining_context_tokens: data.remaining_context_tokens,
            usage: UsageReport::from(&data.usage),
        })
    })
}

fn compaction_attempt_report(data: &TurnUsageData) -> ObservedCompactionAttempt {
    ObservedCompactionAttempt {
        checkpoint_id: data.compaction_id.clone(),
        summary_step: data.summary_step,
        turn: data.turn,
        attempt: data.attempt,
        terminal_class: data.terminal_class,
        timestamp: data.timestamp,
        model: data.model.clone(),
        response_model: data.response_model.clone(),
        usage_presence: data.usage_presence,
        usage: UsageReport::from(&data.usage),
    }
}

#[derive(Debug, Serialize)]
struct RetryStateReport {
    pending_optional_retry: bool,
    last_optional_failed_before_tokens: Option<u64>,
    last_mid_task_failed_before_tokens: Option<u64>,
    optional_transient_failures: u32,
    mid_task_transient_failures: u32,
    soft_tokens: Option<u64>,
    mid_task_tokens: Option<u64>,
    optional_retry_threshold_tokens: Option<u64>,
    mid_task_retry_threshold_tokens: Option<u64>,
    retry_growth_rule: &'static str,
    next_task_retry_rule: &'static str,
}

impl RetryStateReport {
    fn build(session: &Session, resolved: Option<&ResolvedCompactionPolicy>) -> Self {
        let evidence = session.compaction_recovery_evidence();
        let soft = resolved.and_then(|policy| policy.soft_tokens);
        let mid_task = resolved.and_then(|policy| policy.mid_task_tokens);
        Self {
            pending_optional_retry: evidence.pending_optional_retry,
            last_optional_failed_before_tokens: evidence.last_optional_failed_before_tokens,
            last_mid_task_failed_before_tokens: evidence.last_mid_task_failed_before_tokens,
            optional_transient_failures: evidence.optional_transient_failures,
            mid_task_transient_failures: evidence.mid_task_transient_failures,
            soft_tokens: soft,
            mid_task_tokens: mid_task,
            optional_retry_threshold_tokens: suppression_threshold(
                evidence.last_optional_failed_before_tokens,
                soft,
                evidence.optional_transient_failures,
            ),
            mid_task_retry_threshold_tokens: suppression_threshold(
                evidence.last_mid_task_failed_before_tokens,
                mid_task,
                evidence.mid_task_transient_failures,
            ),
            retry_growth_rule: "suppressed while projected input is below before + max(line_tokens / 10, 1) * min(2^(streak - 1), 4); the streak counts consecutive timeout/provider failures and resets on non-transient outcomes",
            next_task_retry_rule: "a pending optional retry runs once before the next task's first provider request with a best-effort budget when projected input is at or above the soft line; a failed retry does not trigger another attempt on the same unchanged request",
        }
    }
}

fn suppression_threshold(
    before: Option<u64>,
    line: Option<u64>,
    transient_failures: u32,
) -> Option<u64> {
    Some(retry_suppression_threshold(
        before?,
        line?,
        transient_failures,
    ))
}

#[derive(Debug, Serialize)]
struct ProjectionReport {
    status: &'static str,
    error: Option<String>,
    checkpoint_applied: Option<bool>,
    estimated_tokens: Option<u64>,
    estimate_basis: Option<&'static str>,
    projected_item_count: Option<usize>,
    prompt_prefix_record_count: Option<usize>,
    protected_exchange_count: Option<usize>,
    retirable_exchange_count: Option<usize>,
    protected_record_count: Option<usize>,
    retirable_record_count: Option<usize>,
    image_policy: Option<ResolvedImagePolicy>,
    decisions: Vec<DecisionReport>,
    unavailable_live_state: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct DecisionReport {
    cause: &'static str,
    trigger: &'static str,
    threshold_tokens: Option<u64>,
    recovery: bool,
    applicable: bool,
    applicability_note: Option<&'static str>,
    trigger_reached: bool,
    status: &'static str,
    reason: Option<String>,
    before_tokens: Option<u64>,
    after_tokens: Option<u64>,
    reduction_tokens: Option<u64>,
    basis: Option<&'static str>,
    retired_record_count: Option<usize>,
    retained_record_count: Option<usize>,
    summary_target_tokens: Option<u64>,
}

struct ProjectionOutcome {
    report: ProjectionReport,
    error: Option<String>,
}

fn build_projection_report(
    session: &Session,
    loaded: &LoadedSettings,
    model: &ModelSummary,
    data_dir: &DataDir,
    uuid: Uuid,
) -> ProjectionOutcome {
    let latest_task_id = session
        .records
        .iter()
        .rev()
        .find_map(|record| match record {
            SessionRecord::TaskStart(task) => Some(task.task_id.clone()),
            _ => None,
        });
    let task_uuid = latest_task_id
        .as_deref()
        .and_then(|task| Uuid::parse_str(task).ok())
        .unwrap_or(Uuid::nil());
    let identity = ModelIdentity {
        model: session
            .model
            .clone()
            .or_else(|| model.provider_model.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        model_config: session.model_config.clone().or_else(|| model.name.clone()),
        reasoning_effort: None,
    };
    let seed = session.context_seed();
    let summary_lookup =
        HistoricalSummaryLookup::new(uuid.to_string(), data_dir.session_path(uuid));
    let input = ProjectionDiagnosticInput {
        seed: &seed,
        current_task_id: latest_task_id.unwrap_or_default(),
        session_id: uuid,
        task_id: task_uuid,
        model: identity,
        policy: loaded.compaction,
        context_window: model.context_window,
        supports_images: model.supports_images,
        image_policy: &loaded.images,
        summary_lookup: Some(&summary_lookup),
    };
    match compaction::projection_diagnostic(&input) {
        Ok(diagnostic) => ProjectionOutcome {
            report: projection_success(
                diagnostic.estimated_tokens,
                diagnostic.basis,
                loaded.images,
                diagnostic,
            ),
            error: None,
        },
        Err(error) => {
            let message = format!("{error:#}");
            ProjectionOutcome {
                report: projection_unavailable(Some(message.clone())),
                error: Some(message),
            }
        },
    }
}

fn projection_success(
    estimated_tokens: u64,
    basis: EstimateBasis,
    image_policy: ResolvedImagePolicy,
    diagnostic: compaction::ProjectionDiagnostic,
) -> ProjectionReport {
    ProjectionReport {
        status: "ok",
        error: None,
        checkpoint_applied: Some(diagnostic.checkpoint_applied),
        estimated_tokens: Some(estimated_tokens),
        estimate_basis: Some(basis.as_str()),
        projected_item_count: Some(diagnostic.projected_item_count),
        prompt_prefix_record_count: Some(diagnostic.prompt_prefix_records),
        protected_exchange_count: Some(diagnostic.pinned_exchange_count),
        retirable_exchange_count: Some(diagnostic.retirable_exchange_count),
        protected_record_count: Some(diagnostic.pinned_record_count),
        retirable_record_count: Some(diagnostic.retirable_record_count),
        image_policy: Some(image_policy),
        decisions: diagnostic
            .decisions
            .into_iter()
            .map(decision_report)
            .collect(),
        unavailable_live_state: UNAVAILABLE_LIVE_STATE.to_vec(),
    }
}

fn projection_unavailable(error: Option<String>) -> ProjectionReport {
    ProjectionReport {
        status: "unavailable",
        error,
        checkpoint_applied: None,
        estimated_tokens: None,
        estimate_basis: None,
        projected_item_count: None,
        prompt_prefix_record_count: None,
        protected_exchange_count: None,
        retirable_exchange_count: None,
        protected_record_count: None,
        retirable_record_count: None,
        image_policy: None,
        decisions: Vec::new(),
        unavailable_live_state: UNAVAILABLE_LIVE_STATE.to_vec(),
    }
}

fn decision_report(decision: SchedulingDecisionDiagnostic) -> DecisionReport {
    let cause = decision.cause;
    DecisionReport {
        cause: cause.as_str(),
        trigger: trigger_label(cause.trigger()),
        threshold_tokens: decision.threshold_tokens,
        recovery: cause.allows_recovery_target(),
        applicable: decision.applicable,
        applicability_note: decision.applicability_note,
        trigger_reached: decision.trigger_reached,
        status: decision.status,
        reason: decision.reason,
        before_tokens: decision.before_tokens,
        after_tokens: decision.after_tokens,
        reduction_tokens: decision.reduction_tokens,
        basis: decision.basis.map(EstimateBasis::as_str),
        retired_record_count: decision.retired_record_count,
        retained_record_count: decision.retained_record_count,
        summary_target_tokens: decision.summary_target_tokens,
    }
}

fn format_report(data: &CompactionDebugData) -> String {
    let mut output = String::from("Compaction diagnostics\n");
    format_configuration(&data.configuration, &mut output);
    format_scheduling(&data.scheduling, &mut output);
    match &data.session {
        Some(session) => format_session(session, &mut output),
        None => {
            output.push_str(
                "\nSession\n  (none; pass --session <UUID> to diagnose a stored session)\n",
            );
        },
    }
    output
}

fn format_configuration(config: &ConfigurationReport, output: &mut String) {
    output.push_str("\nConfiguration\n");
    _ = writeln!(
        output,
        "  diagnostics independent of enabled: {} (enabled={})",
        yes_no(config.diagnostics_independent_of_enabled),
        config.enabled
    );
    _ = writeln!(
        output,
        "  model: {} (source {}, provider {}, context_window {}, supports_images {})",
        text(config.model.name.as_deref()),
        text(config.model.source),
        text(config.model.provider_model.as_deref()),
        opt_number(config.model.context_window.map(u64::from)),
        yes_no(config.model.supports_images)
    );
    let backend = &config.summary_backend;
    _ = writeln!(
        output,
        "  summary backend: source={} name={} configured={} max_output_tokens={} generation_cap={} reasoning_max_tokens={} reasoning_cap_valid={} validation_error={}",
        backend.source,
        text(backend.name.as_deref()),
        yes_no(backend.configured),
        opt_number(backend.max_output_tokens.map(u64::from)),
        opt_number(backend.generation_cap.map(u64::from)),
        opt_number(backend.reasoning_max_tokens.map(u64::from)),
        opt_bool(backend.reasoning_cap_valid),
        text(backend.validation_error.as_deref())
    );
    _ = writeln!(
        output,
        "  configured: strategy={} soft_tokens={} soft_percent={} mid_task_tokens={} mid_task_percent={} retained_tokens={} summary_tokens={} summary_timeout_secs={}",
        config.configured.strategy,
        opt_number(config.configured.soft_tokens),
        opt_number(config.configured.soft_percent.map(u64::from)),
        opt_number(config.configured.mid_task_tokens),
        opt_number(config.configured.mid_task_percent.map(u64::from)),
        config.configured.retained_tokens,
        config.configured.summary_tokens,
        config.configured.summary_timeout_secs
    );
    _ = writeln!(
        output,
        "  summarizer: model={} profile={} reasoning_effort={} summary_instructions_file={}",
        text(config.configured.summarizer_model.as_deref()),
        text(config.configured.summarizer_profile.as_deref()),
        text(config.configured.summarizer_reasoning_effort.as_deref()),
        text(config.configured.summary_instructions_file.as_deref())
    );
    format_effective_policy(config, output);
    format_strategy(config, output);
    format_defaults_and_limits(config, output);
}

fn format_effective_policy(config: &ConfigurationReport, output: &mut String) {
    match (&config.effective, &config.validation_error) {
        (Some(effective), _) => {
            _ = writeln!(
                output,
                "  effective: window={} soft={} mid_task={} safety={} preferred_target={} recovery_target={} retained={} summary={} timeout={}s best_effort_timeout={}s",
                opt_number(effective.context_window.map(u64::from)),
                opt_number(effective.soft_tokens),
                opt_number(effective.mid_task_tokens),
                opt_number(effective.safety_tokens),
                opt_number(effective.preferred_target_tokens),
                opt_number(effective.recovery_target_tokens),
                effective.retained_tokens,
                effective.summary_tokens,
                effective.summary_timeout_secs,
                effective.best_effort_timeout_secs
            );
        },
        (None, Some(error)) => {
            _ = writeln!(output, "  effective: invalid ({error})");
        },
        (None, None) => output.push_str("  effective: unavailable\n"),
    }
    if let Some(effective) = &config.effective
        && effective.context_window.is_none()
    {
        output.push_str("  effective window: unavailable (no context window configured)\n");
    }
}

fn format_strategy(config: &ConfigurationReport, output: &mut String) {
    _ = writeln!(
        output,
        "  strategy: configured={} static_resolution={} strategy_fallback={} separate_summarizer_configured={}",
        config.strategy.configured,
        config.strategy.static_resolution,
        config.strategy.strategy_fallback,
        config.strategy.separate_summarizer_configured
    );
    for rule in &config.strategy.compatibility_rules {
        _ = writeln!(output, "    - {rule}");
    }
    output.push_str("  runtime checks:\n");
    for check in &config.strategy.runtime_checks {
        _ = writeln!(output, "    - {check}");
    }
}

fn format_defaults_and_limits(config: &ConfigurationReport, output: &mut String) {
    let defaults = &config.defaults;
    _ = writeln!(
        output,
        "  defaults: soft={}% capped at {}, mid_task={}%, safety_headroom={}%, retained={}, summary={}, timeout={}s, best_effort_divisor={}",
        defaults.soft_percent,
        defaults.soft_ceiling_tokens,
        defaults.mid_task_percent,
        defaults.safety_headroom_percent,
        defaults.retained_tokens,
        defaults.summary_tokens,
        defaults.summary_timeout_secs,
        defaults.best_effort_timeout_divisor
    );
    let limits = &config.limits;
    let reservation = limits
        .summary_reservation_bytes
        .map_or_else(|| "unknown".to_string(), |bytes| bytes.to_string());
    _ = writeln!(
        output,
        "  limits: requests={} attempts_per_batch={} best_effort_attempts={} over_budget_corrections={} min_reduction_divisor={} summary_output_cap={} prompt_bytes={} reservation_bytes={} checkpoint_bytes={} reason_bytes={} safety_rounds={} retry_growth_divisor={} max_transient_growth_multiplier={}",
        limits.max_summary_requests,
        limits.summary_attempts_per_batch,
        limits.best_effort_attempts_per_batch,
        limits.max_over_budget_corrections,
        limits.min_reduction_divisor,
        limits.max_summary_output_tokens,
        limits.max_summary_prompt_bytes,
        reservation,
        limits.max_checkpoint_record_bytes,
        limits.max_compaction_reason_bytes,
        limits.max_safety_rounds,
        limits.retry_growth_divisor,
        limits.max_transient_retry_growth_multiplier
    );
    _ = writeln!(
        output,
        "  legacy aliases: soft={} mid_task={} ({})",
        config.legacy_aliases.soft.join("|"),
        config.legacy_aliases.mid_task.join("|"),
        config.legacy_aliases.precedence
    );
}

fn format_scheduling(scheduling: &SchedulingReport, output: &mut String) {
    output.push_str("\nScheduling points\n");
    for point in &scheduling.points {
        _ = writeln!(
            output,
            "  {} ({})",
            point.cause.unwrap_or("manual_checkpoint"),
            point.trigger
        );
        _ = writeln!(
            output,
            "    threshold={} recovery_target={}",
            opt_number(point.threshold_tokens),
            opt_number(point.recovery_target_tokens)
        );
        _ = writeln!(output, "    when: {}", point.when);
        _ = writeln!(output, "    condition: {}", point.condition);
        _ = writeln!(output, "    budget: {}", point.budget);
        _ = writeln!(output, "    strategy: {}", point.strategy);
        _ = writeln!(output, "    failure: {}", point.failure_decision);
        _ = writeln!(output, "    suppression: {}", point.retry_suppression);
        _ = writeln!(output, "    continuation: {}", point.client_continuation);
        _ = writeln!(output, "    cancellation: {}", point.cancellation);
    }
    format_scheduling_rules(scheduling, output);
}

fn format_scheduling_rules(scheduling: &SchedulingReport, output: &mut String) {
    let headroom = &scheduling.recovery_headroom;
    output.push_str("\n  recovery headroom and targets\n");
    _ = writeln!(
        output,
        "    safety={} preferred={} recovery={} best_effort_timeout={}s",
        opt_number(headroom.safety_tokens),
        opt_number(headroom.preferred_target_tokens),
        opt_number(headroom.recovery_target_tokens),
        opt_number(headroom.best_effort_timeout_secs)
    );
    _ = writeln!(output, "    {}", headroom.safety_rule);
    _ = writeln!(output, "    {}", headroom.soft_default_rule);
    _ = writeln!(output, "    {}", headroom.mid_task_default_rule);
    _ = writeln!(output, "    {}", headroom.preferred_target_rule);
    _ = writeln!(output, "    {}", headroom.recovery_target_rule);
    _ = writeln!(output, "    {}", headroom.retained_clamp_rule);
    _ = writeln!(output, "    {}", headroom.summary_clamp_rule);

    let retry = &scheduling.retry_suppression;
    output.push_str("\n  retry suppression and next-task retry\n");
    _ = writeln!(
        output,
        "    optional_line={} mid_task_line={} optional_growth={} mid_task_growth={} optional_max_growth={} mid_task_max_growth={} max_transient_multiplier={}",
        opt_number(retry.optional_line_tokens),
        opt_number(retry.mid_task_line_tokens),
        opt_number(retry.optional_growth_tokens),
        opt_number(retry.mid_task_growth_tokens),
        opt_number(retry.optional_max_growth_tokens),
        opt_number(retry.mid_task_max_growth_tokens),
        retry.max_transient_retry_growth_multiplier
    );
    _ = writeln!(output, "    {}", retry.growth_rule);
    _ = writeln!(output, "    {}", retry.transient_failure_rule);
    _ = writeln!(output, "    {}", retry.reset_rule);
    _ = writeln!(output, "    {}", retry.next_task_retry);
    _ = writeln!(output, "    {}", retry.persisted_evidence);

    let no_fit = &scheduling.no_fit_and_no_op;
    output.push_str("\n  no_op and no_fit\n");
    _ = writeln!(output, "    no_op: {}", no_fit.no_op);
    _ = writeln!(output, "    no_fit: {}", no_fit.no_fit);
    _ = writeln!(output, "    {}", no_fit.minimum_reduction);
    _ = writeln!(output, "    {}", no_fit.all_pinned);
    _ = writeln!(output, "    {}", no_fit.recovery_fallback);

    output.push_str("\n  automatic continuation versus safe stop\n");
    for rule in &scheduling.automatic_continuation_vs_safe_stop {
        _ = writeln!(output, "    {}: {}", rule.situation, rule.outcome);
    }
}

fn format_session(session: &SessionReport, output: &mut String) {
    _ = writeln!(output, "\nSession {}", session.session_id);
    _ = writeln!(
        output,
        "  recorded model: {} ({})",
        text(session.recorded_model.as_deref()),
        text(session.recorded_model_config.as_deref())
    );
    _ = writeln!(
        output,
        "  payload hydration: attempted={} hydrated={} error={}",
        yes_no(session.hydration.attempted),
        yes_no(session.hydration.hydrated),
        none_text(session.hydration.error.as_deref())
    );
    output.push_str("  compaction operations\n");
    if session.operations.is_empty() {
        output.push_str("    (none)\n");
    }
    for operation in &session.operations {
        format_operation(operation, output);
    }
    format_observed(&session.observed, output);
    format_retry_state(&session.retry_state, output);
    format_projection(&session.projection, output);
    output.push_str("  unavailable live state\n");
    for item in &session.unavailable_live_state {
        _ = writeln!(output, "    - {item}");
    }
}

fn format_operation(operation: &OperationReport, output: &mut String) {
    _ = writeln!(
        output,
        "    {} [{}] start={} checkpoint={} end={} observed_summary_attempts={}",
        operation.checkpoint_id,
        operation.status,
        yes_no(operation.start_present),
        yes_no(operation.checkpoint_present),
        yes_no(operation.end_present),
        operation.observed_compaction_usage_attempts
    );
    _ = writeln!(
        output,
        "      trigger={} cause={} strategy={} fallback={}",
        opt_text(operation.trigger.map(trigger_label)),
        opt_text(operation.cause.map(CompactionCause::as_str)),
        opt_text(operation.strategy.map(EffectiveCompactionStrategy::as_str)),
        opt_bool(operation.strategy_fallback)
    );
    _ = writeln!(
        output,
        "      estimate: before={} after={} reduction={} basis={} context_window={}",
        opt_number(operation.estimated_before_tokens),
        opt_number(operation.estimated_after_tokens),
        opt_number(operation.estimated_reduction_tokens),
        opt_text(operation.basis.map(EstimateBasis::as_str)),
        opt_number(operation.context_window.map(u64::from))
    );
    _ = writeln!(
        output,
        "      counts: retired={} retained={} summary_target={} estimated_summary={} instruction_version={}",
        opt_number(operation.retired_count.map(|value| value as u64)),
        opt_number(operation.retained_count.map(|value| value as u64)),
        opt_number(operation.summary_target_tokens),
        opt_number(operation.estimated_summary_tokens),
        opt_number(operation.summary_instruction_version.map(u64::from))
    );
    _ = writeln!(
        output,
        "      instructions: source={} sha256={}",
        instruction_source_label(operation.summary_instruction_provenance.as_ref()),
        instruction_sha256_label(operation.summary_instruction_provenance.as_ref())
    );
    _ = writeln!(
        output,
        "      timing: elapsed_ms={} wall_elapsed_ms={} summary_time_ms={}",
        opt_number(operation.elapsed_ms),
        opt_number(operation.wall_elapsed_ms),
        opt_number(operation.summary_time_ms)
    );
    _ = writeln!(
        output,
        "      failure: class={} reason={}",
        opt_text(operation.failure_class.map(failure_class_label)),
        none_text(operation.reason.as_deref())
    );
    format_summary_usage(operation.summary_usage.as_ref(), output);
}

fn instruction_source_label(provenance: Option<&SummaryInstructionProvenance>) -> &'static str {
    provenance.map_or("unknown", |provenance| provenance.source.as_str())
}

fn instruction_sha256_label(provenance: Option<&SummaryInstructionProvenance>) -> &str {
    provenance.map_or("unknown", |provenance| {
        provenance.sha256().unwrap_or("none")
    })
}

const fn failure_class_label(class: SummaryFailureClass) -> &'static str {
    match class {
        SummaryFailureClass::Timeout => "timeout",
        SummaryFailureClass::ProviderError => "provider_error",
        SummaryFailureClass::ToolCallMarkup => "tool_call_markup",
        SummaryFailureClass::OverBudget => "over_budget",
        SummaryFailureClass::Incomplete => "incomplete",
        SummaryFailureClass::Unsupported => "unsupported",
        SummaryFailureClass::LimitExceeded => "limit_exceeded",
        SummaryFailureClass::Other => "other",
    }
}

fn format_summary_usage(usage: Option<&SummaryUsageReport>, output: &mut String) {
    let Some(usage) = usage else {
        output.push_str("      summary_usage: unavailable\n");
        return;
    };
    _ = writeln!(
        output,
        "      summary_usage: input={} cached={} ({}) output={} reasoning={} ({}) visible={} total={}",
        usage.input_tokens,
        usage.cached_tokens,
        presence_label(usage.cached_tokens_reported),
        usage.output_tokens,
        usage.reasoning_tokens,
        presence_label(usage.reasoning_tokens_reported),
        usage.summary_visible_tokens,
        usage.total_tokens
    );
}

fn format_observed(observed: &ObservedMeasurements, output: &mut String) {
    output.push_str("  observed measurements\n");
    match &observed.main_usage_after_latest_checkpoint {
        Some(main) => {
            _ = writeln!(
                output,
                "    main usage after latest checkpoint: turn={} model={} presence={} context_window={} remaining={}",
                main.turn,
                text(main.model.as_deref()),
                presence_value_label(main.usage_presence),
                opt_number(main.context_window.map(u64::from)),
                opt_number(main.remaining_context_tokens)
            );
            format_usage_fields(&main.usage, output);
        },
        None => output.push_str("    main usage after latest checkpoint: (none observed)\n"),
    }
    _ = writeln!(
        output,
        "    compaction-purpose turn_usage attempts: {}",
        observed.compaction_usage_attempt_count
    );
    for attempt in &observed.compaction_usage_attempts {
        _ = writeln!(
            output,
            "      checkpoint={} step={} turn={} attempt={} terminal={} presence={} model={}",
            text(attempt.checkpoint_id.as_deref()),
            opt_number(attempt.summary_step.map(u64::from)),
            attempt.turn,
            opt_number(attempt.attempt.map(u64::from)),
            opt_text(attempt.terminal_class.map(terminal_class_label)),
            presence_value_label(attempt.usage_presence),
            text(attempt.model.as_deref())
        );
        format_usage_fields(&attempt.usage, output);
    }
    _ = writeln!(output, "    note: {}", observed.note);
}

fn format_usage_fields(usage: &UsageReport, output: &mut String) {
    _ = writeln!(
        output,
        "      usage: input={} cached={} cache_write={} output={} reasoning={} total={}",
        usage.input_tokens,
        detail_label(usage.cached_tokens),
        detail_label(usage.cache_write_tokens),
        usage.output_tokens,
        detail_label(usage.reasoning_tokens),
        usage.total_tokens
    );
}

const fn terminal_class_label(class: ApiAttemptTerminalClass) -> &'static str {
    match class {
        ApiAttemptTerminalClass::Completed => "completed",
        ApiAttemptTerminalClass::Timeout => "timeout",
        ApiAttemptTerminalClass::Cancelled => "cancelled",
        ApiAttemptTerminalClass::Transport => "transport",
        ApiAttemptTerminalClass::Http => "http",
        ApiAttemptTerminalClass::BodyParse => "body_parse",
        ApiAttemptTerminalClass::ResponseFailed => "response_failed",
    }
}

fn format_retry_state(retry: &RetryStateReport, output: &mut String) {
    output.push_str("  retry state\n");
    _ = writeln!(
        output,
        "    pending_optional_retry={} last_optional_failed_before={} last_mid_task_failed_before={}",
        retry.pending_optional_retry,
        opt_number(retry.last_optional_failed_before_tokens),
        opt_number(retry.last_mid_task_failed_before_tokens)
    );
    _ = writeln!(
        output,
        "    optional_transient_failures={} mid_task_transient_failures={}",
        retry.optional_transient_failures, retry.mid_task_transient_failures
    );
    _ = writeln!(
        output,
        "    soft={} mid_task={} optional_retry_threshold={} mid_task_retry_threshold={}",
        opt_number(retry.soft_tokens),
        opt_number(retry.mid_task_tokens),
        opt_number(retry.optional_retry_threshold_tokens),
        opt_number(retry.mid_task_retry_threshold_tokens)
    );
    _ = writeln!(output, "    {}", retry.retry_growth_rule);
    _ = writeln!(output, "    {}", retry.next_task_retry_rule);
}

fn format_projection(projection: &ProjectionReport, output: &mut String) {
    output.push_str("  current projection\n");
    _ = writeln!(output, "    status={}", projection.status);
    if let Some(error) = &projection.error {
        _ = writeln!(output, "    error={error}");
    }
    if projection.status == "ok" {
        _ = writeln!(
            output,
            "    estimated_tokens={} basis={} projected_items={} checkpoint_applied={}",
            opt_number(projection.estimated_tokens),
            opt_text(projection.estimate_basis),
            opt_number(projection.projected_item_count.map(|value| value as u64)),
            opt_bool(projection.checkpoint_applied)
        );
        _ = writeln!(
            output,
            "    prompt_prefix_records={} protected={} exchanges/{} records retirable={} exchanges/{} records",
            opt_number(
                projection
                    .prompt_prefix_record_count
                    .map(|value| value as u64)
            ),
            opt_number(
                projection
                    .protected_exchange_count
                    .map(|value| value as u64)
            ),
            opt_number(projection.protected_record_count.map(|value| value as u64)),
            opt_number(
                projection
                    .retirable_exchange_count
                    .map(|value| value as u64)
            ),
            opt_number(projection.retirable_record_count.map(|value| value as u64))
        );
        if let Some(policy) = projection.image_policy {
            _ = writeln!(
                output,
                "    image_budget: max_images={} max_bytes={} max_pixels={}",
                policy.max_images, policy.max_bytes, policy.max_pixels
            );
        }
        for decision in &projection.decisions {
            format_decision(decision, output);
        }
    }
    output.push_str("    unavailable live state for projection:\n");
    for item in &projection.unavailable_live_state {
        _ = writeln!(output, "      - {item}");
    }
}

fn format_decision(decision: &DecisionReport, output: &mut String) {
    _ = writeln!(
        output,
        "      {} ({}) status={} applicable={} trigger_reached={} before={} after={} reduction={} basis={} retired={} retained={} summary_target={}",
        decision.cause,
        decision.trigger,
        decision.status,
        decision.applicable,
        decision.trigger_reached,
        opt_number(decision.before_tokens),
        opt_number(decision.after_tokens),
        opt_number(decision.reduction_tokens),
        opt_text(decision.basis),
        opt_number(decision.retired_record_count.map(|value| value as u64)),
        opt_number(decision.retained_record_count.map(|value| value as u64)),
        opt_number(decision.summary_target_tokens)
    );
    if let Some(note) = decision.applicability_note {
        _ = writeln!(output, "        note: {note}");
    }
    if let Some(reason) = &decision.reason {
        _ = writeln!(output, "        reason: {reason}");
    }
}

fn text(value: Option<&str>) -> &str {
    value.unwrap_or("unset")
}

fn none_text(value: Option<&str>) -> &str {
    value.unwrap_or("none")
}

fn opt_text(value: Option<&'static str>) -> &'static str {
    value.unwrap_or("unknown")
}

fn opt_number(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| value.to_string())
}

const fn opt_bool(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

const fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

const fn presence_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "reported",
        Some(false) => "unreported",
        None => "unknown",
    }
}

const fn presence_value_label(value: Option<UsagePresence>) -> &'static str {
    match value {
        Some(UsagePresence::Complete) => "complete",
        Some(UsagePresence::Partial) => "partial",
        Some(UsagePresence::Unreported) => "unreported",
        None => "unknown",
    }
}

fn detail_label(value: Option<u64>) -> String {
    value.map_or_else(|| "unreported".to_string(), |value| value.to_string())
}
