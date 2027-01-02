use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;

use crate::clients::agent::compaction::InvocationCompactionState;
use crate::clients::agent::invocation::{
    CorrectionOutcome, InvocationState, TurnMode, TurnRecovery,
};
use crate::clients::agent::stream::MessageDeltaSink;
use crate::clients::agent::{Agent, RequestCapture, TurnResult, record_turn_usage};
use crate::clients::agent_runner::AttemptState;
use crate::clients::agent_state::{CallReplay, RecordProvenance, accumulate_usage};
use crate::clients::backend::FinalOutputConstraint;
use crate::clients::compaction::{MeasuredInput, MeasuredSurface};
use crate::clients::image_budget::{ImagePlanEntry, plan_prompt_images, prune_request_with_plan};
use crate::clients::provider_edge::TurnRequest;
use crate::clients::provider_stream::ProviderStreamSink;
use crate::clients::retry::{RequestOverrides, RetryReason, RetryStatus};
use crate::clients::subagent::SpawnScope;
use crate::clients::termination::{
    self, ContextPressure, IntendedLimits, TerminationVerdict, TurnEvidence,
};
use crate::clients::tool_output::HOOK_CONTEXT_MARKER;
use crate::clients::tools::{
    ScheduledToolCall, Tool, ToolError, ToolRegistry, ToolResult, argument_compensation_events,
    read_extract_path, schedule_tool_calls,
};
use crate::concurrency::MAX_CONCURRENT_AGENT_OPERATIONS;
use crate::config::model::ResolvedModelConfig;
use crate::config::output_schema::{OutputSchema, OutputSchemaError};
use crate::hooks::{HookRunner, ToolHookPlan};
use crate::session_telemetry::{
    AgentRunnerTelemetryEvent, CompensationEventTelemetry, CompensationKind,
    RetryScheduledTelemetry, ToolCallTelemetry,
};
use crate::types::compaction::{MessageOrigin, SkillRead};
use crate::types::session::MessageData;
use crate::types::{
    ConversationItem, CutOffError, ImagePart, LimitExceededError, ReplaySafety, Role,
    SessionRecord, StreamRecord,
};

/// Maximum pending subagent completion notifications delivered before one
/// provider request; the rest stay queued for the next request boundary.
const MAX_COMPLETION_NOTIFICATIONS_PER_REQUEST: usize = 8;

/// The `max_turns` settings key.
const LIMIT_MAX_TURNS: &str = "max_turns";

/// The `max_tool_calls` settings key.
const LIMIT_MAX_TOOL_CALLS: &str = "max_tool_calls";

pub(super) const SEMANTIC_RECOVERY_PROMPT: &str = "Your previous response ended before providing a final \
answer. Continue from the existing conversation and provide the final answer now. Do not repeat \
completed tool calls or redo completed work.";

/// Maximum number of schema-validated responses for one reused request: the
/// initial response plus one schema-correction follow-up.
const MAX_REUSE_SCHEMA_ATTEMPTS: u32 = 2;

type FunctionCall = (String, String, String);

/// What one reused response asks the reuse loop to do next.
enum ReusedNext {
    Finished(String),
    FollowUp(Vec<u8>),
}

struct TurnContext<'a> {
    state: &'a mut InvocationState,
    provider_turn_start: usize,
    invocation_start: usize,
    verdict: &'a TerminationVerdict,
}

#[derive(Debug, Clone)]
struct ToolRunResult {
    call_id: String,
    output: String,
    /// Inline images returned by the tool, empty for text-only results.
    images: Vec<ImagePart>,
    /// Known-skill instructions observed on every successful read, including
    /// rereads after the activation telemetry was already emitted.
    skill_read: Option<SkillRead>,
    skill_activation: Option<SkillActivation>,
    /// Directory entered by a successful call, used for scoped `AGENTS.md`
    /// discovery after the batch's tool outputs are recorded.
    scope: Option<PathBuf>,
    telemetry: ToolCallTelemetry,
    compensation_events: Vec<CompensationEventTelemetry>,
    permission_denials: Vec<String>,
}

/// Result of checking whether a Read tool call targeted a known skill path.
#[derive(Debug, Clone)]
struct SkillActivation {
    name: String,
    path: PathBuf,
}

/// The permission-denial label for a judge compensation event, when the event
/// records a denied command (#123).
///
/// A `block` verdict carries its verdict code (`block:<code>` in `detail`) and
/// a fail-closed denial carries its failure class. `warn` and `allow` verdicts,
/// bypasses, and allowlist-overridden blocks are not denials --- the command
/// ran --- so they map to `None`. This keeps the `task_complete` denials
/// distinct from hook denials (`{name}({call_id}): blocked by hook`) while
/// carrying the same stable code the telemetry `compensation` record uses.
pub(super) fn judge_denial_label(event: &CompensationEventTelemetry) -> Option<String> {
    match event.kind {
        CompensationKind::JudgeVerdict => {
            if event.overridden == Some(true) {
                return None;
            }
            let detail = event.detail.as_deref()?;
            if let Some(code) = detail.strip_prefix("block:") {
                return Some(format!("judge block: {code}"));
            }
            (detail == "block").then(|| "judge block".to_string())
        },
        CompensationKind::JudgeFailClosed => {
            let class = event.detail.as_deref()?;
            Some(format!("judge fail-closed: {class}"))
        },
        _ => None,
    }
}

/// Build a synchronous error `ToolRunResult` (no tool execution, immediate).
fn immediate_tool_error_result(
    name: &str,
    call_id: &str,
    output: String,
    turn_index: u32,
) -> ToolRunResult {
    let now = crate::types::Timestamp::now();
    ToolRunResult {
        telemetry: ToolCallTelemetry {
            turn_index,
            call_id: (!call_id.is_empty()).then(|| call_id.to_string()),
            name: name.to_string(),
            duration_ms: 0,
            started_at: Some(now),
            completed_at: Some(now),
            output_bytes: output.len(),
            was_error: true,
        },
        call_id: call_id.to_string(),
        output,
        images: Vec::new(),
        skill_read: None,
        skill_activation: None,
        scope: None,
        compensation_events: Vec::new(),
        permission_denials: Vec::new(),
    }
}

impl Agent {
    /// Log the remaining context-window budget after a completed turn, when a
    /// window is configured. Factored into its own method so context accounting
    /// stays separate from the main turn-control flow.
    pub(super) fn log_context_budget(&self) {
        if let Some(remaining) = self.context_remaining_tokens() {
            tracing::info!(
                target: "cake",
                turn = self.turn_count,
                window = self.context_window(),
                context_tokens = self.last_usage().map(|usage| usage.input_tokens),
                remaining_context_tokens = remaining,
                "Context window budget remaining after turn"
            );
        }
    }

    /// Sends a text-only message and runs the agent loop until completion.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails, the response cannot be parsed,
    /// or a tool execution fails critically.
    pub async fn send(&mut self, content: String) -> anyhow::Result<String> {
        self.send_with_images(content, Vec::new()).await
    }

    /// Sends a message with optional image attachments and runs the agent loop
    /// until completion.
    ///
    /// The images join the user message before the first request, so they follow
    /// the same persistence, stream, and request-budget path as any other
    /// message image.
    ///
    /// # Errors
    ///
    /// Returns an error if the API request fails, the response cannot be parsed,
    /// or a tool execution fails critically.
    pub async fn send_with_images(
        &mut self,
        content: String,
        images: Vec<ImagePart>,
    ) -> anyhow::Result<String> {
        self.scoped_agents_loaded.clear();
        let invocation_start = self.conversation.history().len();
        let task_id = self.task_id.to_string();
        let (content, images) = self.prepare_prompt_delivery(content, images)?;
        let user_item = self
            .conversation
            .push_user_message(content, Some(&task_id), images);
        self.stream_item(&user_item)?;
        self.begin_title_generation(&user_item);
        self.compaction_anchors = Some(super::compaction::TaskAnchors::new(
            invocation_start,
            invocation_start,
        ));
        let mut compaction = super::compaction::InvocationCompactionState::new(
            invocation_start,
            invocation_start,
            task_id,
        );

        let mut state = InvocationState::new();

        loop {
            self.enforce_limits(0, invocation_start)?;

            self.prepare_next_request(state.turn_mode(), &mut compaction)
                .await?;

            let provider_turn_start = self.conversation.history().len();
            let (turn, verdict) = self
                .complete_turn_with_pressure_recovery(&mut state, &compaction)
                .await?;
            let TurnResult {
                items,
                consumed_sources,
                streamed_text,
                streamed_message_ids,
                ..
            } = turn;

            self.conversation.mark_images_consumed(&consumed_sources);

            let function_calls = self.process_completed_turn(items, state.turn_mode())?;
            let turn_context = TurnContext {
                state: &mut state,
                provider_turn_start,
                invocation_start,
                verdict: &verdict,
            };
            if let Some(document) = self
                .process_turn(
                    function_calls,
                    turn_context,
                    streamed_text,
                    &streamed_message_ids,
                )
                .await?
            {
                self.refresh_request_capture();
                return Ok(document);
            }
        }
    }

