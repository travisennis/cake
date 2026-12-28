use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::types::Timestamp;
use tokio::time::sleep;
use tracing::debug;

use crate::clients::agent::{AttemptIdentity, AttemptPurpose, TurnResult, TurnUsageSettlement};
use crate::clients::agent_observer::HealthCallback;
use crate::clients::backend::Backend;
use crate::clients::provider_edge::{ProviderAttemptError, TurnRequest, error_is_timeout};
use crate::clients::provider_stream::ProviderStreamSink;
use crate::clients::response_stall::{
    BodyReadFailure, BodyReadOutcome, FailedBody, ResponseStall, STALL_WINDOW, StallPhase,
    StalledBody, read_body,
};
use crate::clients::retry::{self, HttpFailure, RequestOverrides, RetryPolicy, RetryStatus};
use crate::clients::termination::{self, IntendedLimits, TerminationOutcome, TurnEvidence};
use crate::config::model::ResolvedModelConfig;
use crate::config::proxy::ProxyRequestClass;
use crate::session_telemetry::{
    AgentRunnerTelemetryEvent, ApiAttemptInFlightTelemetry, ApiAttemptPhase, ApiAttemptTelemetry,
    CompensationEventTelemetry, CompensationKind, RequestOverridesSnapshot,
    RetryScheduledTelemetry, RetryWaitTelemetry,
};
use crate::types::{ApiAttemptTerminalClass, ReportedUsage, UsagePresence};

pub(super) fn build_http_client(
    config: &ResolvedModelConfig,
    disable_connection_reuse: bool,
) -> reqwest::Client {
    let mut builder = crate::clients::tls::apply_tls_trust(
        reqwest::Client::builder().connect_timeout(Duration::from_secs(10)),
        &config.model_config.base_url,
    );

    if disable_connection_reuse {
        builder = builder.pool_max_idle_per_host(0);
    }

    builder.build().unwrap_or_else(|error| {
        panic!("HTTP client builder should be valid with fixed pool settings: {error}")
    })
}

pub(super) struct AgentRunner {
    backend: Backend,
    client: std::sync::RwLock<reqwest::Client>,
    retry_policy: RetryPolicy,
    stall_window: Duration,
}

/// Connection-reuse policy for one attempt sequence.
///
/// The client is part of the state so the policy cannot disagree with the
/// client in use. `Disabled` is terminal for the sequence: after a transport
/// failure, every later attempt uses a client with no pooled connections.
enum ConnectionReuse {
    Enabled(reqwest::Client),
    Disabled(reqwest::Client),
}

impl ConnectionReuse {
    const fn enabled(client: reqwest::Client) -> Self {
        Self::Enabled(client)
    }

    const fn client(&self) -> &reqwest::Client {
        match self {
            Self::Enabled(client) | Self::Disabled(client) => client,
        }
    }

    fn disable(&mut self, config: &ResolvedModelConfig) {
        if let Self::Enabled(_) = self {
            *self = Self::Disabled(build_http_client(config, true));
        }
    }
}

/// Where one provider attempt is in its telemetry lifecycle.
///
/// `Finished` is set by the terminal record path, so `Drop` reports a
/// cancellation only while a phase is still active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptPhase {
    Idle,
    AwaitingHeaders,
    ReadingBody,
    Finished,
}

impl AttemptPhase {
    const fn active(self) -> Option<ApiAttemptPhase> {
        match self {
            Self::AwaitingHeaders => Some(ApiAttemptPhase::AwaitingHeaders),
            Self::ReadingBody => Some(ApiAttemptPhase::ReadingBody),
            Self::Idle | Self::Finished => None,
        }
    }
}

/// One explicit owner of a provider attempt sequence.
///
/// Holds the identity and attempt number, the request overrides that retries
/// mutate, the connection-reuse policy and its client, and the in-flight
/// telemetry phase. The same state is reused across native-constraint fallback;
/// [`Self::begin_turn`] resets per-request retry state without resetting the
/// attempt number. Image-drop and pressure recovery create a new state, which
/// intentionally restarts attempt numbering at 1.
pub(super) struct AttemptState {
    identity: AttemptIdentity,
    overrides: RequestOverrides,
    connection: ConnectionReuse,
    phase: AttemptPhase,
}

impl AttemptState {
    /// Reset per-request retry state on entry to one `complete_turn` call.
    ///
    /// The attempt number and identity stay with the sequence, so
    /// native-constraint fallback continues numbering. A connection-reuse
    /// disable is terminal only for the call that incurred it.
    fn begin_turn(&mut self, config: &ResolvedModelConfig, client: reqwest::Client) {
        self.overrides = RequestOverrides::new(
            config.model_config.max_output_tokens,
            config.model_config.reasoning_max_tokens,
        );
        self.connection = ConnectionReuse::enabled(client);
        self.phase = AttemptPhase::Idle;
    }
}

