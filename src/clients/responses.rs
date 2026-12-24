use tracing::{trace, warn};

use crate::clients::agent::TurnResult;
use crate::clients::backend::{ResponseDecodeError, ResponseParseError};
use crate::clients::image_budget::verify_request_images;
use crate::clients::provider_edge::{TurnRequest, map_usage, reported_usage};
use crate::clients::provider_strategy::ProviderStrategy;
use crate::clients::provider_stream::ProviderStreamSink;
use crate::clients::response_stall::{BodyReadOutcome, read_body, read_body_with_chunk};
use crate::clients::responses_types::{
    ApiResponse, ApiResponseEnvelope, ApiUsage, OutputContent, OutputMessage, ReasoningConfig,
    Request, ResponsesApiInputItem, ResponsesFunctionCallOutput, ResponsesMessageContent,
    ResponsesReasoningSummary, ResponsesTool, TextConfig, TextFormat,
};
use crate::clients::retry::RequestOverrides;
use crate::clients::sse::{SseDecoder, is_event_stream_response};
use crate::clients::tools::Tool;
use crate::session_telemetry::{
    ProviderTermination, ResponsesFailedMetadata, TerminationClassification,
};
use crate::types::{
    ConversationItem, ImagePart, ReasoningContentKind, ReasoningSummary, ReportedUsage, Role,
};

/// Build the exact provider-transformed JSON body sent to the Responses API.
///
/// Keeping construction separate from transport lets opt-in diagnostics show
/// the effective wire request without duplicating provider transformation.
///
/// The body is serialized straight from the typed request so `f32` sampling
/// fields keep their exact provider-facing form; round-tripping through
/// `serde_json::Value` would promote each `f32` to an `f64` (for example
/// turning `0.9` into `0.8999999761581421`) on the wire. Diagnostics parse
/// these bytes rather than re-serializing a promoted value.
pub(super) fn build_request_json(
    request: &TurnRequest<'_>,
    overrides: &RequestOverrides,
) -> anyhow::Result<Vec<u8>> {
    let config = request.config;
    let tools = request.tools;
    if config.model_config.supports_images {
        verify_request_images(request.history)?;
    }
    let strategy = ProviderStrategy::from_config(config);
    let provider_config = strategy.responses_provider_config();

    let max_output_tokens = overrides
        .max_output_tokens
        .or(config.model_config.max_output_tokens);
    let reasoning_max_tokens = overrides
        .reasoning_max_tokens
        .or(config.model_config.reasoning_max_tokens);

    let reasoning_effort = config.model_config.reasoning_effort;
    let reasoning_summary = config.model_config.reasoning_summary.clone();
    let reasoning = (reasoning_effort.is_some()
        || reasoning_summary.is_some()
        || reasoning_max_tokens.is_some())
    .then_some(ReasoningConfig {
        effort: reasoning_effort,
        summary: reasoning_summary,
        max_tokens: reasoning_max_tokens,
    });

    let (instructions, non_system_history) = extract_instructions(request.history)?;

    let prompt = Request {
        model: &config.model_config.model,
        store: None,
        stream: request.stream.then_some(true),
        input: build_input(non_system_history, config.model_config.supports_images),
        instructions,
        temperature: config.model_config.temperature,
        top_p: config.model_config.top_p,
        top_k: config.model_config.top_k,
        max_output_tokens,
        tools: convert_tools(tools, strategy.responses_tool_strict()),
        tool_choice: if tools.is_empty() {
            None
        } else {
            Some(request.tool_choice.unwrap_or_default().as_str().to_string())
        },
        provider: provider_config,
        reasoning,
        text: request.constraint.map(|constraint| TextConfig {
            format: TextFormat {
                format_type: "json_schema",
                name: constraint.name,
                strict: true,
                schema: constraint.schema,
            },
        }),
    };

    serde_json::to_vec(&prompt).map_err(Into::into)
}

fn convert_tools(tools: &[Tool], strict: Option<bool>) -> Option<Vec<ResponsesTool<'_>>> {
    if tools.is_empty() {
        return None;
    }
    Some(
        tools
            .iter()
            .map(|tool| ResponsesTool { tool, strict })
            .collect(),
    )
}

/// Decode the Responses API envelope, attaching a bounded preview of the raw
/// body to the error when the 2xx body is not the expected JSON shape.
fn parse_response_envelope(bytes: &[u8]) -> anyhow::Result<ApiResponseEnvelope> {
    serde_json::from_slice::<ApiResponseEnvelope>(bytes).map_err(|error| {
        ResponseDecodeError::new(
            "Responses API",
            bytes,
            reported_usage::<ApiUsage>(bytes),
            error,
        )
        .into()
    })
}

