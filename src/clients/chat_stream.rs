//! Streaming Chat Completions response decoding.
//!
//! The provider sends incremental `chat.completion.chunk` objects. This module
//! accumulates the final assistant message, tool calls, reasoning text, and
//! usage while forwarding text deltas to the live stream sink.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use crate::clients::agent::TurnResult;
use crate::clients::backend::ResponseParseError;
use crate::clients::chat_completions::{chat_choice_termination, parse_choices};
use crate::clients::chat_types::{
    ChatChoice, ChatFunctionCall, ChatResponse, ChatResponseMessage, ChatToolCall, ChatUsage,
};
use crate::clients::provider_edge::map_usage;
use crate::clients::provider_stream::ProviderStreamSink;
use crate::clients::response_stall::{BodyReadOutcome, read_body_with_chunk};
use crate::clients::sse::SseDecoder;
use crate::clients::tools::Tool;
use crate::types::ReportedUsage;

#[derive(Deserialize)]
struct ChatChunk {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    choices: Vec<ChatChunkChoice>,
    usage: Option<ChatUsage>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ChatChunkChoice {
    #[serde(default)]
    index: u64,
    #[serde(default)]
    delta: ChatDelta,
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct ChatDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<ChatToolCallDelta>>,
}

#[derive(Deserialize)]
struct ChatToolCallDelta {
    #[serde(default)]
    index: u64,
    id: Option<String>,
    function: Option<ChatFunctionDelta>,
}

#[derive(Deserialize, Default)]
struct ChatFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

fn stream_error(error: &serde_json::Value) -> anyhow::Error {
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("provider returned a streaming error");
    crate::clients::backend::ProviderStreamError::new(format!(
        "Chat Completions stream error: {message}"
    ))
    .into()
}

#[derive(Default)]
struct ChatToolCallPart {
    id: String,
    name: String,
    incremental_name: String,
    arguments: String,
}

impl ChatToolCallPart {
    fn resolve_name(&mut self, tools: &[Tool]) -> anyhow::Result<()> {
        if self.name == self.incremental_name {
            return Ok(());
        }
        let offered = |name: &str| tools.iter().any(|tool| tool.name == name);
        match (offered(&self.incremental_name), offered(&self.name)) {
            (true, true) => anyhow::bail!(
                "ambiguous streamed tool name: '{}' or '{}'",
                self.incremental_name,
                self.name
            ),
            (_, false) => self.name = std::mem::take(&mut self.incremental_name),
            (false, true) => {},
        }
        Ok(())
    }
}

#[derive(Default)]
struct ChatStreamAccumulator {
    id: Option<String>,
    model: Option<String>,
    content: String,
    reasoning: String,
    refusal: String,
    tool_calls: BTreeMap<u64, ChatToolCallPart>,
    finish_reason: Option<String>,
    usage: Option<ChatUsage>,
    done: bool,
    streamed_text: bool,
}

impl ChatStreamAccumulator {
    fn usage(&self) -> Option<ReportedUsage> {
        let response_id = self.id.as_deref().unwrap_or("<missing id>");
        self.usage
            .as_ref()
            .map(|usage| map_usage(usage, response_id))
    }

    fn parse_error(&self, error: impl Into<anyhow::Error>) -> anyhow::Error {
        ResponseParseError::new(error.into(), self.usage()).into()
    }

    fn apply(
        &mut self,
        data: &str,
        sink: &mut Option<&mut dyn ProviderStreamSink>,
    ) -> anyhow::Result<()> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }

        let chunk: ChatChunk = serde_json::from_str(data)
            .map_err(|error| self.parse_error(anyhow::Error::new(error)))?;
        if let Some(error) = chunk.error {
            return Err(stream_error(&error));
        }