/// Outcome of one provider attempt, driving the bounded retry loop.
#[expect(
    clippy::large_enum_variant,
    reason = "a completed turn is the normal payload; boxing adds an allocation to every attempt"
)]
enum AttemptResult {
    /// The turn completed; return the `TurnResult`.
    Completed(TurnResult),
    /// The attempt failed but a retry is scheduled; continue the loop.
    RetryNeeded,
    /// The attempt failed terminally; return the error.
    Terminal(anyhow::Error),
}

fn abort_stream_after_attempt(
    outcome: AttemptResult,
    delta_sink: &mut Option<&mut dyn ProviderStreamSink>,
) -> AttemptResult {
    if matches!(outcome, AttemptResult::Completed(_)) {
        return outcome;
    }
    if let Some(sink) = delta_sink.as_mut()
        && let Err(error) = sink.abort()
    {
        return AttemptResult::Terminal(error);
    }
    outcome
}

/// A non-2xx body and, when the read did not complete, its typed cause.
struct FailureBody {
    body: String,
    failure: Option<BodyReadFailure>,
}

/// Shared first-token timestamp for one in-flight provider attempt.
///
/// The probe records the first observed assistant text delta and the attempt
/// derives elapsed milliseconds against the same start used for `total_ms`.
#[derive(Debug, Clone)]
struct FirstTokenClock {
    first_at: Arc<OnceLock<Instant>>,
}

impl FirstTokenClock {
    fn new() -> Self {
        Self {
            first_at: Arc::new(OnceLock::new()),
        }
    }

    fn record(&self) {
        let _recorded = self.first_at.set(Instant::now());
    }

    fn elapsed_ms(&self, started: Instant) -> Option<u64> {
        self.first_at.get().map(|at| {
            u64::try_from(at.saturating_duration_since(started).as_millis()).unwrap_or(u64::MAX)
        })
    }
}

/// Provider stream probe that records the first observed assistant text delta.
struct FirstTokenProbe<'a> {
    clock: FirstTokenClock,
    inner: Option<&'a mut dyn ProviderStreamSink>,
}

impl ProviderStreamSink for FirstTokenProbe<'_> {
    fn text_delta(&mut self, id: Option<&str>, delta: &str) -> anyhow::Result<()> {
        self.clock.record();
        self.inner
            .as_mut()
            .map_or_else(|| Ok(()), |sink| sink.text_delta(id, delta))
    }

    fn abort(&mut self) -> anyhow::Result<()> {
        self.inner
            .as_mut()
            .map_or_else(|| Ok(()), |sink| sink.abort())
    }
}

/// Emits a bounded start/phase record immediately and closes the attempt when
/// the provider operation finishes or is cancelled.
struct InFlightAttempt<'a, F: FnMut(AgentRunnerTelemetryEvent)> {
    reporter: &'a mut F,
    identity: AttemptIdentity,
    provider: Option<crate::config::model::ModelProvider>,
    model: String,
    started_at: Timestamp,
    total_start: Instant,
    request_start: Instant,
    request_ms: Option<u64>,
    parse_start: Option<Instant>,
    first_token: FirstTokenClock,
    phase: &'a mut AttemptPhase,
    status_code: Option<u16>,
    history_items: usize,
    request_overrides: RequestOverridesSnapshot,
}

impl<'a, F: FnMut(AgentRunnerTelemetryEvent)> InFlightAttempt<'a, F> {
    fn new(
        reporter: &'a mut F,
        config: &ResolvedModelConfig,
        identity: &AttemptIdentity,
        history_items: usize,
        request_overrides: &RequestOverrides,
        phase: &'a mut AttemptPhase,
    ) -> Self {
        let started_at = Timestamp::now();
        let total_start = Instant::now();
        let request_start = Instant::now();
        let mut attempt = Self {
            reporter,
            identity: identity.clone(),
            provider: crate::clients::provider_strategy::ProviderStrategy::from_config(config)
                .provider(),
            model: config.model_config.model.clone(),
            started_at,
            total_start,
            request_start,
            request_ms: None,
            parse_start: None,
            first_token: FirstTokenClock::new(),
            phase,
            status_code: None,
            history_items,
            request_overrides: RequestOverridesSnapshot::from(request_overrides),
        };
        *attempt.phase = AttemptPhase::AwaitingHeaders;
        attempt.report_in_flight();
        let operation_start = Instant::now();
        attempt.total_start = operation_start;
        attempt.request_start = operation_start;
        attempt.first_token = FirstTokenClock::new();
        attempt
    }

    fn report_in_flight(&mut self) {
        (self.reporter)(AgentRunnerTelemetryEvent::ApiAttemptInFlight(
            ApiAttemptInFlightTelemetry {
                task_id: self.identity.task_id.clone(),
                turn_index: self.identity.turn_index,
                attempt: self.identity.attempt,
                provider: self.provider,
                model: self.model.clone(),
                started_at: self.started_at,
                phase: self
                    .phase
                    .active()
                    .unwrap_or(ApiAttemptPhase::AwaitingHeaders),
                status_code: self.status_code,
            },
        ));
    }