/// Parse an HTTP response from the Responses API into a `TurnResult`.
///
/// # Errors
///
/// Returns an error if the response body cannot be read or deserialized. A
/// deserialization failure carries a bounded preview of the raw body so an
/// opaque provider or proxy 2xx (empty body, HTML error page, wrong envelope)
/// is diagnosable from the error text instead of reqwest's generic
/// "error decoding response body".
pub(super) async fn parse_response(
    response: reqwest::Response,
    model: &str,
    stall_window: std::time::Duration,
    sink: Option<&mut dyn ProviderStreamSink>,
) -> anyhow::Result<TurnResult> {
    let is_sse = is_event_stream_response(&response);
    let mut response = response;
    if is_sse {
        return parse_streaming_http_response(&mut response, model, stall_window, sink).await;
    }
    match read_body(&mut response, model, stall_window).await {
        BodyReadOutcome::Complete(bytes) => parse_body_bytes(&bytes, is_sse),
        BodyReadOutcome::Stalled(stalled) => match parse_body_bytes(&stalled.bytes, is_sse) {
            Ok(turn) => Ok(turn),
            Err(error) if error.downcast_ref::<ResponsesStreamFailed>().is_some() => Err(error),
            Err(_) => Err(stalled.stall.with_preview(&stalled.bytes).into()),
        },
        BodyReadOutcome::Failed(failed) => Err(failed.error),
    }
}

fn parse_body_bytes(bytes: &[u8], is_event_stream: bool) -> anyhow::Result<TurnResult> {
    if is_event_stream {
        let body = String::from_utf8_lossy(bytes);
        return parse_streaming_response(&body);
    }

    parse_json_or_sse_body(bytes)
}

/// Parses a response body that was not advertised as an SSE stream.
fn parse_json_or_sse_body(body: &[u8]) -> anyhow::Result<TurnResult> {
    if looks_like_sse_body(body) {
        let body = String::from_utf8_lossy(body);
        return parse_streaming_response(&body);
    }

    parse_json_response(body)
}

/// Parses a non-streaming Responses API JSON response body.
fn parse_json_response(body: &[u8]) -> anyhow::Result<TurnResult> {
    let envelope = parse_response_envelope(body)?;
    let api_response = envelope.response;
    let termination = responses_termination(
        envelope.status.as_deref(),
        api_response
            .output
            .iter()
            .filter_map(|output| output.status.as_deref()),
        envelope
            .incomplete_details
            .as_ref()
            .and_then(|details| details.reason.as_deref()),
        response_contains_refusal(&api_response),
    );
    trace!(target: "cake", "{api_response:?}");

    if api_response.id.is_none() {
        warn!(
            target: "cake",
            "Responses API response is missing 'id' field; this may indicate a provider incompatibility"
        );
    }

    let response_id = api_response.id.as_deref().unwrap_or("<missing id>");
    let usage = api_response
        .usage
        .as_ref()
        .map(|usage| map_usage(usage, response_id));
    let response_model = api_response.model.clone();
    let items = parse_output_items(&api_response)
        .map_err(|error| anyhow::Error::new(ResponseParseError::new(error, usage)))?;

    Ok(TurnResult {
        items,
        usage,
        termination,
        provider_request_id: api_response.id,
        response_model,
        consumed_sources: Vec::new(),
        streamed_text: false,
        streamed_message_ids: Vec::new(),
    })
}

/// Terminal event observed while decoding a streaming Responses API body.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StreamTerminal {
    #[default]
    None,
    Completed,
    Incomplete,
    Failed,
}

impl StreamTerminal {
    const fn event_name(self) -> &'static str {
        match self {
            Self::None => "no terminal event",
            Self::Completed => "response.completed",
            Self::Incomplete => "response.incomplete",
            Self::Failed => "response.failed",
        }
    }

    const fn status_fallback(self) -> Option<&'static str> {
        match self {
            Self::Incomplete => Some("incomplete"),
            Self::None | Self::Completed | Self::Failed => None,
        }
    }
}

const STREAM_OUTPUT_ITEM_DIAGNOSTIC_LIMIT: usize = 400;

#[derive(Debug)]
struct StreamOutputItemDecodeFailure {
    output_index: usize,
    reason: String,
    preview_len: usize,
    preview: String,
}

struct StreamTerminalOutputDecodeFailure {
    reason: String,
    preview_len: usize,
    preview: String,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "malformed Responses API streamed output item at output[{output_index}] in response {response_id}: {reason}; first {preview_len} bytes: {preview:?}"
)]
struct MalformedStreamOutputItemError {
    response_id: String,
    output_index: usize,
    reason: String,
    preview_len: usize,
    preview: String,
}