    /// Refresh MCP tools, deliver pending subagent completions, and compact
    /// before the next provider request.
    async fn prepare_next_request(
        &mut self,
        turn_mode: TurnMode,
        compaction: &mut InvocationCompactionState,
    ) -> anyhow::Result<()> {
        self.refresh_changed_mcp_tools().await;
        self.deliver_subagent_completions()?;
        self.maybe_compact_before_request(turn_mode, compaction)
            .await
    }

    /// Append pending subagent completion notifications before the next
    /// provider request.
    ///
    /// Delivery is bounded per request boundary and consumes each notification
    /// once; the full retained result stays available through
    /// `SubagentSession wait`. Child agents never receive parent notifications.
    fn deliver_subagent_completions(&mut self) -> anyhow::Result<()> {
        if self.depth > 0 {
            return Ok(());
        }
        let Some(supervisor) = self.subagent_supervisor.as_ref() else {
            return Ok(());
        };
        let Some(runtime) = supervisor.runtime() else {
            return Ok(());
        };
        let notifications = runtime.take_pending_notifications(
            supervisor.parent_session_id(),
            MAX_COMPLETION_NOTIFICATIONS_PER_REQUEST,
        );
        for notification in notifications {
            let task_id = self.task_id.to_string();
            let content = notification.render();
            let item = self
                .conversation
                .append_agent_notification(content.clone(), Some(&task_id));
            let timestamp = match &item {
                ConversationItem::Message { timestamp, .. } => *timestamp,
                _ => None,
            };
            self.stream_record(StreamRecord::Message(MessageData {
                role: Role::Developer,
                content,
                id: None,
                status: None,
                timestamp,
                images: Vec::new(),
                undelivered: false,
                origin: Some(MessageOrigin::Agent),
            }))?;
        }
        Ok(())
    }

    /// Plan an incoming prompt before it enters conversation history.
    ///
    /// A prompt whose attachments cannot be delivered is recorded as audit-only
    /// and never appended. The returned content and images are unchanged when
    /// delivery is possible.
    fn prepare_prompt_delivery(
        &mut self,
        content: String,
        images: Vec<ImagePart>,
    ) -> anyhow::Result<(String, Vec<ImagePart>)> {
        let Err(error) = self.ensure_prompt_images_deliverable(&images) else {
            return Ok((content, images));
        };
        self.record_undelivered_prompt(content, images)
            .map_err(|write_error| write_error.context(error.to_string()))?;
        Err(error)
    }

    /// Fail before appending a prompt whose images the normal request
    /// projection would omit.
    ///
    /// Admission plans the projected history at acceptance time. Queued work,
    /// tool images from earlier tasks, or an active checkpoint can still consume
    /// the budget before this task starts, so plan the exact history plus these
    /// trailing prompt images first. A prompt that cannot be delivered is
    /// recorded as an audit-only message and never enters conversation history.
    fn ensure_prompt_images_deliverable(&self, images: &[ImagePart]) -> anyhow::Result<()> {
        if images.is_empty() {
            return Ok(());
        }
        let history = self.conversation.request_context(
            self.tool_projection_available(TurnMode::Normal),
            self.summary_lookup.as_ref(),
        );
        let plan = plan_prompt_images(&history, images, &self.image_policy)?;
        let total = plan.entries.len();
        anyhow::ensure!(
            total >= images.len(),
            "prompt image plan has {total} slots for {} attached images",
            images.len()
        );
        let start = total - images.len();
        for (offset, entry) in plan.entries.iter().enumerate().skip(start) {
            if let ImagePlanEntry::Omit { reason, .. } = entry {
                let record = &plan.report.images[offset];
                anyhow::bail!(
                    "prompt image {} ({}) cannot be delivered: it would be omitted from the request ({reason}) because the conversation's image budget is full; the prompt is recorded as undelivered and was not added to model history; compact the session or retry with fewer images",
                    offset - start + 1,
                    record.media_type
                );
            }
        }
        Ok(())
    }

    fn record_undelivered_prompt(
        &mut self,
        content: String,
        images: Vec<ImagePart>,
    ) -> anyhow::Result<()> {
        self.stream_record(StreamRecord::Message(MessageData {
            role: Role::User,
            content,
            id: None,
            status: None,
            timestamp: Some(crate::types::Timestamp::now()),
            images,
            undelivered: true,
            origin: None,
        }))
    }

    /// Send one prebuilt request body for exact request reuse.
    ///
    /// This path never executes tools. A returned tool call is an error, not a
    /// dispatch, whatever `tool_choice` the captured request carries. A
    /// successful response with no final assistant message receives one
    /// semantic continuation unless the provider reported terminal completion,
    /// refusal, or content filtering. A final message that fails output-schema
    /// validation receives one schema-correction follow-up before the failure
    /// is reported.
    pub async fn send_reused(&mut self, mut request: Vec<u8>) -> anyhow::Result<String> {
        let mut continuation_used = false;
        let mut schema_attempts: u32 = 0;
        loop {
            let turn = self.run_reused_attempt(request.clone()).await?;
            match self.reused_next_request(
                &request,
                &turn,
                &mut continuation_used,
                &mut schema_attempts,
            )? {
                ReusedNext::Finished(document) => return Ok(document),
                ReusedNext::FollowUp(next) => request = next,
            }
        }
    }

    fn reused_next_request(
        &self,
        request: &[u8],
        turn: &TurnResult,
        continuation_used: &mut bool,
        schema_attempts: &mut u32,
    ) -> anyhow::Result<ReusedNext> {
        let verdict = termination::classify(
            self.intended_limits(),
            TurnEvidence::Response {
                termination: turn.termination.as_ref(),
                usage: turn.usage,
            },
        );
        if let Some(pressure) = verdict.pressure {
            return Err(context_pressure_error(self.session_id, pressure).into());
        }
        if let Some(message) = Self::reused_assistant_messages(turn).next_back()
            && !verdict.marks_incomplete()
        {
            *schema_attempts = (*schema_attempts).saturating_add(1);
            return self.reused_schema_step(request, message, *schema_attempts);
        }
        if *continuation_used || !verdict.allows_semantic_continuation() {
            anyhow::bail!("Reused request returned no final assistant message");
        }
        *continuation_used = true;
        let partials = Self::reused_assistant_messages(turn).collect::<Vec<_>>();
        Ok(ReusedNext::FollowUp(self.reused_follow_up(
            request,
            &partials,
            SEMANTIC_RECOVERY_PROMPT,
            "semantic continuation",
        )?))
    }

    fn reused_schema_step(
        &self,
        request: &[u8],
        message: &str,
        schema_attempts: u32,
    ) -> anyhow::Result<ReusedNext> {
        match Self::validate_reused_output(self.output_schema.as_deref(), message, schema_attempts)
        {
            Ok(document) => Ok(ReusedNext::Finished(document)),
            Err(OutputSchemaError::Unsatisfied { detail, .. })
                if schema_attempts < MAX_REUSE_SCHEMA_ATTEMPTS =>
            {
                Ok(ReusedNext::FollowUp(self.reused_follow_up(
                    request,
                    &[message],
                    &schema_correction_instruction(&detail),
                    "schema correction",
                )?))
            },
            Err(error) => Err(error.into()),
        }
    }