    fn headers_received(&mut self, status_code: u16, request_ms: u64) {
        self.request_ms = Some(request_ms);
        self.status_code = Some(status_code);
        *self.phase = AttemptPhase::ReadingBody;
        let telemetry_start = Instant::now();
        self.report_in_flight();
        if let Some(total_start) = self.total_start.checked_add(telemetry_start.elapsed()) {
            self.total_start = total_start;
        }
        self.parse_start = Some(Instant::now());
    }

    fn request_ms(&self) -> u64 {
        self.request_ms
            .unwrap_or_else(|| elapsed_ms(self.request_start))
    }

    fn parse_ms(&self) -> u64 {
        self.parse_start.map_or(0, elapsed_ms)
    }

    fn total_ms(&self) -> u64 {
        elapsed_ms(self.total_start)
    }

    fn finish(&mut self, mut attempt: ApiAttemptTelemetry) {
        attempt.phase = (*self.phase).active();
        attempt.first_token_ms = self.first_token.elapsed_ms(self.total_start);
        *self.phase = AttemptPhase::Finished;
        (self.reporter)(AgentRunnerTelemetryEvent::ApiAttempt(attempt));
    }

    fn report(&mut self, event: AgentRunnerTelemetryEvent) {
        (self.reporter)(event);
    }

    fn purpose_fields(
        &self,
    ) -> (
        Option<crate::types::TurnUsagePurpose>,
        Option<String>,
        Option<u32>,
    ) {
        self.identity.purpose_fields()
    }
}

impl<F: FnMut(AgentRunnerTelemetryEvent)> Drop for InFlightAttempt<'_, F> {
    fn drop(&mut self) {
        let Some(phase) = (*self.phase).active() else {
            return;
        };

        let request_ms = self.request_ms();
        let parse_ms = self.parse_ms();
        let total_ms = self.total_ms();
        let history_items = self.history_items;
        let status_code = self.status_code;
        let request_overrides = self.request_overrides.clone();
        let (purpose, compaction_id, summary_step) = self.purpose_fields();
        *self.phase = AttemptPhase::Finished;
        (self.reporter)(AgentRunnerTelemetryEvent::ApiAttempt(ApiAttemptTelemetry {
            turn_index: self.identity.turn_index,
            attempt: self.identity.attempt,
            request_ms,
            parse_ms,
            total_ms,
            first_token_ms: self.first_token.elapsed_ms(self.total_start),
            history_items,
            status_code,
            error: Some(format!(
                "provider attempt cancelled while {}",
                phase.as_str()
            )),
            usage: None,
            usage_presence: UsagePresence::Unreported,
            provider: self.provider,
            model: self.model.clone(),
            response_model: None,
            termination: None,
            terminal_class: Some(ApiAttemptTerminalClass::Cancelled),
            provider_request_id: None,
            responses_failed: None,
            phase: Some(phase),
            request_overrides,
            purpose,
            compaction_id,
            summary_step,
        }));
    }
}

impl AgentRunner {
    pub(super) fn new(backend: Backend, config: &ResolvedModelConfig) -> Self {
        Self {
            backend,
            client: std::sync::RwLock::new(build_http_client(config, false)),
            retry_policy: RetryPolicy::default(),
            stall_window: STALL_WINDOW,
        }
    }