impl MalformedStreamOutputItemError {
    fn telemetry_detail(&self) -> String {
        format!(
            "malformed Responses API streamed output item at output[{}]",
            self.output_index
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "malformed Responses API streamed terminal output in response {response_id}: {reason}; first {preview_len} bytes: {preview:?}"
)]
struct MalformedStreamTerminalOutputError {
    response_id: String,
    reason: String,
    preview_len: usize,
    preview: String,
}

impl MalformedStreamTerminalOutputError {
    fn telemetry_detail() -> String {
        "malformed Responses API streamed terminal output".to_string()
    }
}

/// Mutable state accumulated while decoding a streaming Responses API body.
#[derive(Default)]
struct StreamAccumulator {
    response_id: Option<String>,
    /// The provider's own model identifier from the terminal response object.
    model: Option<String>,
    status: Option<String>,
    incomplete_reason: Option<String>,
    usage: Option<ApiUsage>,
    output: Vec<OutputMessage>,
    output_text: String,
    terminal: StreamTerminal,
    output_item_count: usize,
    output_item_decode_failure: Option<StreamOutputItemDecodeFailure>,
    terminal_output_decode_failure: Option<StreamTerminalOutputDecodeFailure>,
    streamed_text: bool,
    streamed_refusal: bool,
}

struct TextDeltaEvent {
    id: Option<String>,
    text: String,
}

fn bounded_diagnostic_text(value: &str) -> (usize, String) {
    let preview_len = value.len().min(STREAM_OUTPUT_ITEM_DIAGNOSTIC_LIMIT);
    (
        preview_len,
        String::from_utf8_lossy(&value.as_bytes()[..preview_len]).into_owned(),
    )
}

fn bounded_json_preview(value: &serde_json::Value) -> (usize, String) {
    serde_json::to_string(value).map_or_else(
        |_| bounded_diagnostic_text("<unserializable item>"),
        |value| bounded_diagnostic_text(&value),
    )
}

fn record_output_item_decode_failure(
    accumulator: &mut StreamAccumulator,
    output_index: usize,
    reason: &str,
    item: Option<&serde_json::Value>,
) {
    if accumulator.output_item_decode_failure.is_some() {
        return;
    }

    let (preview_len, preview) = item.map_or((0, String::new()), bounded_json_preview);
    let (_, reason) = bounded_diagnostic_text(reason);
    accumulator.output_item_decode_failure = Some(StreamOutputItemDecodeFailure {
        output_index,
        reason,
        preview_len,
        preview,
    });
}

fn record_terminal_output_decode_failure(
    accumulator: &mut StreamAccumulator,
    reason: &str,
    output: &serde_json::Value,
) {
    if accumulator.terminal_output_decode_failure.is_some() {
        return;
    }

    let (preview_len, preview) = bounded_json_preview(output);
    let (_, reason) = bounded_diagnostic_text(reason);
    accumulator.terminal_output_decode_failure = Some(StreamTerminalOutputDecodeFailure {
        reason,
        preview_len,
        preview,
    });
}

async fn parse_streaming_http_response(
    response: &mut reqwest::Response,
    model: &str,
    stall_window: std::time::Duration,
    mut sink: Option<&mut dyn ProviderStreamSink>,
) -> anyhow::Result<TurnResult> {
    let mut accumulator = StreamAccumulator::default();
    let mut decoder = SseDecoder::default();
    let outcome = read_body_with_chunk(response, model, stall_window, |chunk| {
        decoder.push(chunk, &mut |data| {
            apply_stream_data(&mut accumulator, data, &mut sink)
        })
    })
    .await?;
    if matches!(&outcome, BodyReadOutcome::Complete(_)) {
        decoder.finish(&mut |data| apply_stream_data(&mut accumulator, data, &mut sink))?;
    }

    match outcome {
        BodyReadOutcome::Complete(_) => {
            ensure_stream_terminal(&accumulator)?;
            finalize_stream(accumulator)
        },
        BodyReadOutcome::Stalled(_) if accumulator.terminal != StreamTerminal::None => {
            finalize_stream(accumulator)
        },
        BodyReadOutcome::Stalled(stalled) => Err(stalled.stall.with_preview(&stalled.bytes).into()),
        BodyReadOutcome::Failed(failed) => Err(failed.error),
    }
}

fn parse_streaming_response(body: &str) -> anyhow::Result<TurnResult> {
    let mut accumulator = StreamAccumulator::default();
    let mut sink = None;
    let mut decoder = SseDecoder::default();

    decoder.push(body.as_bytes(), &mut |data| {
        apply_stream_data(&mut accumulator, data, &mut sink)
    })?;
    decoder.finish(&mut |data| apply_stream_data(&mut accumulator, data, &mut sink))?;

    ensure_stream_terminal(&accumulator)?;
    finalize_stream(accumulator)
}

fn apply_stream_data(
    accumulator: &mut StreamAccumulator,
    data: &str,
    sink: &mut Option<&mut dyn ProviderStreamSink>,
) -> anyhow::Result<()> {
    if data == "[DONE]" {
        return Ok(());
    }
    let event = serde_json::from_str::<serde_json::Value>(data).map_err(|error| {
        stream_parse_error(
            anyhow::anyhow!("failed to parse Responses API SSE event: {error}"),
            accumulator,
        )
    })?;
    match apply_stream_event(accumulator, &event) {
        Ok(delta) => {
            if let Some(delta) = delta
                && let Some(sink) = sink.as_deref_mut()
            {
                sink.text_delta(delta.id.as_deref(), &delta.text)?;
                accumulator.streamed_text = true;
            }
            Ok(())
        },
        Err(error) if error.downcast_ref::<ResponsesStreamFailed>().is_some() => Err(error),
        Err(error) => Err(stream_parse_error(error, accumulator)),
    }
}

/// Applies one SSE event to the running stream state.
fn apply_stream_event(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> anyhow::Result<Option<TextDeltaEvent>> {
    match event.get("type").and_then(serde_json::Value::as_str) {
        Some("response.output_text.delta") => Ok(apply_output_text_delta(accumulator, event)),
        Some("response.refusal.delta") => {
            apply_refusal_delta(accumulator, event);
            Ok(None)
        },
        Some("response.output_item.done") => {
            apply_output_item_done(accumulator, event);
            Ok(None)
        },
        Some(
            kind @ ("response.completed" | "response.incomplete" | "response.failed" | "error"),
        ) => {
            apply_terminal_event(accumulator, event, kind)?;
            Ok(None)
        },
        _ => Ok(None),
    }
}

fn apply_terminal_event(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
    kind: &str,
) -> anyhow::Result<()> {
    match kind {
        "response.completed" => apply_response_completed(accumulator, event),
        "response.incomplete" => apply_response_incomplete(accumulator, event),
        "response.failed" => apply_response_failed_event(accumulator, event),
        "error" => apply_stream_error_event(accumulator, event),
        _ => Ok(()),
    }
}

fn apply_output_text_delta(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> Option<TextDeltaEvent> {
    let delta = event.get("delta").and_then(serde_json::Value::as_str)?;
    if delta.is_empty() {
        return None;
    }
    accumulator.output_text.push_str(delta);
    Some(TextDeltaEvent {
        id: event
            .get("item_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        text: delta.to_string(),
    })
}

fn apply_refusal_delta(accumulator: &mut StreamAccumulator, event: &serde_json::Value) {
    if event
        .get("delta")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|delta| !delta.is_empty())
    {
        accumulator.streamed_refusal = true;
    }
}

fn apply_output_item_done(accumulator: &mut StreamAccumulator, event: &serde_json::Value) {
    let output_index = event
        .get("output_index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or(accumulator.output_item_count);
    accumulator.output_item_count = accumulator.output_item_count.saturating_add(1);

    let Some(item) = event.get("item") else {
        record_output_item_decode_failure(accumulator, output_index, "missing 'item' field", None);
        return;
    };

    match serde_json::from_value::<OutputMessage>(item.clone()) {
        Ok(item) => accumulator.output.push(item),
        Err(error) => record_output_item_decode_failure(
            accumulator,
            output_index,
            &error.to_string(),
            Some(item),
        ),
    }
}

fn apply_response_completed(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    apply_response_terminal(accumulator, StreamTerminal::Completed, event)
}

fn record_terminal(
    accumulator: &mut StreamAccumulator,
    terminal: StreamTerminal,
) -> anyhow::Result<()> {
    if accumulator.terminal != StreamTerminal::None {
        return Err(anyhow::anyhow!(
            "Responses API stream emitted {} after {}",
            terminal.event_name(),
            accumulator.terminal.event_name()
        ));
    }
    accumulator.terminal = terminal;
    Ok(())
}

fn apply_response_metadata(accumulator: &mut StreamAccumulator, response: &serde_json::Value) {
    accumulator.response_id = response
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    accumulator.model = response
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    accumulator.status = response
        .get("status")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    accumulator.incomplete_reason = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    if let Some(usage) = response
        .get("usage")
        .cloned()
        .and_then(|usage| serde_json::from_value::<ApiUsage>(usage).ok())
    {
        accumulator.usage = Some(usage);
    }
    if let Some(output) = response.get("output")
        && !output.is_null()
    {
        match serde_json::from_value::<Vec<OutputMessage>>(output.clone()) {
            Ok(items) if !items.is_empty() => accumulator.output = items,
            Ok(_) => {},
            Err(error) => {
                record_terminal_output_decode_failure(accumulator, &error.to_string(), output);
            },
        }
    }
}

fn apply_response_terminal(
    accumulator: &mut StreamAccumulator,
    terminal: StreamTerminal,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    record_terminal(accumulator, terminal)?;
    let response = event.get("response").cloned().unwrap_or_default();
    apply_response_metadata(accumulator, &response);
    Ok(())
}

fn apply_response_incomplete(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    apply_response_terminal(accumulator, StreamTerminal::Incomplete, event)
}

fn apply_response_failed_event(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    record_terminal(accumulator, StreamTerminal::Failed)?;
    apply_response_failed(event)
}

fn apply_stream_error_event(
    accumulator: &mut StreamAccumulator,
    event: &serde_json::Value,
) -> anyhow::Result<()> {
    record_terminal(accumulator, StreamTerminal::Failed)?;
    let nested_error = event.get("error").filter(|error| error.is_object());
    let field = |key: &str| {
        nested_error
            .and_then(|error| error.get(key))
            .or_else(|| event.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let metadata = ResponsesFailedMetadata {
        provider_request_id: event
            .get("response_id")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                event
                    .get("response")
                    .and_then(|response| response.get("id"))
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_string),
        error_type: nested_error
            .and_then(|error| error.get("type"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        error_code: field("code"),
        error_param: field("param"),
        message: field("message"),
    };
    let response_id = metadata
        .provider_request_id
        .as_deref()
        .or(accumulator.response_id.as_deref())
        .unwrap_or("<missing id>");
    let reported_usage = accumulator
        .usage
        .as_ref()
        .map(|usage| map_usage(usage, response_id));
    Err(anyhow::Error::new(ResponsesStreamFailed {
        metadata,
        retry_forbidden: false,
        reported_usage,
    }))
}

fn apply_response_failed(event: &serde_json::Value) -> anyhow::Result<()> {
    let response = event.get("response");
    let error = response.and_then(|response| response.get("error"));

    let metadata = ResponsesFailedMetadata {
        provider_request_id: response
            .and_then(|response| response.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        error_type: error
            .and_then(|error| error.get("type"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        error_code: error
            .and_then(|error| error.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        error_param: error
            .and_then(|error| error.get("param"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        message: error
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
    };
    let response_id = metadata
        .provider_request_id
        .as_deref()
        .unwrap_or("<missing id>");
    let reported_usage = response
        .and_then(|response| response.get("usage"))
        .cloned()
        .and_then(|usage| serde_json::from_value::<ApiUsage>(usage).ok())
        .map(|usage| map_usage(&usage, response_id));

    Err(anyhow::Error::new(ResponsesStreamFailed {
        metadata,
        retry_forbidden: false,
        reported_usage,
    }))
}

fn stream_parse_error(error: anyhow::Error, accumulator: &StreamAccumulator) -> anyhow::Error {
    let response_id = accumulator.response_id.as_deref().unwrap_or("<missing id>");
    let usage = accumulator
        .usage
        .as_ref()
        .map(|usage| map_usage(usage, response_id));
    anyhow::Error::new(ResponseParseError::new(error, usage))
}

/// Terminal `response.failed` event received after an accepted HTTP 2xx.
///
/// Wraps [`ResponsesFailedMetadata`] so the agent runner can downcast the
/// parse error, classify retryability, and record bounded diagnostics without
/// re-parsing the raw event. The `Display` text is kept stable for users while
/// the structured fields inform telemetry and retry policy.
#[derive(Debug, thiserror::Error)]
pub(super) struct ResponsesStreamFailed {
    pub(super) retry_forbidden: bool,
    pub(super) metadata: ResponsesFailedMetadata,
    pub(super) reported_usage: Option<ReportedUsage>,
}

impl ResponsesStreamFailed {
    fn message(&self) -> &str {
        self.metadata.message.as_deref().unwrap_or("unknown error")
    }

    pub(super) const fn metadata(&self) -> &ResponsesFailedMetadata {
        &self.metadata
    }

    pub(super) const fn usage(&self) -> Option<ReportedUsage> {
        self.reported_usage
    }
}

impl std::fmt::Display for ResponsesStreamFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Responses API stream failed: {}", self.message())
    }
}

fn ensure_stream_terminal(accumulator: &StreamAccumulator) -> anyhow::Result<()> {
    if accumulator.terminal == StreamTerminal::None {
        Err(stream_parse_error(
            anyhow::anyhow!(
                "Responses API stream ended before a terminal response event (response.completed or response.incomplete)"
            ),
            accumulator,
        ))
    } else {
        Ok(())
    }
}

fn malformed_stream_output_item_error(
    failure: StreamOutputItemDecodeFailure,
    response_id: &str,
    usage: Option<ReportedUsage>,
) -> anyhow::Error {
    let (_, response_id) = bounded_diagnostic_text(response_id);
    let error = MalformedStreamOutputItemError {
        response_id,
        output_index: failure.output_index,
        reason: failure.reason,
        preview_len: failure.preview_len,
        preview: failure.preview,
    };
    let telemetry_detail = error.telemetry_detail();
    anyhow::Error::new(ResponseParseError::new_with_telemetry_detail(
        anyhow::Error::new(error),
        usage,
        telemetry_detail,
    ))
}

fn malformed_stream_terminal_output_error(
    failure: StreamTerminalOutputDecodeFailure,
    response_id: &str,
    usage: Option<ReportedUsage>,
) -> anyhow::Error {
    let (_, response_id) = bounded_diagnostic_text(response_id);
    let error = MalformedStreamTerminalOutputError {
        response_id,
        reason: failure.reason,
        preview_len: failure.preview_len,
        preview: failure.preview,
    };
    let telemetry_detail = MalformedStreamTerminalOutputError::telemetry_detail();
    anyhow::Error::new(ResponseParseError::new_with_telemetry_detail(
        anyhow::Error::new(error),
        usage,
        telemetry_detail,
    ))
}

/// Assembles the final `TurnResult` from the accumulated stream state.
///
/// # Errors
///
/// Returns an error when the stream ended before `response.completed` or
/// `response.incomplete`, or when the accumulated output items cannot be parsed
/// into conversation items.
fn finalize_stream(mut accumulator: StreamAccumulator) -> anyhow::Result<TurnResult> {
    let streamed_text = accumulator.streamed_text;
    if !accumulator.output_text.is_empty()
        && !accumulator
            .output
            .iter()
            .any(|item| item.msg_type == "message")
    {
        accumulator.output.push(OutputMessage {
            msg_type: "message".to_string(),
            id: accumulator.response_id.clone(),
            call_id: None,
            name: None,
            arguments: None,
            status: accumulator.status.clone(),
            content: Some(vec![OutputContent {
                content_type: "output_text".to_string(),
                text: Some(accumulator.output_text),
            }]),
            encrypted_content: None,
            summary: None,
        });
    }

    let api_response = ApiResponse {
        id: accumulator.response_id,
        model: accumulator.model,
        output: accumulator.output,
        usage: accumulator.usage,
    };
    let status = accumulator
        .status
        .as_deref()
        .or_else(|| accumulator.terminal.status_fallback());
    let contains_refusal = accumulator.streamed_refusal || response_contains_refusal(&api_response);
    let termination = responses_termination(
        status,
        api_response
            .output
            .iter()
            .filter_map(|output| output.status.as_deref()),
        accumulator.incomplete_reason.as_deref(),
        contains_refusal,
    );
    let response_id = api_response.id.as_deref().unwrap_or("<missing id>");
    let usage = api_response
        .usage
        .as_ref()
        .map(|usage| map_usage(usage, response_id));
    let items = if let Some(failure) = accumulator.output_item_decode_failure {
        Err(malformed_stream_output_item_error(
            failure,
            response_id,
            usage,
        ))
    } else if let Some(failure) = accumulator.terminal_output_decode_failure {
        Err(malformed_stream_terminal_output_error(
            failure,
            response_id,
            usage,
        ))
    } else {
        parse_output_items(&api_response)
            .map_err(|error| anyhow::Error::new(ResponseParseError::new(error, usage)))
    }?;

    Ok(TurnResult {
        items,
        usage,
        termination,
        provider_request_id: api_response.id,
        response_model: api_response.model,
        consumed_sources: Vec::new(),
        streamed_text,
        streamed_message_ids: Vec::new(),
    })
}

fn looks_like_sse_body(body: &[u8]) -> bool {
    let body = String::from_utf8_lossy(body);
    let body = body.trim_start();
    body.starts_with("event:") || body.starts_with("data:")
}

fn responses_termination<'a>(
    envelope_status: Option<&str>,
    item_statuses: impl IntoIterator<Item = &'a str>,
    reason: Option<&str>,
    contains_refusal: bool,
) -> Option<ProviderTermination> {
    let item_statuses = item_statuses.into_iter().collect::<Vec<_>>();
    if envelope_status.is_none()
        && item_statuses.is_empty()
        && reason.is_none()
        && !contains_refusal
    {
        return None;
    }
    let statuses = envelope_status
        .into_iter()
        .chain(item_statuses.iter().copied());
    let classification = classify_response_termination(statuses, reason, contains_refusal);
    Some(ProviderTermination {
        classification,
        provider_status: envelope_status
            .or_else(|| item_statuses.first().copied())
            .map(str::to_string),
        provider_reason: reason.map(str::to_string),
    })
}

fn classify_response_termination<'a>(
    statuses: impl IntoIterator<Item = &'a str>,
    reason: Option<&str>,
    contains_refusal: bool,
) -> TerminationClassification {
    let statuses = statuses.into_iter().collect::<Vec<_>>();
    let has_status = |expected: &[&str]| statuses.iter().any(|status| expected.contains(status));

    if reason == Some("content_filter") || has_status(&["content_filter"]) {
        TerminationClassification::ContentFilter
    } else if contains_refusal
        || matches!(reason, Some("refusal" | "refused" | "failed" | "cancelled"))
        || has_status(&["refusal", "refused", "failed", "cancelled"])
    {
        TerminationClassification::Failed
    } else if matches!(reason, Some("max_output_tokens" | "max_tokens" | "length"))
        || has_status(&["max_output_tokens", "max_tokens", "length"])
    {
        TerminationClassification::TokenLimit
    } else if has_status(&["incomplete", "in_progress", "queued"]) {
        TerminationClassification::Incomplete
    } else if has_status(&["completed"]) {
        TerminationClassification::Completed
    } else {
        TerminationClassification::Unknown
    }
}

fn response_contains_refusal(api_response: &ApiResponse) -> bool {
    api_response.output.iter().any(|output| {
        output.msg_type == "refusal"
            || output
                .content
                .as_ref()
                .is_some_and(|content| content.iter().any(|item| item.content_type == "refusal"))
    })
}

/// Extract the system prompt from the conversation history, returning it
/// separately as the `instructions` field for the Responses API.
///
/// The Responses API expects system-level instructions in a top-level
/// `instructions` field rather than as a message in the `input` array.
///
/// # Invariants
///
/// Returns `None` if no system message exists. Any system message in
/// the history must be first; if one appears at a later index the
/// function returns an error. This protects callers from accidentally
/// sending truncated or malformed conversation history.
fn extract_instructions(
    history: &[ConversationItem],
) -> anyhow::Result<(Option<&str>, &[ConversationItem])> {
    let system_idx = history.iter().position(|item| {
        matches!(
            item,
            ConversationItem::Message {
                role: Role::System,
                ..
            }
        )
    });

    match system_idx {
        Some(0) => {
            let ConversationItem::Message { content, .. } = &history[0] else {
                return Ok((None, history));
            };
            Ok((Some(content.as_str()), &history[1..]))
        },
        Some(idx @ 1..) => anyhow::bail!(
            "invalid Responses API conversation history: system message found at index {idx}; \
             system messages are only valid as the first history item"
        ),
        None => Ok((None, history)),
    }
}

/// Build the input array for the Responses API from conversation history.
///
/// `include_images` mirrors the resolved model's image capability. A model
/// without it receives text-only message and tool-result content, while the
/// stored session keeps the images for a later run.
fn build_input(
    history: &[ConversationItem],
    include_images: bool,
) -> Vec<ResponsesApiInputItem<'_>> {
    history
        .iter()
        .map(|item| ResponsesApiInputItem::from_item(item, include_images))
        .collect()
}

impl<'a> ResponsesApiInputItem<'a> {
    /// Build one input item, optionally carrying its inline images.
    fn from_item(item: &'a ConversationItem, include_images: bool) -> Self {
        match item {
            ConversationItem::Message {
                role,
                content,
                id,
                status,
                images,
                ..
            } => {
                let content_type = if matches!(role, Role::Assistant) {
                    "output_text"
                } else {
                    "input_text"
                };
                let annotations =
                    matches!(role, Role::Assistant).then(Vec::<serde_json::Value>::new);

                let images = if include_images {
                    images.as_slice()
                } else {
                    &[]
                };
                let mut blocks = Vec::with_capacity(images.len() + 1);
                blocks.push(ResponsesMessageContent::text(
                    content_type,
                    content,
                    annotations,
                ));
                blocks.extend(images.iter().map(ResponsesMessageContent::image));

                Self::Message {
                    role: role.as_str(),
                    content: blocks,
                    id: id.as_deref(),
                    status: status.as_deref(),
                }
            },
            ConversationItem::FunctionCall {
                id,
                call_id,
                name,
                arguments,
                ..
            } => Self::FunctionCall {
                id,
                call_id,
                name,
                arguments,
            },
            ConversationItem::FunctionCallOutput {
                call_id,
                output,
                images,
                ..
            } => {
                let images = if include_images {
                    images.as_slice()
                } else {
                    &[]
                };
                Self::FunctionCallOutput {
                    call_id,
                    output: function_call_output(output, images),
                }
            },
            ConversationItem::Reasoning {
                id,
                summary,
                encrypted_content,
                content,
                ..
            } => Self::Reasoning {
                id,
                summary: summary
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|text| ResponsesReasoningSummary {
                        summary_type: &text.summary_type,
                        text: &text.text,
                    })
                    .collect(),
                encrypted_content: encrypted_content.as_deref(),
                content: content.as_deref(),
            },
        }
    }
}

/// The `output` value of a `function_call_output` input item.
///
/// A text-only result stays a bare string; one carrying images becomes an
/// array of a text block plus one image block per image (the native shape
/// verified in Milestone 1).
fn function_call_output<'a>(
    output: &'a str,
    images: &'a [ImagePart],
) -> ResponsesFunctionCallOutput<'a> {
    if images.is_empty() {
        return ResponsesFunctionCallOutput::Text(output);
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    parts.push(ResponsesMessageContent::text("input_text", output, None));
    parts.extend(images.iter().map(ResponsesMessageContent::image));
    ResponsesFunctionCallOutput::Parts(parts)
}

/// Parse the output items from an API response into `ConversationItem` values.
///
/// # Errors
///
/// Returns an error if a function call item is missing required fields.
fn parse_output_items(api_response: &ApiResponse) -> anyhow::Result<Vec<ConversationItem>> {
    let mut items = Vec::new();
    let mut unknown_output_types = Vec::new();
    let response_id = api_response.id.as_deref().unwrap_or("<missing id>");

    for (index, output) in api_response.output.iter().enumerate() {
        match output.msg_type.as_str() {
            "reasoning" => {
                if let Some(id) = &output.id {
                    let summary = output
                        .summary
                        .clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| {
                            output
                                .content
                                .as_ref()
                                .map(|c| {
                                    c.iter()
                                        .filter(|item| {
                                            item.content_type
                                                == ReasoningContentKind::ReasoningText.as_str()
                                        })
                                        .filter_map(|item| item.text.clone())
                                        .map(ReasoningSummary::summary_text)
                                        .collect()
                                })
                                .unwrap_or_default()
                        });

                    let content = output.content.as_ref().map(|c| {
                        c.iter()
                            .map(|item| crate::types::ReasoningContent {
                                content_type: item.content_type.clone().into(),
                                text: item.text.clone(),
                            })
                            .collect()
                    });

                    let timestamp = crate::types::Timestamp::now();
                    items.push(ConversationItem::Reasoning {
                        id: id.clone(),
                        summary: Some(summary),
                        encrypted_content: output.encrypted_content.clone(),
                        content,
                        timestamp: Some(timestamp),
                    });
                } else {
                    warn!(
                        target: "cake",
                        response_id = response_id,
                        output_index = index,
                        "Skipping Responses API reasoning output with missing 'id'"
                    );
                }
            },
            "function_call" => {
                items.push(parse_function_call_output(api_response, output, index)?);
            },
            "message" => {
                let text = parse_message_output_text(output, response_id, index);

                let timestamp = crate::types::Timestamp::now();
                items.push(ConversationItem::Message {
                    role: Role::Assistant,
                    content: text,
                    id: output.id.clone(),
                    status: output.status.clone(),
                    timestamp: Some(timestamp),
                    images: Vec::new(),
                });
            },
            unknown_type => {
                tracing::warn!(
                    response_id,
                    output_index = index,
                    output_id = output.id.as_deref(),
                    output_type = unknown_type,
                    "Unknown Responses API output type"
                );
                unknown_output_types.push((index, unknown_type.to_string()));
            },
        }
    }

    if items.is_empty() && !unknown_output_types.is_empty() {
        return Err(unknown_output_type_error(
            api_response,
            &unknown_output_types,
        ));
    }

    Ok(items)
}

/// Combine all text blocks in a Responses API message in wire order.
///
/// Empty and null `text` fields contribute no characters. Other content types,
/// including refusal blocks, remain available to the response-level termination
/// logic and are not included in the assistant message text.
fn parse_message_output_text(output: &OutputMessage, response_id: &str, index: usize) -> String {
    let content = output.content.as_deref().unwrap_or(&[]);
    let has_output_text = content
        .iter()
        .any(|item| item.content_type == "output_text");
    let text = content
        .iter()
        .filter(|item| item.content_type == "output_text")
        .filter_map(|item| item.text.as_deref())
        .collect::<String>();

    if !has_output_text {
        warn!(
            target: "cake",
            response_id = response_id,
            output_index = index,
            output_id = output.id.as_deref(),
            "Responses API message output has no 'output_text' content block; returning empty text"
        );
    }

    text
}

fn unknown_output_type_error(
    api_response: &ApiResponse,
    unknown_output_types: &[(usize, String)],
) -> anyhow::Error {
    let unknown_types = unknown_output_types
        .iter()
        .map(|(index, output_type)| format!("output[{index}] type '{output_type}'"))
        .collect::<Vec<_>>()
        .join(", ");

    anyhow::anyhow!(
        "Responses API response {} contained only unknown output type(s): {unknown_types}",
        api_response.id.as_deref().unwrap_or("<missing id>")
    )
}

fn parse_function_call_output(
    api_response: &ApiResponse,
    output: &OutputMessage,
    index: usize,
) -> anyhow::Result<ConversationItem> {
    let (Some(id), Some(call_id), Some(name)) = (
        output.id.as_ref(),
        output.call_id.as_ref(),
        output.name.as_ref(),
    ) else {
        return Err(malformed_function_call_error(api_response, output, index));
    };

    if id.is_empty() || call_id.is_empty() || name.is_empty() {
        return Err(malformed_function_call_error(api_response, output, index));
    }

    let arguments = output
        .arguments
        .as_deref()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("{}")
        .to_string();

    let timestamp = crate::types::Timestamp::now();
    Ok(ConversationItem::FunctionCall {
        id: id.clone(),
        call_id: call_id.clone(),
        name: name.clone(),
        arguments,
        timestamp: Some(timestamp),
    })
}

fn malformed_function_call_error(
    api_response: &ApiResponse,
    output: &OutputMessage,
    index: usize,
) -> anyhow::Error {
    let missing_fields = [
        ("id", output.id.as_deref()),
        ("call_id", output.call_id.as_deref()),
        ("name", output.name.as_deref()),
    ]
    .into_iter()
    .filter_map(|(field, value)| match value {
        Some(value) if !value.is_empty() => None,
        _ => Some(field),
    })
    .collect::<Vec<_>>();

    anyhow::anyhow!(
        "malformed Responses API function_call at output[{index}] in response {}: missing or empty required field(s): {}",
        api_response.id.as_deref().unwrap_or("<missing id>"),
        missing_fields.join(", ")
    )
}