    async fn run_reused_attempt(&mut self, request: Vec<u8>) -> anyhow::Result<TurnResult> {
        let turn = self
            .runner
            .fixed_turn(&self.config, self.session_id, request)
            .await?;
        self.turn_count = self.turn_count.saturating_add(1);
        if let Some(reported) = turn.usage {
            accumulate_usage(&mut self.total_usage, Some(&reported.usage));
            self.last_usage = Some(reported.usage);
        }
        if turn
            .items
            .iter()
            .any(|item| matches!(item, ConversationItem::FunctionCall { .. }))
        {
            anyhow::bail!(
                "Reused request returned a tool call; refusing to execute it. The request capture may be incompatible."
            );
        }
        Ok(turn)
    }

    fn reused_assistant_messages(turn: &TurnResult) -> impl DoubleEndedIterator<Item = &str> {
        turn.items.iter().filter_map(|item| match item {
            ConversationItem::Message {
                role: Role::Assistant,
                content,
                ..
            } if !content.trim().is_empty() => Some(content.as_str()),
            _ => None,
        })
    }

    fn reused_follow_up(
        &self,
        request: &[u8],
        partials: &[&str],
        instruction: &str,
        kind: &str,
    ) -> anyhow::Result<Vec<u8>> {
        crate::clients::request_body::append_continuation(
            request,
            self.config.model_config.api_type.as_str(),
            partials.iter().copied(),
            instruction,
        )
        .map_err(|detail| anyhow::anyhow!("Reused request could not append a {kind}: {detail}"))
    }

    fn validate_reused_output(
        schema: Option<&OutputSchema>,
        message: &str,
        attempts: u32,
    ) -> Result<String, OutputSchemaError> {
        let Some(schema) = schema else {
            return Ok(message.to_owned());
        };
        validate_final_message(schema, message)
            .map_err(|detail| OutputSchemaError::Unsatisfied { attempts, detail })
    }