    fn http_client(&self) -> reqwest::Client {
        match self.client.read() {
            Ok(client) => client.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn replace_http_client(&self, client: reqwest::Client) {
        match self.client.write() {
            Ok(mut current) => *current = client,
            Err(poisoned) => *poisoned.into_inner() = client,
        }
    }

    pub(super) const fn backend(&self) -> Backend {
        self.backend
    }

    /// Start a provider attempt sequence for one recovery boundary.
    pub(super) fn new_attempt_state(
        &self,
        session_id: uuid::Uuid,
        task_id: uuid::Uuid,
        turn_index: u32,
        purpose: Option<AttemptPurpose>,
    ) -> AttemptState {
        AttemptState {
            identity: AttemptIdentity::new_attempt_sequence(
                session_id, task_id, turn_index, purpose,
            ),
            overrides: RequestOverrides::default(),
            connection: ConnectionReuse::enabled(self.http_client()),
            phase: AttemptPhase::Idle,
        }
    }

    async fn send_fixed_once(
        &self,
        client: &reqwest::Client,
        config: &ResolvedModelConfig,
        session_id: uuid::Uuid,
        request: Vec<u8>,
    ) -> anyhow::Result<reqwest::Response> {
        match tokio::time::timeout(
            self.stall_window,
            self.backend.send_request_json(
                client,
                config,
                session_id,
                request,
                ProxyRequestClass::Reuse,
            ),
        )
        .await
        {
            Ok(result) => result,
            Err(_elapsed) => Err(ResponseStall::new(
                config.model_config.model.clone(),
                StallPhase::Connect,
                self.stall_window,
                0,
            )
            .into()),
        }
    }

    /// Send one prebuilt request body and parse its response.
    ///
    /// This path is for request reuse, where the body must stay byte-for-byte
    /// as captured. It has no retry loop, except that a user-approved TLS
    /// trust save permits one retry with the rebuilt client.
    pub(super) async fn fixed_turn(
        &self,
        config: &ResolvedModelConfig,
        session_id: uuid::Uuid,
        request: Vec<u8>,
    ) -> anyhow::Result<TurnResult> {
        let mut client = self.http_client();
        let response = match self
            .send_fixed_once(&client, config, session_id, request.clone())
            .await
        {
            Ok(response) => response,
            Err(error) if crate::clients::tls::is_untrusted_error(&error) => {
                if !crate::clients::tls::offer_trust(&config.model_config.base_url).await? {
                    return Err(error);
                }
                client = build_http_client(config, false);
                self.replace_http_client(client.clone());
                self.send_fixed_once(&client, config, session_id, request)
                    .await?
            },
            Err(error) => return Err(error),
        };
        let status = response.status();
        if status.is_success() {
            return self
                .backend
                .parse_response(
                    response,
                    &config.model_config.model,
                    self.stall_window,
                    &[],
                    None,
                )
                .await
                .map_err(ProviderAttemptError::into_error);
        }
        let headers = response.headers().clone();
        let FailureBody {
            body,
            failure: body_read_failure,
        } = self
            .read_failure_body(response, &config.model_config.model)
            .await;
        let failure = with_body_read_detail(
            HttpFailure {
                status: status.as_u16(),
                headers,
                body,
            },
            body_read_failure.as_ref(),
        );
        Err(api_error_from_failure(config, &failure, body_read_failure).into())
    }

    /// Send one request while bounding the wait for response headers.
    ///
    /// The body reader applies the same deadline per chunk, so this covers the
    /// gap between the request and the first byte of the response.
    async fn send_with_stall_deadline(
        &self,
        client: &reqwest::Client,
        session_id: uuid::Uuid,
        request: &TurnRequest<'_>,
        overrides: &RequestOverrides,
        class: ProxyRequestClass,
    ) -> anyhow::Result<reqwest::Response> {
        match tokio::time::timeout(
            self.stall_window,
            self.backend
                .send_request(client, session_id, request, overrides, class),
        )
        .await
        {
            Ok(result) => result,
            Err(_elapsed) => Err(ResponseStall::new(
                request.config.model_config.model.clone(),
                StallPhase::Connect,
                self.stall_window,
                0,
            )
            .into()),
        }
    }

    pub(super) async fn complete_turn(
        &self,
        request: &TurnRequest<'_>,
        state: &mut AttemptState,
        before_attempt: Option<&HealthCallback>,
        mut report_telemetry: impl FnMut(AgentRunnerTelemetryEvent),
        mut settle_usage: impl FnMut(TurnUsageSettlement),
        mut delta_sink: Option<&mut dyn ProviderStreamSink>,
    ) -> anyhow::Result<TurnResult> {
        state.begin_turn(request.config, self.http_client());
        let request_class = state.identity.proxy_request_class();

        loop {
            if let Some(check) = before_attempt {
                check()?;
            }
            let session_id = state.identity.session_id;
            let mut in_flight = InFlightAttempt::new(
                &mut report_telemetry,
                request.config,
                &state.identity,
                request.history_item_count(),
                &state.overrides,
                &mut state.phase,
            );
            let request_result = self
                .send_with_stall_deadline(
                    state.connection.client(),
                    session_id,
                    request,
                    &state.overrides,
                    request_class,
                )
                .await;
            let request_ms = in_flight.request_ms();

            let outcome = match request_result {
                Ok(response) => {
                    let status_code = response.status().as_u16();
                    in_flight.headers_received(status_code, request_ms);
                    if response.status().is_success() {
                        self.handle_success_response(
                            response,
                            request,
                            &mut in_flight,
                            &mut state.connection,
                            &mut state.overrides,
                            &mut settle_usage,
                            delta_sink
                                .as_mut()
                                .map(|sink| &mut **sink as &mut dyn ProviderStreamSink),
                        )
                        .await
                    } else {
                        self.handle_http_failure(
                            response,
                            request,
                            &mut in_flight,
                            &mut state.overrides,
                            &mut settle_usage,
                        )
                        .await
                    }
                },
                Err(error) => {
                    self.handle_transport_error(
                        error,
                        request.config,
                        &mut in_flight,
                        &mut state.connection,
                        &mut state.overrides,
                    )
                    .await
                },
            };

            let outcome = abort_stream_after_attempt(outcome, &mut delta_sink);
            drop(in_flight);
            match outcome {
                AttemptResult::Completed(turn) => {
                    state.identity.advance();
                    return Ok(turn);
                },
                AttemptResult::RetryNeeded => state.identity.advance(),
                AttemptResult::Terminal(error) => {
                    state.identity.advance();
                    return Err(error);
                },
            }
        }
    }

    /// Parse an accepted 2xx provider body, record per-attempt telemetry, and
    /// either return the completed turn, schedule a retry for a transient
    /// transport failure or `response.failed`, or surface the terminal parse
    /// error.
    #[expect(
        clippy::too_many_lines,
        reason = "accepted-body accounting and retry classification belong to one attempt"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "accepted-body accounting and retry classification share one attempt context"
    )]
    async fn handle_success_response<F>(
        &self,
        response: reqwest::Response,
        request: &TurnRequest<'_>,
        in_flight: &mut InFlightAttempt<'_, F>,
        connection: &mut ConnectionReuse,
        request_overrides: &mut RequestOverrides,
        settle_usage: &mut impl FnMut(TurnUsageSettlement),
        mut delta_sink: Option<&mut dyn ProviderStreamSink>,
    ) -> AttemptResult
    where
        F: FnMut(AgentRunnerTelemetryEvent),
    {
        let retry_forbidden = retry::response_forbids_retry(response.headers());
        let parse_result = {
            let clock = in_flight.first_token.clone();
            let inner = delta_sink
                .as_mut()
                .map(|sink| &mut **sink as &mut dyn ProviderStreamSink);
            let mut probe = FirstTokenProbe { clock, inner };
            self.backend
                .parse_response(
                    response,
                    &request.config.model_config.model,
                    self.stall_window,
                    request.tools,
                    Some(&mut probe),
                )
                .await
        };
        let parse_ms = in_flight.parse_ms();
        let total_ms = in_flight.total_ms();

        let (
            terminal_class,
            usage,
            provider_request_id,
            responses_failed,
            termination,
            response_model,
            error_detail,
        ) = match &parse_result {
            Ok(turn) => (
                ApiAttemptTerminalClass::Completed,
                turn.usage,
                turn.provider_request_id.clone(),
                None,
                turn.termination.clone(),
                turn.response_model.clone(),
                None,
            ),
            Err(error) => (
                error.terminal_class(),
                error.usage(),
                error.provider_request_id().map(str::to_owned),
                error
                    .responses_failed()
                    .map(|failed| Box::new(failed.clone())),
                None,
                None,
                Some(error.telemetry_detail().to_owned()),
            ),
        };
        let body_read_transport = terminal_class == ApiAttemptTerminalClass::Transport;
        let turn_index = in_flight.identity.turn_index;
        let attempt = in_flight.identity.attempt;
        let request_ms = in_flight.request_ms();
        let status_code = in_flight.status_code;

        let settled_model = in_flight.model.clone();
        let settled_provider_request_id = provider_request_id.clone();
        let settled_response_model = response_model.clone();
        let (purpose, compaction_id, summary_step) = in_flight.purpose_fields();

        in_flight.finish(ApiAttemptTelemetry {
            turn_index,
            attempt,
            request_ms,
            parse_ms,
            total_ms,
            first_token_ms: None,
            history_items: in_flight.history_items,
            status_code,
            error: error_detail,
            usage: usage.map(|reported| reported.usage),
            usage_presence: usage_presence(usage),
            provider: in_flight.provider,
            model: in_flight.model.clone(),
            response_model,
            termination,
            terminal_class: Some(terminal_class),
            provider_request_id,
            responses_failed,
            phase: None,
            request_overrides: RequestOverridesSnapshot::from(&*request_overrides),
            purpose,
            compaction_id: compaction_id.clone(),
            summary_step,
        });

        if let Some(usage) = usage {
            settle_usage(TurnUsageSettlement {
                identity: in_flight.identity.clone(),
                terminal_class,
                usage,
                model: settled_model,
                provider_request_id: settled_provider_request_id,
                response_model: settled_response_model,
            });
        }

        match parse_result {
            Ok(turn) => AttemptResult::Completed(turn),
            Err(parse_error) if retry_forbidden => {
                AttemptResult::Terminal(parse_error.into_nonretryable_error())
            },
            Err(parse_error) if body_read_transport => {
                self.schedule_transport_retry(
                    parse_error.into_error(),
                    request.config,
                    in_flight,
                    connection,
                    request_overrides,
                )
                .await
            },
            Err(parse_error) => match self
                .recover_response_failed(parse_error, in_flight, request_overrides)
                .await
            {
                Ok(()) => AttemptResult::RetryNeeded,
                Err(parse_error) => AttemptResult::Terminal(parse_error.into_error()),
            },
        }
    }