        self.record_identity(chunk.id, chunk.model, chunk.usage);
        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(());
        };
        if choice.index != 0 {
            return Ok(());
        }
        self.apply_choice(choice, sink)
    }

    fn record_identity(
        &mut self,
        id: Option<String>,
        model: Option<String>,
        usage: Option<ChatUsage>,
    ) {
        let previous_id = self.id.take();
        let previous_model = self.model.take();
        let previous_usage = self.usage.take();
        self.id = id.filter(|value| !value.is_empty()).or(previous_id);
        self.model = model.filter(|value| !value.is_empty()).or(previous_model);
        self.usage = usage.or(previous_usage);
    }

    fn apply_choice(
        &mut self,
        choice: ChatChunkChoice,
        sink: &mut Option<&mut dyn ProviderStreamSink>,
    ) -> anyhow::Result<()> {
        if choice.finish_reason.is_some() {
            self.finish_reason = choice.finish_reason;
        }
        self.apply_delta(choice.delta, sink)
    }

    fn apply_delta(
        &mut self,
        delta: ChatDelta,
        sink: &mut Option<&mut dyn ProviderStreamSink>,
    ) -> anyhow::Result<()> {
        if let Some(content) = delta.content.filter(|text| !text.is_empty()) {
            self.content.push_str(&content);
            self.emit_content(&content, sink)?;
        }
        let reasoning = delta
            .reasoning_content
            .filter(|text| !text.is_empty())
            .or_else(|| delta.reasoning.filter(|text| !text.is_empty()));
        if let Some(reasoning) = reasoning {
            self.reasoning.push_str(&reasoning);
        }
        if let Some(refusal) = delta.refusal {
            self.refusal.push_str(&refusal);
        }
        if let Some(tool_calls) = delta.tool_calls {
            self.merge_tool_calls(tool_calls);
        }
        Ok(())
    }

    fn emit_content(
        &mut self,
        content: &str,
        sink: &mut Option<&mut dyn ProviderStreamSink>,
    ) -> anyhow::Result<()> {
        let Some(sink) = sink.as_deref_mut() else {
            return Ok(());
        };
        sink.text_delta(self.id.as_deref(), content)?;
        self.streamed_text = true;
        Ok(())
    }

    fn merge_tool_calls(&mut self, tool_calls: Vec<ChatToolCallDelta>) {
        for call in tool_calls {
            let part = self.tool_calls.entry(call.index).or_default();
            if let Some(id) = call.id.filter(|id| !id.is_empty()) {
                part.id = id;
            }
            if let Some(function) = call.function {
                if let Some(name) = function.name.filter(|name| !name.is_empty()) {
                    part.incremental_name.push_str(&name);
                    if name.starts_with(&part.name) {
                        part.name = name;
                    } else {
                        part.name.push_str(&name);
                    }
                }
                if let Some(arguments) = function.arguments {
                    part.arguments.push_str(&arguments);
                }
            }
        }
    }

    const fn is_complete(&self) -> bool {
        self.done || self.finish_reason.is_some()
    }

    fn into_response(self) -> ChatResponse {
        let tool_calls = self
            .tool_calls
            .into_values()
            .map(|part| ChatToolCall {
                id: part.id,
                function: ChatFunctionCall {
                    name: part.name,
                    arguments: part.arguments,
                },
            })
            .collect::<Vec<_>>();
        let message = ChatResponseMessage {
            content: (!self.content.is_empty()).then_some(self.content),
            reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
            refusal: (!self.refusal.is_empty()).then_some(self.refusal),
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
        };
        ChatResponse {
            id: self.id,
            model: self.model,
            choices: vec![ChatChoice {
                message,
                finish_reason: self.finish_reason,
            }],
            usage: self.usage,
        }
    }
}

/// Decode an SSE Chat Completions response into one completed turn.
///
/// # Errors
///
/// Returns a body-read error, a malformed stream record, or a downstream sink
/// error.
pub(super) async fn parse_streaming_response(
    response: reqwest::Response,
    model: &str,
    stall_window: Duration,
    tools: &[Tool],
    mut sink: Option<&mut dyn ProviderStreamSink>,
) -> anyhow::Result<TurnResult> {
    let mut response = response;
    let mut accumulator = ChatStreamAccumulator::default();
    let mut decoder = SseDecoder::default();
    let outcome = read_body_with_chunk(&mut response, model, stall_window, |chunk| {
        decoder.push(chunk, &mut |data| accumulator.apply(data, &mut sink))
    })
    .await?;
    if matches!(&outcome, BodyReadOutcome::Complete(_)) {
        decoder.finish(&mut |data| accumulator.apply(data, &mut sink))?;
    }

    match outcome {
        BodyReadOutcome::Complete(_) => finish(accumulator, tools),
        BodyReadOutcome::Stalled(_) if accumulator.is_complete() => finish(accumulator, tools),
        BodyReadOutcome::Stalled(stalled) => Err(stalled.stall.with_preview(&stalled.bytes).into()),
        BodyReadOutcome::Failed(failed) => Err(failed.error),
    }
}

#[cfg(test)]
pub(super) fn parse_complete_body(body: &str, tools: &[Tool]) -> anyhow::Result<TurnResult> {
    let mut accumulator = ChatStreamAccumulator::default();
    let mut sink: Option<&mut dyn ProviderStreamSink> = None;
    let mut decoder = SseDecoder::default();

    decoder.push(body.as_bytes(), &mut |data| {
        accumulator.apply(data, &mut sink)
    })?;
    decoder.finish(&mut |data| accumulator.apply(data, &mut sink))?;

    finish(accumulator, tools)
}

fn finish(mut accumulator: ChatStreamAccumulator, tools: &[Tool]) -> anyhow::Result<TurnResult> {
    let usage = accumulator.usage();
    for call in accumulator.tool_calls.values_mut() {
        call.resolve_name(tools)
            .map_err(|error| ResponseParseError::new(error, usage))?;
    }
    let streamed_text = accumulator.streamed_text;
    let chat_response = accumulator.into_response();
    let items = parse_choices(&chat_response)
        .map_err(|error| anyhow::Error::new(ResponseParseError::new(error, usage)))?;
    let termination = chat_response
        .choices
        .first()
        .and_then(chat_choice_termination);
    Ok(TurnResult {
        items,
        usage,
        termination,
        provider_request_id: chat_response.id,
        response_model: chat_response.model,
        consumed_sources: Vec::new(),
        streamed_text,
        streamed_message_ids: Vec::new(),
    })
}