    /// Project the live conversation exactly as the coming turn will send it,
    /// including the active checkpoint, tool-output projection, and image plan.
    pub(super) fn live_request_history(
        &self,
        turn_mode: TurnMode,
    ) -> anyhow::Result<Cow<'_, [ConversationItem]>> {
        let history = self.conversation.request_context(
            self.tool_projection_available(turn_mode),
            self.summary_lookup.as_ref(),
        );
        if self.config.model_config.supports_images {
            Ok(prune_request_with_plan(history, &self.image_policy)?.history)
        } else {
            Ok(history)
        }
    }

    /// Build the exact provider request body for the live turn state with one
    /// configuration and transport overrides.
    pub(super) fn build_live_request_body(
        &self,
        turn_mode: TurnMode,
        config: &ResolvedModelConfig,
        overrides: &RequestOverrides,
    ) -> anyhow::Result<(Vec<u8>, usize)> {
        let history = self.live_request_history(turn_mode)?;
        let tools = tool_definitions_for_turn(&self.tools, turn_mode);
        let native_constraint_attached = self.native_constraint_attached(turn_mode);
        let constraint = final_output_constraint_for_turn(
            self.output_schema.as_deref(),
            native_constraint_attached,
        );
        let request = TurnRequest::new(
            config,
            &history,
            tools,
            self.tool_choice,
            constraint,
            config.model_config.stream,
        );
        let body = self
            .runner
            .backend()
            .build_request_json(&request, overrides)?;
        Ok((body, history.len()))
    }

    /// Record the body the next normal main-agent request would send.
    ///
    /// The capture is rebuilt after the final turn, so it includes the accepted
    /// assistant items and follows any tool results.
    pub(super) fn refresh_request_capture(&mut self) {
        if !self.capture_requests {
            self.request_capture = None;
            return;
        }
        let overrides = RequestOverrides::new(
            self.config.model_config.max_output_tokens,
            self.config.model_config.reasoning_max_tokens,
        );
        match self.build_live_request_body(TurnMode::Normal, &self.config, &overrides) {
            Ok((body, _)) => {
                self.request_capture = Some(RequestCapture {
                    body,
                    turn: self.turn_count,
                });
            },
            Err(error) => {
                tracing::debug!(
                    target: "cake",
                    error = %error,
                    "Skipping request capture after a request build failure"
                );
            },
        }
    }

    /// Complete one provider turn, recovering once from classified pressure.
    ///
    /// Returns the first response that is not context pressure together with
    /// its classifier verdict. A discarded response is never persisted,
    /// streamed, or dispatched. When pressure cannot be recovered, the error is
    /// the neutral [`CutOffError`] naming the session.
    async fn complete_turn_with_pressure_recovery(
        &mut self,
        state: &mut InvocationState,
        compaction: &super::compaction::InvocationCompactionState,
    ) -> anyhow::Result<(TurnResult, TerminationVerdict)> {
        loop {
            let turn = match self
                .complete_turn_with_image_recovery(state.turn_mode())
                .await
            {
                Ok(turn) => turn,
                Err(error) => {
                    if provider_forbids_recovery(&error) {
                        return Err(error);
                    }
                    let Some(pressure) = termination::pressure_from_error(&error) else {
                        return Err(error);
                    };
                    self.recover_from_context_pressure(pressure, state, compaction)
                        .await?;
                    continue;
                },
            };

            let verdict = termination::classify(
                self.intended_limits(),
                TurnEvidence::Response {
                    termination: turn.termination.as_ref(),
                    usage: turn.usage,
                },
            );
            if let Some(pressure) = verdict.pressure {
                tracing::info!(
                    target: "cake",
                    pressure = ?pressure,
                    measured_input = verdict.measured_input,
                    context_window = verdict.context_window,
                    "Discarding a response classified as context pressure"
                );
                if turn.streamed_text {
                    self.stream_message_aborted(&turn.streamed_message_ids)?;
                }
                self.recover_from_context_pressure(pressure, state, compaction)
                    .await?;
                continue;
            }
            return Ok((turn, verdict));
        }
    }

    /// Consume the invocation's recovery allowance and compact before retrying.
    ///
    /// A spent guard or a recovery that commits no checkpoint returns the
    /// neutral context-pressure error. On success the caller retries the
    /// intended turn with the same mode, output constraint, correction
    /// counters, and tool policy.
    async fn recover_from_context_pressure(
        &mut self,
        pressure: ContextPressure,
        state: &mut InvocationState,
        compaction: &super::compaction::InvocationCompactionState,
    ) -> anyhow::Result<()> {
        if !state.consume_pressure_recovery() {
            tracing::info!(
                target: "cake",
                pressure = ?pressure,
                "Context-pressure recovery was already used in this invocation"
            );
            return Err(context_pressure_error(self.session_id, pressure).into());
        }
        tracing::info!(
            target: "cake",
            pressure = ?pressure,
            "Attempting one context-pressure recovery"
        );
        if !self
            .compact_after_pressure(state.turn_mode(), compaction)
            .await?
        {
            return Err(context_pressure_error(self.session_id, pressure).into());
        }
        tracing::info!(
            target: "cake",
            pressure = ?pressure,
            "Context checkpoint committed; retrying the intended turn once"
        );
        Ok(())
    }

    /// The limits the current request was intended to honor.
    ///
    /// The output cap is the resolved model maximum before any context
    /// clamping; `complete_turn` may send a smaller allowance after an overflow,
    /// which must never become the reference for a cap comparison.
    const fn intended_limits(&self) -> IntendedLimits {
        IntendedLimits {
            output_cap: self.config.model_config.max_output_tokens,
            context_window: self.context_window(),
        }
    }

    fn process_completed_turn(
        &mut self,
        items: Vec<ConversationItem>,
        turn_mode: TurnMode,
    ) -> anyhow::Result<Vec<FunctionCall>> {
        self.turn_count += 1;
        self.log_context_budget();

        let function_calls = Self::function_calls_from_items(&items);
        let replay_eligible = !turn_mode.tools_disabled();
        let source_task = self.task_id.to_string();
        let provenance: Vec<RecordProvenance> = items
            .iter()
            .map(|item| {
                RecordProvenance::live(
                    item,
                    Some(source_task.clone()),
                    self.item_replay(item, replay_eligible),
                )
            })
            .collect();
        self.stream_turn_items(&items, replay_eligible)?;
        self.conversation
            .extend_turn_items_with_provenance(items.into_iter().zip(provenance));
        Ok(function_calls)
    }

    async fn process_turn(
        &mut self,
        function_calls: Vec<FunctionCall>,
        context: TurnContext<'_>,
        streamed_text: bool,
        streamed_message_ids: &[Option<String>],
    ) -> anyhow::Result<Option<String>> {
        let TurnContext {
            state,
            provider_turn_start,
            invocation_start,
            verdict,
        } = context;
        if function_calls.is_empty() {
            return self.handle_final_message(
                state,
                provider_turn_start,
                verdict,
                streamed_text,
                streamed_message_ids,
            );
        }

        if state.turn_mode().tools_disabled() {
            self.handle_disabled_tools_turn(&function_calls, state, provider_turn_start, verdict)?;
            return Ok(None);
        }

        self.execute_tool_turn(function_calls, invocation_start)
            .await?;
        Ok(None)
    }

    fn handle_final_message(
        &mut self,
        state: &mut InvocationState,
        provider_turn_start: usize,
        verdict: &TerminationVerdict,
        streamed_text: bool,
        streamed_message_ids: &[Option<String>],
    ) -> anyhow::Result<Option<String>> {
        let message = self
            .conversation
            .resolve_assistant_message_from(provider_turn_start);
        if message.is_none() && streamed_text {
            self.stream_message_aborted(streamed_message_ids)?;
        }
        if message.is_none() || verdict.marks_incomplete() {
            if state.begin_semantic_recovery(verdict) {
                self.record_semantic_recovery_retry();
                let task_id = self.task_id.to_string();
                let continuation = self.conversation.push_synthetic_user_message(
                    SEMANTIC_RECOVERY_PROMPT.to_string(),
                    Some(&task_id),
                );
                self.stream_item(&continuation)?;
                return Ok(None);
            }

            let turn_items = self
                .conversation
                .history()
                .get(provider_turn_start..)
                .unwrap_or_default();
            return Err(cut_off_error(
                turn_items,
                verdict,
                state.semantic_recovery_used().then_some(self.session_id),
            )
            .into());
        }

        if let Some(document) = self.resolve_final_message_or_correct(state, provider_turn_start)? {
            return Ok(Some(document));
        }
        Ok(None)
    }

    fn handle_disabled_tools_turn(
        &mut self,
        function_calls: &[FunctionCall],
        state: &mut InvocationState,
        provider_turn_start: usize,
        verdict: &TerminationVerdict,
    ) -> anyhow::Result<()> {
        for (call_id, name, _) in function_calls {
            let output =
                format!("not executed: correction turn offers no tools for {name}({call_id})");
            let task_id = self.task_id.to_string();
            let provenance = RecordProvenance::live_tool_output(Some(task_id), None, None, false);
            let (item, _) = self.conversation.push_tool_output(
                name,
                call_id.clone(),
                output,
                Vec::new(),
                provenance,
            );
            self.stream_item(&item)?;
        }
        if state.turn_mode() == TurnMode::SchemaCorrection {
            self.record_correction_tool_call_failure(state)?;
            return Ok(());
        }

        let turn_items = self
            .conversation
            .history()
            .get(provider_turn_start..)
            .unwrap_or_default();
        Err(cut_off_error(turn_items, verdict, Some(self.session_id)).into())
    }

    async fn execute_tool_turn(
        &mut self,
        function_calls: Vec<FunctionCall>,
        invocation_start: usize,
    ) -> anyhow::Result<()> {
        self.enforce_limits(function_calls.len(), invocation_start)?;
        let results = self.execute_function_calls(function_calls).await?;
        let scopes = results
            .iter()
            .filter_map(|result| result.scope.clone())
            .collect();
        self.record_tool_results(results)?;
        self.append_scoped_agents_context(scopes)?;
        Ok(())
    }

    /// Inject every newly entered scope's `AGENTS.md` after a tool batch.
    ///
    /// One Developer message follows the batch's tool outputs. Files are
    /// deduplicated by canonical path for the current invocation, ordered
    /// parent-first, and capped by the prompt renderer before the message is
    /// persisted and streamed.
    fn append_scoped_agents_context(&mut self, mut scopes: Vec<PathBuf>) -> anyhow::Result<()> {
        if scopes.is_empty() {
            return Ok(());
        }
        scopes.sort_by(|left, right| {
            left.components()
                .count()
                .cmp(&right.components().count())
                .then_with(|| left.cmp(right))
        });
        scopes.dedup();

        let mut files = Vec::new();
        for scope in scopes {
            for file in crate::config::read_scoped_agents_files(&self.tool_context.cwd, &scope) {
                if !self.scoped_agents_loaded.contains(&file.canonical_path) {
                    files.push(file);
                }
            }
        }
        files.sort_by(|left, right| {
            left.canonical_path
                .components()
                .count()
                .cmp(&right.canonical_path.components().count())
                .then_with(|| left.path.cmp(&right.path))
        });
        files.dedup_by(|left, right| left.canonical_path == right.canonical_path);

        let context = crate::prompts::format_scoped_agents_context(&files);
        for file in &files {
            self.scoped_agents_loaded
                .insert(file.canonical_path.clone());
        }
        if context.is_empty() {
            return Ok(());
        }

        let items = self.append_developer_context(vec![context]);
        for item in items {
            self.stream_item(&item)?;
        }
        Ok(())
    }

    /// Stop the loop with a [`LimitExceededError`] when a user-configured
    /// limit has been reached.
    fn enforce_limits(
        &self,
        pending_tool_calls: usize,
        invocation_start: usize,
    ) -> anyhow::Result<()> {
        if let Some(error) = self.limit_exceeded_if_reached(pending_tool_calls, invocation_start) {
            return Err(error.into());
        }
        Ok(())
    }

    /// Whether a user-configured limit has been reached, and the error that
    /// stops the loop when it has.
    ///
    /// `pending_tool_calls` is the size of the tool batch the current turn
    /// is about to execute; `0` at the top of the loop, where no batch is
    /// pending. `invocation_start` bounds the partial-result lookup to the
    /// current invocation. The turn limit fires once `turn_count` reaches
    /// it; the tool-call limit fires when executing the pending batch would
    /// push `tool_call_count` past it, so a batch that cannot complete
    /// within the budget is never started.
    fn limit_exceeded_if_reached(
        &self,
        pending_tool_calls: usize,
        invocation_start: usize,
    ) -> Option<LimitExceededError> {
        if let Some(limit) = self.max_turns
            && self.turn_count >= limit
        {
            return Some(self.limit_exceeded_error(
                LIMIT_MAX_TURNS,
                limit,
                self.turn_count,
                invocation_start,
            ));
        }
        if let Some(limit) = self.max_tool_calls {
            let projected = self
                .tool_call_count
                .saturating_add(u32::try_from(pending_tool_calls).unwrap_or(u32::MAX));
            if projected > limit {
                return Some(self.limit_exceeded_error(
                    LIMIT_MAX_TOOL_CALLS,
                    limit,
                    self.tool_call_count,
                    invocation_start,
                ));
            }
        }
        None
    }

    /// Build a [`LimitExceededError`] naming the limit that fired, carrying
    /// the last assistant message of the current invocation (if any) as the
    /// partial result.
    fn limit_exceeded_error(
        &self,
        limit: &str,
        limit_value: u32,
        count: u32,
        invocation_start: usize,
    ) -> LimitExceededError {
        let detail = match limit {
            LIMIT_MAX_TURNS => {
                format!("max_turns limit exceeded after {count} turns (max_turns = {limit_value})")
            },
            LIMIT_MAX_TOOL_CALLS => format!(
                "max_tool_calls limit exceeded after {count} tool calls \
                 (max_tool_calls = {limit_value})"
            ),
            _ => unreachable!("unknown limit kind: {limit}"),
        };
        LimitExceededError::new(
            limit.to_string(),
            detail,
            self.conversation
                .resolve_assistant_message_from(invocation_start),
        )
    }

    async fn execute_function_calls(
        &mut self,
        function_calls: Vec<FunctionCall>,
    ) -> anyhow::Result<Vec<ToolRunResult>> {
        self.tool_call_count += u32::try_from(function_calls.len()).unwrap_or(u32::MAX);
        let tool_plans = self.plan_tool_calls(function_calls).await?;
        self.record_hook_blocked_denials(&tool_plans);
        let results = self.run_tool_plans(tool_plans).await;
        self.activate_pending_mcp_tools()?;
        Ok(results)
    }

    async fn plan_tool_calls(
        &self,
        function_calls: Vec<FunctionCall>,
    ) -> anyhow::Result<Vec<(String, String, ToolHookPlan)>> {
        let hook_runner = self.hook_runner.clone();
        let pre_futures =
            function_calls
                .into_iter()
                .enumerate()
                .map(|(index, (call_id, name, arguments))| {
                    let hook_runner = hook_runner.clone();
                    let repairs_arguments = self.tools.repairs_arguments(&name);
                    async move {
                        let result = if let Some(runner) = hook_runner {
                            runner
                                .pre_tool_use(&name, &call_id, &arguments, repairs_arguments)
                                .await
                        } else {
                            Ok(ToolHookPlan::Execute {
                                arguments,
                                prefix_notice: None,
                                additional_context: Vec::new(),
                            })
                        };
                        (index, result.map(|plan| (call_id, name, plan)))
                    }
                });
        let mut pre_results = futures::stream::iter(pre_futures)
            .buffer_unordered(MAX_CONCURRENT_AGENT_OPERATIONS)
            .collect::<Vec<_>>()
            .await;
        pre_results.sort_unstable_by_key(|(index, _)| *index);
        let mut tool_plans = Vec::with_capacity(pre_results.len());
        for (_, result) in pre_results {
            tool_plans.push(result?);
        }
        Ok(tool_plans)
    }

    fn record_hook_blocked_denials(&mut self, tool_plans: &[(String, String, ToolHookPlan)]) {
        for (call_id, name, plan) in tool_plans {
            if let ToolHookPlan::Block { reason, .. } = plan {
                self.permission_denials
                    .push(format!("{name}({call_id}): {reason}"));
            }
        }
    }

    /// Execute a turn's tool calls.
    ///
    /// Calls targeting the same canonical path run sequentially in issue order
    /// when the turn mutates that path, so each call sees the previous call's
    /// effects; all other calls run concurrently. Results are returned in the
    /// model's issue order regardless of grouping.
    async fn run_tool_plans(
        &self,
        tool_plans: Vec<(String, String, ToolHookPlan)>,
    ) -> Vec<ToolRunResult> {
        let expected_results = tool_plans.len();
        let groups = schedule_tool_calls(&self.tools, self.tool_context.as_ref(), tool_plans);
        let mut results = Vec::with_capacity(expected_results);
        results.extend(
            futures::stream::iter(groups.into_iter().map(|group| self.run_group(group)))
                .buffer_unordered(MAX_CONCURRENT_AGENT_OPERATIONS)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten(),
        );
        results.sort_unstable_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    }

    /// Execute one scheduling group: members run sequentially in issue order,
    /// each seeing the previous call's effects. Every member after the first
    /// was delayed by same-path serialization, recorded as a telemetry event.
    async fn run_group(&self, group: Vec<ScheduledToolCall>) -> Vec<(usize, ToolRunResult)> {
        let mut results = Vec::with_capacity(group.len());
        for (position, call) in group.into_iter().enumerate() {
            let mut result = self.run_tool_call(call.call_id, call.name, call.plan).await;
            if position > 0
                && let Some(path) = call.target.as_ref()
            {
                result
                    .compensation_events
                    .push(CompensationEventTelemetry::new(
                        CompensationKind::SamePathSerialization,
                        Some(path.display().to_string()),
                    ));
            }
            results.push((call.index, result));
        }
        results
    }

    fn successful_call_scope(
        &self,
        name: &str,
        arguments: &str,
        was_error: bool,
    ) -> Option<PathBuf> {
        (!was_error)
            .then(|| self.tools.scope_target(&self.tool_context, name, arguments))
            .flatten()
    }

    fn dispatch_spawn_scope(&self, call_id: &str) -> SpawnScope {
        let available_tools = self.child_available_tool_names();
        let spawn_scope = SpawnScope::for_dispatch(
            self.session_id,
            self.task_id,
            self.depth,
            call_id,
            self.subagent_supervisor.as_ref(),
            &available_tools,
        );
        tracing::debug!(
            target: "cake::subagent",
            parent_session_id = %spawn_scope.parent_session_id(),
            parent_task_id = %spawn_scope.parent_task_id(),
            depth = spawn_scope.depth(),
            tool_call_id = spawn_scope.tool_call_id(),
            supervised = spawn_scope.has_supervisor(),
            "dispatching tool with spawn scope"
        );
        spawn_scope
    }

    async fn execute_tool_call(
        &self,
        scope: SpawnScope,
        name: &str,
        arguments: &str,
    ) -> Result<ToolResult, ToolError> {
        self.tools
            .execute(Arc::clone(&self.tool_context), scope, name, arguments)
            .await
    }

    async fn run_tool_call(
        &self,
        call_id: String,
        name: String,
        plan: ToolHookPlan,
    ) -> ToolRunResult {
        let turn_index = self.turn_count;
        match plan {
            ToolHookPlan::Block {
                reason,
                additional_context,
            } => {
                let output = format!("Hook blocked tool execution: {reason}");
                let output = append_hook_context(output, &additional_context);
                immediate_tool_error_result(&name, &call_id, output, turn_index)
            },
            ToolHookPlan::Execute {
                arguments,
                prefix_notice,
                additional_context,
            } => {
                let started_at = crate::types::Timestamp::now();
                let start = Instant::now();
                let spawn_scope = self.dispatch_spawn_scope(&call_id);
                let result = self.execute_tool_call(spawn_scope, &name, &arguments).await;
                let post_context = post_tool_context_for_result(
                    self.hook_runner.as_ref(),
                    &self.tools,
                    &name,
                    &call_id,
                    &arguments,
                    &result,
                )
                .await;

                let was_error = result.is_err();
                let scope = self.successful_call_scope(&name, &arguments, was_error);
                let (mut compensation_events, permission_denials, mut output, images) = match result
                {
                    Ok(result) => (
                        result.compensation_events,
                        result.permission_denials,
                        result.output,
                        result.images,
                    ),
                    Err(error) => (
                        error.compensation_events,
                        Vec::new(),
                        format!("Error: {}", error.message),
                        Vec::new(),
                    ),
                };
                let registered = self.tools.has(&name);
                compensation_events.extend(argument_compensation_events(
                    &name,
                    &arguments,
                    was_error,
                    registered,
                    self.tools.repairs_arguments(&name),
                ));

                let (skill_read, skill_activation) = observe_skill_read(
                    &name,
                    &arguments,
                    was_error,
                    &self.skill_locations,
                    &self.activated_skills,
                );
                if let Some(notice) = prefix_notice {
                    output = format!("{notice}{output}");
                }
                if let Some(context) = post_context
                    && !context.is_empty()
                {
                    output.push_str(HOOK_CONTEXT_MARKER);
                    output.push_str(&context);
                }
                output = append_hook_context(output, &additional_context);

                let duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                let completed_at = crate::types::Timestamp::now();
                ToolRunResult {
                    telemetry: ToolCallTelemetry {
                        turn_index,
                        call_id: (!call_id.is_empty()).then(|| call_id.clone()),
                        name,
                        duration_ms,
                        started_at: Some(started_at),
                        completed_at: Some(completed_at),
                        output_bytes: output.len(),
                        was_error,
                    },
                    call_id,
                    output,
                    images,
                    skill_read,
                    skill_activation,
                    scope,
                    compensation_events,
                    permission_denials,
                }
            },
        }
    }

    fn record_tool_results(&mut self, results: Vec<ToolRunResult>) -> anyhow::Result<()> {
        for result in results {
            self.record_permission_denials(
                &result.telemetry.name,
                &result.call_id,
                &result.permission_denials,
            );
            self.record_judge_denials(
                &result.telemetry.name,
                &result.call_id,
                &result.compensation_events,
            );
            let replay = match self.conversation.tool_call_replay(&result.call_id) {
                CallReplay::Recorded(replay) => replay,
                CallReplay::Unmatched => Some(self.tools.replay_safety(&result.telemetry.name)),
            };
            let tool_name = result.telemetry.name.clone();
            self.append_tool_call_telemetry(result.telemetry);
            self.record_compensation_events(result.compensation_events);
            if let Some(skill_activation) = result.skill_activation {
                let record = SessionRecord::SkillActivated {
                    session_id: self.session_id.to_string(),
                    task_id: self.task_id.to_string(),
                    timestamp: crate::types::Timestamp::now(),
                    name: skill_activation.name,
                    path: skill_activation.path,
                };
                self.persist_record(&record)?;
            }
            let has_images = !result.images.is_empty();
            let (item, entry) = self.conversation.push_tool_output(
                &tool_name,
                result.call_id,
                result.output,
                result.images,
                RecordProvenance::live_tool_output(
                    Some(self.task_id.to_string()),
                    replay,
                    result.skill_read,
                    has_images,
                ),
            );
            if let Some(entry) = entry {
                self.tool_outputs.insert(entry);
            }
            self.stream_item_with_replay(&item, replay)?;
        }
        Ok(())
    }

    fn record_compensation_events(&mut self, events: Vec<CompensationEventTelemetry>) {
        for event in events {
            self.append_compensation_telemetry(event);
        }
    }

    /// Record policy-denial labels supplied by a tool after it ran. The tool
    /// supplies only the stable source/operation/path label; this method adds
    /// the same tool/call identity used by hook and judge denials.
    fn record_permission_denials(&mut self, name: &str, call_id: &str, denials: &[String]) {
        self.permission_denials.extend(
            denials
                .iter()
                .map(|denial| format!("{name}({call_id}): {denial}")),
        );
    }

    /// Record judge blocks and fail-closed denials into `permission_denials`
    /// through the same path hook denials use, so `task_complete` reports
    /// command-safety denials with a distinct label carrying the verdict code
    /// or failure class (#123). The label comes from the compensation events
    /// the Bash preflight recorded on the tool error path, so a denial is
    /// never inferred from a generic tool failure.
    fn record_judge_denials(
        &mut self,
        name: &str,
        call_id: &str,
        events: &[CompensationEventTelemetry],
    ) {
        for event in events {
            let Some(label) = judge_denial_label(event) else {
                continue;
            };
            self.permission_denials
                .push(format!("{name}({call_id}): {label}"));
        }
    }

    async fn complete_turn_with_output_schema_fallback(
        &mut self,
        turn_mode: TurnMode,
    ) -> anyhow::Result<TurnResult> {
        let mut attempts = self.runner.new_attempt_state(
            self.session_id,
            self.task_id,
            self.turn_count.saturating_add(1),
            None,
        );
        loop {
            let constraint_attached = self.native_constraint_attached(turn_mode);
            match self.complete_turn_in_mode(turn_mode, &mut attempts).await {
                Ok(turn) => return Ok(turn),
                Err(error) if constraint_attached && is_native_constraint_rejection(&error) => {
                    self.native_constraint.reject();
                    tracing::warn!(
                        target: "cake",
                        "Provider rejected the native output-schema constraint (HTTP 400); \
                         retrying the correction turn without it"
                    );
                },
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) const fn native_constraint_attached(&self, turn_mode: TurnMode) -> bool {
        turn_mode.tools_disabled()
            && self.native_constraint.is_enabled()
            && self.output_schema.is_some()
    }

    fn resolve_final_message_or_correct(
        &mut self,
        state: &mut InvocationState,
        provider_turn_start: usize,
    ) -> anyhow::Result<Option<String>> {
        let Some(message) = self
            .conversation
            .resolve_assistant_message_from(provider_turn_start)
        else {
            return Ok(None);
        };
        let Some(schema) = self.output_schema.clone() else {
            return Ok(Some(message));
        };
        match validate_final_message(&schema, &message) {
            Ok(document) => Ok(Some(document)),
            Err(detail) => {
                self.push_schema_correction(state, detail)?;
                Ok(None)
            },
        }
    }

    fn record_correction_tool_call_failure(
        &mut self,
        state: &mut InvocationState,
    ) -> anyhow::Result<()> {
        self.push_schema_correction(
            state,
            "the response contained tool calls instead of a single JSON document".to_string(),
        )
    }

    /// Record a failed output-schema validation attempt.
    ///
    /// Returns a typed [`OutputSchemaError::Unsatisfied`] error once the
    /// correction budget is exhausted; otherwise enters correction mode and
    /// pushes a corrective user message that streams and persists like any
    /// other conversation item.
    fn push_schema_correction(
        &mut self,
        state: &mut InvocationState,
        detail: String,
    ) -> anyhow::Result<()> {
        if let CorrectionOutcome::Exhausted { attempts } = state.begin_schema_correction() {
            return Err(OutputSchemaError::Unsatisfied { attempts, detail }.into());
        }
        let corrective = schema_correction_instruction(&detail);
        let task_id = self.task_id.to_string();
        let item = self
            .conversation
            .push_synthetic_user_message(corrective, Some(&task_id));
        self.stream_item(&item)?;
        Ok(())
    }

    /// Complete one turn, recovering from a provider that rejects the
    /// conversation's images.
    ///
    /// One image the provider cannot read rejects the whole request, so a turn
    /// that fails that way drops every image, tells the model, and asks again.
    /// The retry is bounded to one per turn: a second rejection after the
    /// images are gone is not about pixels and stays terminal.
    async fn complete_turn_with_image_recovery(
        &mut self,
        turn_mode: TurnMode,
    ) -> anyhow::Result<TurnResult> {
        let mut recovery = TurnRecovery::new();
        loop {
            match self
                .complete_turn_with_output_schema_fallback(turn_mode)
                .await
            {
                Ok(turn) => return Ok(turn),
                Err(error) => {
                    if !is_image_rejection(&error) || !recovery.consume_image_recovery() {
                        return Err(error);
                    }
                    self.recover_from_image_rejection(&error)?;
                },
            }
        }
    }

    /// Recover from a provider that rejected the conversation's images.
    ///
    /// Nothing else in the request can be repaired by removing pixels, so the
    /// recovery drops every image and tells the model why the visuals are
    /// gone. The note streams and persists like any other conversation item, so
    /// a resumed session carries the same explanation the model saw.
    fn recover_from_image_rejection(&mut self, error: &anyhow::Error) -> anyhow::Result<()> {
        let dropped = self.conversation.drop_images();
        let detail = image_rejection_detail(error);
        tracing::warn!(
            target: "cake",
            dropped,
            detail,
            "Provider rejected an image; retrying the turn without images"
        );
        let note = format!(
            "The provider rejected this conversation's images: {detail}\n\n\
             cake removed {dropped} image(s) from the conversation and is retrying without \
             them. Do not read the same image again as-is: crop or downscale it first, or \
             continue from the text you already have."
        );
        let task_id = self.task_id.to_string();
        let item = self
            .conversation
            .push_synthetic_user_message(note, Some(&task_id));
        self.stream_item(&item)
    }

    /// Execute a single API turn with retry logic.
    ///
    /// Correction turns offer no tools — the model must answer with the final
    /// JSON document, not more tool calls — and attach the provider's native
    /// structured-output constraint while it remains enabled for this run.
    async fn complete_turn_in_mode(
        &mut self,
        turn_mode: TurnMode,
        state: &mut AttemptState,
    ) -> anyhow::Result<TurnResult> {
        let request_fixed_tokens = self.fixed_tokens_for_turn(turn_mode);
        let request_surface = self.request_surface(turn_mode);
        let tool_definitions = tool_definitions_for_turn(&self.tools, turn_mode);
        let native_constraint_attached = self.native_constraint_attached(turn_mode);
        let constraint = final_output_constraint_for_turn(
            self.output_schema.as_deref(),
            native_constraint_attached,
        );
        let mut message_deltas = self
            .observer
            .streaming_sink()
            .map(|sink| MessageDeltaSink::new(sink, self.task_id.to_string()));
        let config = &self.config;
        let history = self.conversation.request_context(
            self.tool_projection_available(turn_mode),
            self.summary_lookup.as_ref(),
        );
        let mut consumed_sources = Vec::new();
        let history = if self.config.model_config.supports_images {
            let request = prune_request_with_plan(history, &self.image_policy)?;
            let source_refs = self.conversation.request_source_refs();
            consumed_sources = request
                .fully_emitted_items()
                .into_iter()
                .filter_map(|item| source_refs.get(item).copied())
                .collect();
            request.history
        } else {
            history
        };
        self.last_measurement = None;
        let health = self.health_callback();
        let runner = &self.runner;
        let runner_telemetry = self.runner_telemetry_sink();
        let observer = &mut self.observer;
        let total_usage = &mut self.total_usage;
        let last_usage = &mut self.last_usage;
        let request = TurnRequest::new(
            config,
            &history,
            tool_definitions,
            self.tool_choice,
            constraint,
            config.model_config.stream,
        );
        let mut turn = runner
            .complete_turn(
                &request,
                state,
                health.as_ref(),
                |event| {
                    if let Some(sink) = &runner_telemetry {
                        sink.record(event);
                    }
                },
                |settlement| {
                    record_turn_usage(
                        observer,
                        total_usage,
                        last_usage,
                        config.model_config.context_window,
                        settlement,
                    );
                },
                message_deltas
                    .as_mut()
                    .map(|sink| sink as &mut dyn ProviderStreamSink),
            )
            .await?;
        if let Some(sink) = message_deltas.as_mut() {
            turn.streamed_message_ids = sink.take_ids();
        }
        self.record_request_measurement(
            turn.usage.as_ref(),
            history.len(),
            request_surface,
            request_fixed_tokens,
        );
        turn.consumed_sources = consumed_sources;
        Ok(turn)
    }

    fn record_request_measurement(
        &mut self,
        usage: Option<&crate::types::ReportedUsage>,
        covered_item_count: usize,
        surface: MeasuredSurface,
        fixed_tokens: u64,
    ) {
        let Some(usage) = usage else {
            return;
        };
        if usage.presence != crate::types::UsagePresence::Complete || usage.usage.input_tokens == 0
        {
            return;
        }
        self.last_measurement = Some(MeasuredInput {
            input_tokens: usage.usage.input_tokens,
            covered_item_count,
            surface,
            fixed_tokens,
            presence: usage.presence,
        });
    }

    fn record_semantic_recovery_retry(&mut self) {
        let status = RetryStatus {
            attempt: 1,
            max_retries: 1,
            delay: Duration::ZERO,
            reason: RetryReason::SemanticIncomplete,
            detail: "successful provider turn contained no final assistant message".to_string(),
        };
        let request_overrides = RequestOverrides::new(
            self.config.model_config.max_output_tokens,
            self.config.model_config.reasoning_max_tokens,
        );
        self.append_runner_telemetry(AgentRunnerTelemetryEvent::retry_scheduled(
            RetryScheduledTelemetry::from_status(
                &status,
                self.turn_count,
                false,
                &request_overrides,
            ),
        ));
        self.report_progress("Retrying incomplete model turn (semantic_incomplete, attempt 1/1)");
        tracing::info!(
            target: "cake",
            reason = ?status.reason,
            detail = %status.detail,
            attempt = status.attempt,
            max_attempts = status.max_retries,
            "Retrying incomplete model turn"
        );
    }

    fn function_calls_from_items(items: &[ConversationItem]) -> Vec<FunctionCall> {
        let mut calls = Vec::with_capacity(items.len());
        calls.extend(items.iter().filter_map(|item| {
            if let ConversationItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } = item
            {
                Some((call_id.clone(), name.clone(), arguments.clone()))
            } else {
                None
            }
        }));
        calls
    }

    fn stream_turn_items(
        &mut self,
        items: &[ConversationItem],
        replay_eligible: bool,
    ) -> anyhow::Result<()> {
        if !self.observer.is_active() {
            return Ok(());
        }
        for item in items {
            let replay = self.item_replay(item, replay_eligible);
            self.stream_item_with_replay(item, replay)?;
        }
        Ok(())
    }

    /// The replay declaration the live loop records and persists for one item.
    fn item_replay(&self, item: &ConversationItem, replay_eligible: bool) -> Option<ReplaySafety> {
        replay_eligible
            .then(|| match item {
                ConversationItem::FunctionCall { name, .. } => Some(self.tools.replay_safety(name)),
                _ => None,
            })
            .flatten()
    }
}