    /// Handle a terminal `response.failed` parse error after an accepted HTTP
    /// 2xx. Retries a transient `server_error` under the bounded retry/deadline
    /// policy, or returns the error when the failure is semantic (auth,
    /// invalid-request, quota, context, policy) or retries are exhausted.
    async fn recover_response_failed<F>(
        &self,
        parse_error: ProviderAttemptError,
        in_flight: &mut InFlightAttempt<'_, F>,
        request_overrides: &RequestOverrides,
    ) -> Result<(), ProviderAttemptError>
    where
        F: FnMut(AgentRunnerTelemetryEvent),
    {
        let Some(failed) = parse_error.responses_failed() else {
            return Err(parse_error);
        };
        let decision = retry::classify_response_failed(
            &self.retry_policy,
            failed.error_code.as_deref(),
            failed.error_type.as_deref(),
            in_flight.identity.attempt,
            in_flight.identity.session_id,
        );
        match decision {
            retry::RetryDecision::Retry { status } => {
                let turn_index = in_flight.identity.turn_index;
                in_flight.report(AgentRunnerTelemetryEvent::retry_scheduled(
                    RetryScheduledTelemetry::from_status(
                        &status,
                        turn_index,
                        false,
                        request_overrides,
                    ),
                ));
                in_flight.report(AgentRunnerTelemetryEvent::retry_wait(
                    wait_for_retry(&status, turn_index).await,
                ));
                Ok(())
            },
            retry::RetryDecision::RetryWithOverrides { .. } | retry::RetryDecision::DoNotRetry => {
                Err(parse_error)
            },
        }
    }

    /// Read a non-2xx body under the stall deadline, keeping whatever arrived
    /// so the provider's diagnostic text is still available.
    async fn read_failure_body(&self, response: reqwest::Response, model: &str) -> FailureBody {
        let mut response = response;
        match read_body(&mut response, model, self.stall_window).await {
            BodyReadOutcome::Complete(bytes) => FailureBody {
                body: String::from_utf8_lossy(&bytes).into_owned(),
                failure: None,
            },
            BodyReadOutcome::Stalled(StalledBody { bytes, stall }) => {
                let body = String::from_utf8_lossy(&bytes).into_owned();
                let failure = BodyReadFailure::stalled(stall.with_preview(&bytes));
                FailureBody {
                    body,
                    failure: Some(failure),
                }
            },
            BodyReadOutcome::Failed(FailedBody { bytes, error }) => FailureBody {
                body: String::from_utf8_lossy(&bytes).into_owned(),
                failure: Some(BodyReadFailure::failed(error)),
            },
        }
    }

    /// Handle a non-2xx HTTP response: record attempt telemetry, then classify
    /// the failure for retry (rate-limit, overload, context overflow) or return
    /// it as an `ApiError`.
    async fn handle_http_failure<F>(
        &self,
        response: reqwest::Response,
        request: &TurnRequest<'_>,
        in_flight: &mut InFlightAttempt<'_, F>,
        request_overrides: &mut RequestOverrides,
        settle_usage: &mut impl FnMut(TurnUsageSettlement),
    ) -> AttemptResult
    where
        F: FnMut(AgentRunnerTelemetryEvent),
    {
        let headers = response.headers().clone();
        let FailureBody {
            body,
            failure: body_read_failure,
        } = self
            .read_failure_body(response, &request.config.model_config.model)
            .await;
        let failure = HttpFailure {
            status: in_flight.status_code.unwrap_or_default(),
            headers,
            body,
        };
        let usage = self.backend.reported_usage(failure.body.as_bytes());
        let terminal_class = body_read_terminal_class(body_read_failure.as_ref());
        let error =
            http_failure_telemetry_text(failure.status, &failure.body, body_read_failure.as_ref());
        let turn_index = in_flight.identity.turn_index;
        let attempt = in_flight.identity.attempt;
        let (purpose, compaction_id, summary_step) = in_flight.purpose_fields();
        in_flight.finish(ApiAttemptTelemetry {
            turn_index,
            attempt,
            request_ms: in_flight.request_ms(),
            parse_ms: 0,
            total_ms: in_flight.total_ms(),
            first_token_ms: None,
            history_items: in_flight.history_items,
            status_code: in_flight.status_code,
            error: Some(error),
            usage: usage.map(|reported| reported.usage),
            usage_presence: usage_presence(usage),
            provider: in_flight.provider,
            model: in_flight.model.clone(),
            response_model: None,
            termination: None,
            terminal_class: Some(terminal_class),
            provider_request_id: None,
            responses_failed: None,
            phase: None,
            request_overrides: RequestOverridesSnapshot::from(&*request_overrides),
            purpose,
            compaction_id: compaction_id.clone(),
            summary_step,
        });
        if let Some(usage) = usage {
            settle_usage(TurnUsageSettlement {
                identity: in_flight.identity.clone(),
                terminal_class,
                usage,
                model: in_flight.model.clone(),
                provider_request_id: None,
                response_model: None,
            });
        }

        let decision = retry_decision_for_request(
            &self.retry_policy,
            &failure,
            attempt,
            in_flight.identity.session_id,
            request_overrides,
            request.body.is_some(),
        );
        match decision {
            retry::RetryDecision::Retry { status } => {
                in_flight.report(AgentRunnerTelemetryEvent::retry_scheduled(
                    RetryScheduledTelemetry::from_status(
                        &status,
                        turn_index,
                        false,
                        request_overrides,
                    ),
                ));
                in_flight.report(AgentRunnerTelemetryEvent::retry_wait(
                    wait_for_retry(&status, turn_index).await,
                ));
                AttemptResult::RetryNeeded
            },
            retry::RetryDecision::RetryWithOverrides { status, overrides } => {
                in_flight.report(AgentRunnerTelemetryEvent::retry_scheduled(
                    RetryScheduledTelemetry::from_status(&status, turn_index, true, &overrides),
                ));
                in_flight.report(AgentRunnerTelemetryEvent::Compensation(
                    CompensationEventTelemetry::new(CompensationKind::ContextOverflowRetry, None),
                ));
                *request_overrides = overrides;
                in_flight.report(AgentRunnerTelemetryEvent::retry_wait(
                    wait_for_retry(&status, turn_index).await,
                ));
                AttemptResult::RetryNeeded
            },
            retry::RetryDecision::DoNotRetry => {
                let failure = with_body_read_detail(failure, body_read_failure.as_ref());
                AttemptResult::Terminal(
                    api_error_from_failure(request.config, &failure, body_read_failure).into(),
                )
            },
        }
    }