fn provider_forbids_recovery(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::exit_code::ApiError>()
        .is_some_and(|failure| failure.retry_forbidden)
        || error
            .downcast_ref::<crate::clients::responses::ResponsesStreamFailed>()
            .is_some_and(|failure| failure.retry_forbidden)
}

fn is_native_constraint_rejection(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::exit_code::ApiError>()
        .is_some_and(|api_error| {
            !api_error.retry_forbidden
                && api_error.status == 400
                && api_error.input_overflow.is_none()
                && api_error.body_read_failure.is_none()
        })
}

fn tool_definitions_for_turn(tools: &ToolRegistry, turn_mode: TurnMode) -> &[Tool] {
    if turn_mode.tools_disabled() {
        &[]
    } else {
        tools.definitions()
    }
}

/// Whether a provider rejected the request because it could not read an image.
///
/// Providers report an unreadable image through a generic invalid-request
/// status, so the status alone cannot single it out: the body must also name an
/// image and a rejection. Requiring both keeps an unrelated 400 from silently
/// costing the run the pixels it can still use. A typed input overflow is never
/// an image rejection: dropping pixels is not what makes the input fit, and the
/// compaction owner must see the verdict unchanged.
fn is_image_rejection(error: &anyhow::Error) -> bool {
    let Some(api_error) = error.downcast_ref::<crate::exit_code::ApiError>() else {
        return false;
    };
    if api_error.retry_forbidden
        || api_error.input_overflow.is_some()
        || api_error.body_read_failure.is_some()
    {
        return false;
    }
    if !matches!(api_error.status, 400 | 413 | 415 | 422) {
        return false;
    }
    let body = api_error.body.to_ascii_lowercase();
    body.contains("image")
        && [
            "unsupported",
            "invalid",
            "not supported",
            "decode",
            "format",
            "too large",
            "exceeds",
        ]
        .iter()
        .any(|marker| body.contains(marker))
}