    /// Handle a request-phase transport error: record attempt telemetry, then
    /// offer to pin an untrusted certificate, classify a retryable transport
    /// failure (swapping in a no-reuse client), or return the error as
    /// terminal.
    async fn handle_transport_error<F>(
        &self,
        error: anyhow::Error,
        config: &ResolvedModelConfig,
        in_flight: &mut InFlightAttempt<'_, F>,
        connection: &mut ConnectionReuse,
        request_overrides: &mut RequestOverrides,
    ) -> AttemptResult
    where
        F: FnMut(AgentRunnerTelemetryEvent),
    {
        let error_detail = format!("{error:#}");
        debug!(
            target: "cake",
            error = %error_detail,
            "API request failed before receiving an HTTP response"
        );

        let terminal_class = if error_is_timeout(&error) {
            ApiAttemptTerminalClass::Timeout
        } else {
            ApiAttemptTerminalClass::Transport
        };
        let turn_index = in_flight.identity.turn_index;
        let attempt = in_flight.identity.attempt;
        let (purpose, compaction_id, summary_step) = in_flight.purpose_fields();
        in_flight.finish(ApiAttemptTelemetry {
            turn_index,
            attempt,
            request_ms: in_flight.request_ms(),
            parse_ms: 0,
            total_ms: in_flight.total_ms(),
            first_token_ms: None,
            history_items: in_flight.history_items,
            status_code: None,
            error: Some(error_detail),
            usage: None,
            usage_presence: UsagePresence::Unreported,
            provider: in_flight.provider,
            model: in_flight.model.clone(),
            response_model: None,
            termination: None,
            terminal_class: Some(terminal_class),
            provider_request_id: None,
            responses_failed: None,
            phase: None,
            request_overrides: RequestOverridesSnapshot::from(&*request_overrides),
            purpose,
            compaction_id,
            summary_step,
        });

        if crate::clients::tls::is_verification_error(&error) {
            if crate::clients::tls::is_untrusted_error(&error) {
                match crate::clients::tls::offer_trust(&config.model_config.base_url).await {
                    Ok(true) => {
                        let client = build_http_client(config, false);
                        self.replace_http_client(client.clone());
                        *connection = ConnectionReuse::enabled(client);
                        return AttemptResult::RetryNeeded;
                    },
                    Ok(false) => {},
                    Err(trust_error) => {
                        eprintln!("warning: could not save TLS trust: {trust_error}");
                    },
                }
            }
            return AttemptResult::Terminal(error);
        }

        self.schedule_transport_retry(error, config, in_flight, connection, request_overrides)
            .await
    }

    /// Schedule the bounded retry for a transient transport failure, or
    /// return it terminal.
    ///
    /// Shared by the request phase (before any HTTP response) and the accepted
    /// body-read phase, so both use the same classifier, retry cap, backoff,
    /// and stale-connection no-reuse policy. Only one of the two phases can
    /// fail for a given attempt, so a body-read failure cannot be retried
    /// twice, and no tool call has run when this is reached because the
    /// accepted body is fully buffered before the turn returns.
    async fn schedule_transport_retry<F>(
        &self,
        error: anyhow::Error,
        config: &ResolvedModelConfig,
        in_flight: &mut InFlightAttempt<'_, F>,
        connection: &mut ConnectionReuse,
        request_overrides: &mut RequestOverrides,
    ) -> AttemptResult
    where
        F: FnMut(AgentRunnerTelemetryEvent),
    {
        let turn_index = in_flight.identity.turn_index;
        match retry::classify_transport_error(
            &self.retry_policy,
            &error,
            in_flight.identity.attempt,
            in_flight.identity.session_id,
        ) {
            retry::RetryDecision::Retry { status } => {
                if retry::should_disable_connection_reuse(&error) {
                    connection.disable(config);
                }
                in_flight.report(AgentRunnerTelemetryEvent::retry_scheduled(
                    RetryScheduledTelemetry::from_status(
                        &status,
                        turn_index,
                        false,
                        request_overrides,
                    ),
                ));
                in_flight.report(AgentRunnerTelemetryEvent::retry_wait(
                    wait_for_retry(&status, turn_index).await,
                ));
                AttemptResult::RetryNeeded
            },
            retry::RetryDecision::RetryWithOverrides { status, overrides } => {
                in_flight.report(AgentRunnerTelemetryEvent::retry_scheduled(
                    RetryScheduledTelemetry::from_status(&status, turn_index, true, &overrides),
                ));
                *request_overrides = overrides;
                in_flight.report(AgentRunnerTelemetryEvent::retry_wait(
                    wait_for_retry(&status, turn_index).await,
                ));
                AttemptResult::RetryNeeded
            },
            retry::RetryDecision::DoNotRetry => AttemptResult::Terminal(error),
        }
    }
}

/// Presence marker for an attempt record: the reported usage's own presence, or
/// `unreported` when the attempt reported no usage at all.
const fn usage_presence(usage: Option<ReportedUsage>) -> UsagePresence {
    match usage {
        Some(reported) => reported.presence,
        None => UsagePresence::Unreported,
    }
}

fn body_read_terminal_class(
    body_read_failure: Option<&BodyReadFailure>,
) -> ApiAttemptTerminalClass {
    body_read_failure.map_or(ApiAttemptTerminalClass::Http, |body_read_failure| {
        if body_read_failure.is_stalled() || body_read_failure.error().is_some_and(error_is_timeout)
        {
            ApiAttemptTerminalClass::Timeout
        } else {
            ApiAttemptTerminalClass::Http
        }
    })
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

async fn wait_for_retry(status: &RetryStatus, turn_index: u32) -> RetryWaitTelemetry {
    debug!(
        target: "cake",
        reason = ?status.reason,
        detail = %status.detail,
        delay_ms = status.delay.as_millis(),
        attempt = status.attempt,
        max_attempts = status.max_retries,
        "Retrying API request"
    );

    let started_at = Timestamp::now();
    let start = Instant::now();
    if !status.delay.is_zero() {
        sleep(status.delay).await;
    }
    RetryWaitTelemetry {
        turn_index,
        attempt: status.attempt,
        started_at,
        completed_at: Timestamp::now(),
        duration_ms: elapsed_ms(start),
    }
}

fn http_failure_telemetry_text(
    status: u16,
    body: &str,
    body_read_failure: Option<&BodyReadFailure>,
) -> String {
    match body_read_failure {
        Some(body_read_failure) if body.is_empty() => {
            format!("{status} {}", body_read_failure.telemetry_detail())
        },
        Some(body_read_failure) => {
            format!("{status} {}\n{body}", body_read_failure.telemetry_detail())
        },
        None => format!("{status} {body}"),
    }
}

fn with_body_read_detail(
    failure: HttpFailure,
    body_read_failure: Option<&BodyReadFailure>,
) -> HttpFailure {
    match body_read_failure {
        Some(body_read_failure) => {
            let detail = if failure.body.is_empty() {
                body_read_failure.terminal_detail()
            } else {
                body_read_failure.telemetry_detail()
            };
            let body = if failure.body.is_empty() {
                detail
            } else {
                format!("{detail}\n\n{}", failure.body)
            };
            HttpFailure { body, ..failure }
        },
        None => failure,
    }
}

fn retry_decision_for_request(
    policy: &retry::RetryPolicy,
    failure: &retry::HttpFailure,
    attempt: u32,
    session_id: uuid::Uuid,
    overrides: &RequestOverrides,
    fixed_body: bool,
) -> retry::RetryDecision {
    let decision = retry::classify_http_failure(policy, failure, attempt, session_id, overrides);
    if fixed_body && matches!(decision, retry::RetryDecision::RetryWithOverrides { .. }) {
        retry::RetryDecision::DoNotRetry
    } else {
        decision
    }
}

fn api_error_from_failure(
    config: &ResolvedModelConfig,
    failure: &HttpFailure,
    body_read_failure: Option<BodyReadFailure>,
) -> crate::exit_code::ApiError {
    debug!(target: "cake", "{}", failure.body);

    let verdict = termination::classify(
        IntendedLimits::default(),
        TurnEvidence::HttpFailure {
            status: failure.status,
            body: &failure.body,
        },
    );
    let input_overflow = match verdict.outcome {
        TerminationOutcome::InputDoesNotFit(overflow) => Some(overflow),
        _ => None,
    };

    crate::exit_code::ApiError {
        status: failure.status,
        body: format_api_error_body(&config.model_config.model, &failure.body),
        input_overflow,
        retry_forbidden: retry::response_forbids_retry(&failure.headers),
        body_read_failure,
    }
}

fn format_api_error_body(model: &str, error_text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(error_text)
        && let Ok(formatted) = serde_json::to_string_pretty(&value)
    {
        return format!("{model}\n\n{formatted}");
    }
    format!("{model}\n\n{error_text}")
}