/// The provider's own rejection text, bounded so the recovery note stays small.
fn image_rejection_detail(error: &anyhow::Error) -> String {
    const MAX_CHARS: usize = 400;
    let detail = error
        .downcast_ref::<crate::exit_code::ApiError>()
        .map_or_else(|| error.to_string(), |api_error| api_error.body.clone());
    let detail = detail.trim();
    if detail.chars().count() <= MAX_CHARS {
        return detail.to_string();
    }
    let end = detail
        .char_indices()
        .nth(MAX_CHARS)
        .map_or(detail.len(), |(index, _)| index);
    let truncated = detail.get(..end).unwrap_or(detail);
    format!("{truncated}…")
}

fn final_output_constraint_for_turn(
    output_schema: Option<&OutputSchema>,
    native_constraint_attached: bool,
) -> Option<FinalOutputConstraint<'_>> {
    native_constraint_attached
        .then(|| {
            output_schema.map(|schema| FinalOutputConstraint {
                name: &schema.name,
                schema: &schema.raw,
            })
        })
        .flatten()
}

/// Build the corrective user message for a final message that failed output
/// schema validation.
fn schema_correction_instruction(detail: &str) -> String {
    format!(
        "Your previous response failed output schema validation:\n{detail}\n\n\
         Respond with only a single JSON document that validates against \
         the required output schema. Do not include Markdown code fences, \
         commentary, or any other text."
    )
}

/// Validate a final assistant message against the output schema.
///
/// Returns the trimmed JSON document on success, or a human-readable failure
/// detail. Deliberately strict: a Markdown-fenced document is a parse failure
/// handled by the correction loop, keeping the success contract exact.
fn validate_final_message(schema: &OutputSchema, message: &str) -> Result<String, String> {
    let trimmed = message.trim();
    let instance: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(error) => {
            return Err(format!(
                "the response is not a single valid JSON document: {error}"
            ));
        },
    };
    schema
        .validation_detail(&instance)
        .map_or_else(|| Ok(trimmed.to_string()), Err)
}

fn append_hook_context(mut output: String, contexts: &[String]) -> String {
    let contexts = contexts
        .iter()
        .filter(|context| !context.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>();
    if contexts.is_empty() {
        return output;
    }

    output.push_str(HOOK_CONTEXT_MARKER);
    output.push_str(&contexts.join("\n\n"));
    output
}

/// Prepare the post-tool hook payload only when a post-tool hook exists.
///
/// Successful tool output is otherwise already owned by the caller, so copying
/// it just to pass an unused hook result would add one allocation per call.
async fn post_tool_context_for_result(
    hook_runner: Option<&Arc<HookRunner>>,
    tools: &ToolRegistry,
    name: &str,
    call_id: &str,
    arguments: &str,
    result: &Result<ToolResult, ToolError>,
) -> Option<String> {
    let runner = hook_runner.filter(|runner| runner.has_matching_post_tool_hook(name))?;
    let hook_result = result
        .as_ref()
        .map(|result| result.output.clone())
        .map_err(|error| error.message.clone());
    post_tool_context(
        Some(runner),
        tools.repairs_arguments(name),
        name,
        call_id,
        arguments,
        &hook_result,
    )
    .await
}

async fn post_tool_context(
    hook_runner: Option<&Arc<HookRunner>>,
    repairs_arguments: bool,
    name: &str,
    call_id: &str,
    arguments: &str,
    hook_result: &Result<String, String>,
) -> Option<String> {
    let runner = hook_runner?;
    match runner
        .post_tool_use(name, call_id, arguments, hook_result, repairs_arguments)
        .await
    {
        Ok(Some(ctx)) => Some(ctx),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                target: "cake::hooks",
                error = %error,
                tool_name = %name,
                "PostToolUse hook failed (best-effort)"
            );
            None
        },
    }
}

/// Record the read evidence and one-time activation for a tool result.
fn observe_skill_read(
    name: &str,
    arguments: &str,
    was_error: bool,
    skill_locations: &std::collections::HashMap<PathBuf, crate::config::skills::Skill>,
    activated_skills: &std::sync::Mutex<std::collections::HashSet<String>>,
) -> (Option<SkillRead>, Option<SkillActivation>) {
    if was_error {
        return (None, None);
    }
    let skill_read = detect_skill_read_if_configured(name, arguments, skill_locations);
    let activation = skill_read
        .as_ref()
        .and_then(|read| activate_skill_if_first(read, activated_skills));
    (skill_read, activation)
}

/// Skip the skill read probe entirely when no skills were discovered.
fn detect_skill_read_if_configured(
    name: &str,
    arguments: &str,
    skill_locations: &std::collections::HashMap<PathBuf, crate::config::skills::Skill>,
) -> Option<SkillRead> {
    if skill_locations.is_empty() {
        return None;
    }
    detect_skill_read(name, arguments, skill_locations)
}

/// Observe a successful `Read` of a known SKILL.md path, including rereads.
///
/// Skill evidence is deliberately `Read`-only: the `Read` tool carries a
/// single path argument, while matching a known `SKILL.md` inside arbitrary
/// shell text is a heuristic that could misattribute activation. A `Bash` read
/// of a `SKILL.md` does not produce evidence. An ordinary Read is the common
/// case, so the payload must contain `SKILL.md` before the argument parse and
/// canonicalize run; an alias that omits the spelling is not probed, and the
/// canonical path stays the lookup key.
fn detect_skill_read(
    name: &str,
    arguments: &str,
    skill_locations: &std::collections::HashMap<PathBuf, crate::config::skills::Skill>,
) -> Option<SkillRead> {
    if name != "Read" {
        return None;
    }
    if !arguments.contains("SKILL.md") {
        return None;
    }
    let path_str = read_extract_path(arguments)?;
    let path = PathBuf::from(&path_str).canonicalize().ok()?;
    let skill = skill_locations.get(&path)?;
    Some(SkillRead {
        name: skill.name.clone(),
        path,
    })
}

/// Emit `SkillActivated` telemetry once per skill per session.
fn activate_skill_if_first(
    read: &SkillRead,
    activated_skills: &std::sync::Mutex<std::collections::HashSet<String>>,
) -> Option<SkillActivation> {
    let mut activated = activated_skills
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    activated.insert(read.name.clone()).then(|| {
        tracing::info!("Skill '{}' activated", read.name);
        SkillActivation {
            name: read.name.clone(),
            path: read.path.clone(),
        }
    })
}

/// Build a [`CutOffError`] describing why no assistant message was produced.
///
/// `turn_items` must contain only the current turn's items (history after the
/// turn-start index), so reasoning from earlier turns cannot mislabel a fresh
/// empty response as cut off during reasoning.
fn cut_off_error(
    turn_items: &[ConversationItem],
    verdict: &TerminationVerdict,
    resume_session_id: Option<uuid::Uuid>,
) -> CutOffError {
    let mut detail = if turn_items.is_empty() {
        "No response was received from the model.".to_string()
    } else if turn_items
        .iter()
        .any(|item| matches!(item, ConversationItem::Reasoning { .. }))
    {
        "The model's response was cut off during reasoning.".to_string()
    } else {
        "The model's response was incomplete. No final message was received.".to_string()
    };
    if let Some(label) = verdict.diagnostic() {
        detail.push_str(" Provider termination: ");
        detail.push_str(label);
        detail.push('.');
    }
    if let Some(session_id) = resume_session_id {
        detail.push_str(&resume_hint(session_id));
    }
    CutOffError::new(detail)
}

/// Build the neutral error for a discarded pressure response.
///
/// It states the evidence the classifier established and the remedy, never a
/// truncation cause. The unchanged request is never resent after pressure:
/// either the bounded overflow checkpoint committed a smaller projection or
/// this error ends the invocation. The session ID stays for inspection.
fn context_pressure_error(session_id: uuid::Uuid, pressure: ContextPressure) -> CutOffError {
    let detail = match pressure {
        ContextPressure::MeasuredInput {
            input_tokens,
            context_window,
        } => format!(
            "The model's response was discarded because the reported input \
             ({input_tokens} tokens) exceeded the configured context window \
             ({context_window} tokens). Cake did not resend the unchanged request. \
             Lower `mid_task_tokens` or `soft_tokens` so a safe checkpoint can commit, \
             raise or remove the model's `context_window`, or start a new session."
        ),
        ContextPressure::ProviderInputOverflow {
            input_tokens,
            context_limit,
        } => format!(
            "The model's response was discarded because the provider rejected the \
             request: its input ({input_tokens} tokens) did not fit the context limit \
             ({context_limit} tokens). Cake did not resend the unchanged request. \
             Lower `mid_task_tokens` or `soft_tokens` so a safe checkpoint can commit, \
             raise the context limit, or start a new session."
        ),
        ContextPressure::ProviderContextFailure { code } => format!(
            "The model's response was discarded because the provider reported a \
             context-length failure ({code}). Cake did not resend the unchanged request. \
             Lower `mid_task_tokens` or `soft_tokens` so a safe checkpoint can commit, \
             raise the context limit, or start a new session."
        ),
    };
    CutOffError::new(format!("{detail} Session: {session_id}."))
}

/// The sentence offering an explicit continuation of the session.
fn resume_hint(session_id: uuid::Uuid) -> String {
    format!(" To continue this session explicitly, run: cake --resume {session_id} \"try again\"")
}

#[cfg(test)]
#[path = "agent_loop_tests.rs"]
mod tests;
