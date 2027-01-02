use anyhow::{bail, ensure};
use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::clients::ToolChoice;
use crate::clients::agent::TurnResult;
use crate::clients::backend::FinalOutputConstraint;
use crate::clients::chat_completions;
use crate::clients::chat_stream;
use crate::clients::chat_types::ChatResponse;
use crate::clients::provider_edge::TurnRequest;
use crate::clients::responses;
use crate::clients::retry::RequestOverrides;
use crate::clients::tools::Tool;
use crate::config::model::{ApiType, ModelConfig, ReasoningEffort, ResolvedModelConfig};
use crate::session_telemetry::TerminationClassification;
use crate::types::{
    ConversationItem, ImagePart, ReasoningContent, ReasoningContentKind, ReasoningSummary, Role,
};

const PROPTEST_SEED: u64 = 0x0258_0002;
const SNAPSHOT_MAX_OUTPUT_TOKENS: u32 = 512;
const OVERRIDE_MAX_OUTPUT_TOKENS: u32 = 256;

#[derive(Debug, Clone, Copy)]
enum DeveloperContext {
    Included,
    Omitted,
}

#[derive(Debug, Clone, Copy)]
enum ToolSelection {
    Omitted,
    Auto,
    None,
    Required,
}

impl ToolSelection {
    const fn includes_tools(self) -> bool {
        !matches!(self, Self::Omitted)
    }

    const fn choice(self) -> Option<ToolChoice> {
        match self {
            Self::Omitted => None,
            Self::Auto => Some(ToolChoice::Auto),
            Self::None => Some(ToolChoice::None),
            Self::Required => Some(ToolChoice::Required),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Sampling {
    Included,
    Omitted,
}

#[derive(Debug, Clone, Copy)]
enum StructuredOutput {
    Included,
    Omitted,
}

#[derive(Debug, Clone, Copy)]
struct RequestOptions {
    supports_images: bool,
    stream: bool,
    developer: DeveloperContext,
    tools: ToolSelection,
    sampling: Sampling,
    structured_output: StructuredOutput,
    max_output_tokens: Option<u32>,
    override_max_output_tokens: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
}

fn request_options() -> impl Strategy<Value = RequestOptions> {
    let core = (
        any::<bool>(),
        any::<bool>(),
        prop_oneof![
            Just(DeveloperContext::Included),
            Just(DeveloperContext::Omitted),
        ],
        prop_oneof![
            Just(ToolSelection::Omitted),
            Just(ToolSelection::Auto),
            Just(ToolSelection::None),
            Just(ToolSelection::Required),
        ],
    );
    let choices = (
        prop_oneof![Just(Sampling::Included), Just(Sampling::Omitted)],
        prop_oneof![
            Just(StructuredOutput::Included),
            Just(StructuredOutput::Omitted),
        ],
        prop::option::of(Just(SNAPSHOT_MAX_OUTPUT_TOKENS)),
        prop::option::of(Just(OVERRIDE_MAX_OUTPUT_TOKENS)),
        prop::option::of(prop_oneof![
            Just(ReasoningEffort::None),
            Just(ReasoningEffort::Low),
            Just(ReasoningEffort::Medium),
            Just(ReasoningEffort::High),
            Just(ReasoningEffort::Xhigh),
            Just(ReasoningEffort::Max),
        ]),
    );
    (core, choices).prop_map(
        |(
            (supports_images, stream, developer, tools),
            (
                sampling,
                structured_output,
                max_output_tokens,
                override_max_output_tokens,
                reasoning_effort,
            ),
        )| RequestOptions {
            supports_images,
            stream,
            developer,
            tools,
            sampling,
            structured_output,
            max_output_tokens,
            override_max_output_tokens,
            reasoning_effort,
        },
    )
}

fn wire_snapshot_options() -> RequestOptions {
    RequestOptions {
        supports_images: true,
        stream: true,
        developer: DeveloperContext::Included,
        tools: ToolSelection::Auto,
        sampling: Sampling::Included,
        structured_output: StructuredOutput::Omitted,
        max_output_tokens: Some(SNAPSHOT_MAX_OUTPUT_TOKENS),
        override_max_output_tokens: None,
        reasoning_effort: Some(ReasoningEffort::Medium),
    }
}

fn image_part() -> ImagePart {
    ImagePart {
        media_type: "image/png".to_string(),
        data_base64: "aW1hZ2U=".to_string(),
        content_id: None,
    }
}

fn fixed_request_history(include_developer: bool) -> Vec<ConversationItem> {
    let mut items = vec![ConversationItem::Message {
        role: Role::System,
        content: "System prompt".to_string(),
        id: None,
        status: None,
        timestamp: None,
        images: Vec::new(),
    }];
    if include_developer {
        items.push(ConversationItem::Message {
            role: Role::Developer,
            content: "Project context".to_string(),
            id: None,
            status: None,
            timestamp: None,
            images: Vec::new(),
        });
    }
    items.push(ConversationItem::Message {
        role: Role::User,
        content: "Inspect the image".to_string(),
        id: None,
        status: None,
        timestamp: None,
        images: vec![image_part()],
    });
    items.push(ConversationItem::Reasoning {
        id: "reasoning-0".to_string(),
        summary: Some(vec![ReasoningSummary::summary_text(
            "Look closely.".to_string(),
        )]),
        encrypted_content: None,
        content: Some(vec![ReasoningContent {
            content_type: ReasoningContentKind::ReasoningText,
            text: Some("Look closely.".to_string()),
        }]),
        timestamp: None,
    });
    items.push(ConversationItem::Message {
        role: Role::Assistant,
        content: "Checking.".to_string(),
        id: Some("message-0".to_string()),
        status: Some("completed".to_string()),
        timestamp: None,
        images: Vec::new(),
    });
    items.push(ConversationItem::FunctionCall {
        id: "function-0-0".to_string(),
        call_id: "call-0-0".to_string(),
        name: "Read".to_string(),
        arguments: "{\"path\":\"shot.png\"}".to_string(),
        timestamp: None,
    });
    items.push(ConversationItem::FunctionCallOutput {
        call_id: "call-0-0".to_string(),
        output: "output-0-0-shot.png".into(),
        timestamp: None,
        images: vec![image_part()],
    });
    items.push(ConversationItem::FunctionCall {
        id: "function-0-1".to_string(),
        call_id: "call-0-1".to_string(),
        name: "Bash".to_string(),
        arguments: "{\"command\":\"pwd\"}".to_string(),
        timestamp: None,
    });
    items.push(ConversationItem::FunctionCallOutput {
        call_id: "call-0-1".to_string(),
        output: "output-0-1-workspace".into(),
        timestamp: None,
        images: Vec::new(),
    });
    items
}

fn fixed_tools(include_tools: bool) -> Vec<Tool> {
    if !include_tools {
        return Vec::new();
    }
    vec![Tool {
        type_: "function".to_string(),
        name: "Read".to_string(),
        description: "Read a file".to_string(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    }]
}

fn config_for(options: &RequestOptions, api_type: ApiType) -> ResolvedModelConfig {
    let (temperature, top_p, top_k) = if matches!(options.sampling, Sampling::Included) {
        (Some(0.2), Some(0.9), Some(40))
    } else {
        (None, None, None)
    };
    ResolvedModelConfig {
        model_config: ModelConfig {
            model: "test/model".to_string(),
            api_type,
            stream: options.stream,
            base_url: "http://offline.invalid".to_string(),
            api_key_env: "CAKE_TEST_UNUSED_KEY".to_string(),
            provider: None,
            provider_headers: None,
            temperature,
            top_p,
            top_k,
            max_output_tokens: options.max_output_tokens,
            context_window: None,
            reasoning_effort: options.reasoning_effort,
            reasoning_summary: None,
            reasoning_max_tokens: None,
            providers: Vec::new(),
            supports_images: options.supports_images,
        },
        api_key: String::new(),
        proxy: None,
    }
}

fn build_request_pair(options: &RequestOptions) -> anyhow::Result<(Value, Value)> {
    let history = fixed_request_history(matches!(options.developer, DeveloperContext::Included));
    let tools = fixed_tools(options.tools.includes_tools());
    let schema = json!({
        "type": "object",
        "properties": { "answer": { "type": "string" } },
        "required": ["answer"]
    });
    let constraint = matches!(options.structured_output, StructuredOutput::Included).then_some(
        FinalOutputConstraint {
            name: "result",
            schema: &schema,
        },
    );
    let overrides = RequestOverrides::new(options.override_max_output_tokens, None);
    let chat_config = config_for(options, ApiType::ChatCompletions);
    let responses_config = config_for(options, ApiType::Responses);
    let chat_request = TurnRequest::new(
        &chat_config,
        &history,
        &tools,
        options.tools.choice(),
        constraint,
        options.stream,
    );
    let responses_request = TurnRequest::new(
        &responses_config,
        &history,
        &tools,
        options.tools.choice(),
        constraint,
        options.stream,
    );
    let chat = chat_completions::build_request_json(&chat_request, &overrides)?;
    let responses = responses::build_request_json(&responses_request, &overrides)?;
    Ok((
        serde_json::from_slice(&chat)?,
        serde_json::from_slice(&responses)?,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CanonicalEvent {
    Message {
        role: Role,
        content: String,
        images: Vec<String>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
        images: Vec<String>,
    },
    Reasoning {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct CanonicalTool {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, PartialEq)]
struct CanonicalRequest {
    model: String,
    instructions: Option<String>,
    events: Vec<CanonicalEvent>,
    tools: Vec<CanonicalTool>,
    tool_choice: Option<String>,
    stream: Option<bool>,
    temperature: Option<Value>,
    top_p: Option<Value>,
    top_k: Option<Value>,
    max_tokens: Option<Value>,
    reasoning_effort: Option<Value>,
    output_format: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChatWire {
    model: String,
    messages: Vec<ChatMessageWire>,
    #[serde(default)]
    tools: Vec<ChatToolWire>,
    tool_choice: Option<String>,
    stream: Option<bool>,
    temperature: Option<Value>,
    top_p: Option<Value>,
    top_k: Option<Value>,
    max_completion_tokens: Option<Value>,
    reasoning_effort: Option<Value>,
    response_format: Option<ChatFormatWire>,
}

#[derive(Debug, Deserialize)]
struct ChatFormatWire {
    #[serde(rename = "type")]
    kind: String,
    json_schema: ChatSchemaWire,
}

#[derive(Debug, Deserialize)]
struct ChatSchemaWire {
    name: String,
    strict: bool,
    schema: Value,
}

#[derive(Debug, Deserialize)]
struct ChatToolWire {
    #[serde(rename = "type")]
    kind: String,
    function: ChatToolFunctionWire,
}

#[derive(Debug, Deserialize)]
struct ChatToolFunctionWire {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Deserialize)]
struct ChatMessageWire {
    role: Role,
    content: Option<ChatContentWire>,
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<ChatCallWire>>,
    tool_call_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ChatContentWire {
    Text(String),
    Parts(Vec<ChatPartWire>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatPartWire {
    Text { text: String },
    ImageUrl { image_url: ChatImageUrlWire },
}

#[derive(Debug, Deserialize)]
struct ChatImageUrlWire {
    url: String,
}

#[derive(Debug, Deserialize)]
struct ChatCallWire {
    id: String,
    function: ChatFunctionWire,
}

#[derive(Debug, Deserialize)]
struct ChatFunctionWire {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct ResponsesWire {
    model: String,
    instructions: Option<String>,
    input: Vec<ResponsesItemWire>,
    #[serde(default)]
    tools: Vec<ResponsesToolWire>,
    tool_choice: Option<String>,
    stream: Option<bool>,
    temperature: Option<Value>,
    top_p: Option<Value>,
    top_k: Option<Value>,
    max_output_tokens: Option<Value>,
    reasoning: Option<ResponsesReasoningWire>,
    text: Option<ResponsesTextWire>,
}

#[derive(Debug, Deserialize)]
struct ResponsesReasoningWire {
    effort: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ResponsesTextWire {
    format: Option<ResponsesFormatWire>,
}

#[derive(Debug, Deserialize)]
struct ResponsesFormatWire {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    strict: bool,
    schema: Value,
}

#[derive(Debug, Deserialize)]
struct ResponsesToolWire {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesItemWire {
    Message {
        role: Role,
        content: Vec<ResponsesBlockWire>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: ResponsesOutputWire,
    },
    Reasoning {
        content: Option<Vec<ReasoningContent>>,
        summary: Option<Vec<ReasoningSummary>>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesBlockWire {
    InputText { text: String },
    OutputText { text: String },
    InputImage { image_url: String },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ResponsesOutputWire {
    Text(String),
    Parts(Vec<ResponsesBlockWire>),
}

struct DecodedContent {
    text: String,
    images: Vec<String>,
}

fn decode_chat_content(content: Option<ChatContentWire>) -> DecodedContent {
    match content {
        None => DecodedContent {
            text: String::new(),
            images: Vec::new(),
        },
        Some(ChatContentWire::Text(text)) => DecodedContent {
            text,
            images: Vec::new(),
        },
        Some(ChatContentWire::Parts(parts)) => {
            let mut text = String::new();
            let mut images = Vec::new();
            for part in parts {
                match part {
                    ChatPartWire::Text { text: part_text } => text.push_str(&part_text),
                    ChatPartWire::ImageUrl { image_url } => images.push(image_url.url),
                }
            }
            DecodedContent { text, images }
        },
    }
}

fn absorb_chat_tool_images(events: &mut Vec<CanonicalEvent>) {
    let mut index = 0;
    while index < events.len() {
        let candidate = match &events[index] {
            CanonicalEvent::Message {
                role: Role::User,
                content,
                images,
            } if !images.is_empty() => Some((content.clone(), images.clone())),
            _ => None,
        };
        let Some((content, images)) = candidate else {
            index += 1;
            continue;
        };
        let position = events[..index].iter().position(|event| {
            matches!(
                event,
                CanonicalEvent::FunctionCallOutput {
                    output,
                    images: existing,
                    ..
                } if output == &content && existing.is_empty()
            )
        });
        if let Some(position) = position {
            if let CanonicalEvent::FunctionCallOutput { images: target, .. } = &mut events[position]
            {
                *target = images;
            }
            events.remove(index);
        } else {
            index += 1;
        }
    }
}

fn decode_chat_request(value: &Value) -> anyhow::Result<CanonicalRequest> {
    let wire: ChatWire = serde_json::from_value(value.clone())?;
    let mut instructions = None;
    let mut events = Vec::new();
    for (index, message) in wire.messages.into_iter().enumerate() {
        match message.role {
            Role::System => {
                ensure!(
                    index == 0 && instructions.is_none(),
                    "system message is not first"
                );
                let content = decode_chat_content(message.content);
                ensure!(content.images.is_empty(), "system message carried images");
                instructions = Some(content.text);
            },
            Role::Assistant => {
                if let Some(reasoning) = message.reasoning_content.as_deref()
                    && reasoning != " "
                {
                    events.push(CanonicalEvent::Reasoning {
                        text: reasoning.to_string(),
                    });
                }
                if message.content.is_some() {
                    let content = decode_chat_content(message.content);
                    events.push(CanonicalEvent::Message {
                        role: Role::Assistant,
                        content: content.text,
                        images: content.images,
                    });
                }
                for call in message.tool_calls.unwrap_or_default() {
                    events.push(CanonicalEvent::FunctionCall {
                        call_id: call.id,
                        name: call.function.name,
                        arguments: call.function.arguments,
                    });
                }
            },
            Role::Tool => {
                let content = decode_chat_content(message.content);
                ensure!(
                    content.images.is_empty(),
                    "tool message carried image parts"
                );
                events.push(CanonicalEvent::FunctionCallOutput {
                    call_id: message
                        .tool_call_id
                        .ok_or_else(|| anyhow::anyhow!("tool message has no tool_call_id"))?,
                    output: content.text,
                    images: Vec::new(),
                });
            },
            role @ (Role::User | Role::Developer) => {
                let content = decode_chat_content(message.content);
                events.push(CanonicalEvent::Message {
                    role,
                    content: content.text,
                    images: content.images,
                });
            },
        }
    }
    absorb_chat_tool_images(&mut events);
    let mut tools = Vec::new();
    for tool in wire.tools {
        ensure!(tool.kind == "function", "chat tool is not a function");
        tools.push(CanonicalTool {
            name: tool.function.name,
            description: tool.function.description,
            parameters: tool.function.parameters,
        });
    }
    let output_format = if let Some(format) = wire.response_format {
        ensure!(
            format.kind == "json_schema",
            "chat format is not json_schema"
        );
        Some(json!({
            "type": "json_schema",
            "name": format.json_schema.name,
            "strict": format.json_schema.strict,
            "schema": format.json_schema.schema,
        }))
    } else {
        None
    };
    Ok(CanonicalRequest {
        model: wire.model,
        instructions,
        events,
        tools,
        tool_choice: wire.tool_choice,
        stream: wire.stream,
        temperature: wire.temperature,
        top_p: wire.top_p,
        top_k: wire.top_k,
        max_tokens: wire.max_completion_tokens,
        reasoning_effort: wire.reasoning_effort,
        output_format,
    })
}

fn decode_responses_output(output: ResponsesOutputWire) -> anyhow::Result<DecodedContent> {
    match output {
        ResponsesOutputWire::Text(text) => Ok(DecodedContent {
            text,
            images: Vec::new(),
        }),
        ResponsesOutputWire::Parts(parts) => {
            let mut text = String::new();
            let mut images = Vec::new();
            for part in parts {
                match part {
                    ResponsesBlockWire::InputText { text: part_text } => text.push_str(&part_text),
                    ResponsesBlockWire::InputImage { image_url } => images.push(image_url),
                    ResponsesBlockWire::OutputText { .. } => {
                        bail!("function_call_output contained output_text")
                    },
                }
            }
            Ok(DecodedContent { text, images })
        },
    }
}

fn decode_responses_message_content(
    role: Role,
    content: Vec<ResponsesBlockWire>,
) -> anyhow::Result<DecodedContent> {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in content {
        match block {
            ResponsesBlockWire::InputText { text: part } => {
                ensure!(role == Role::User, "assistant message used input_text");
                text.push_str(&part);
            },
            ResponsesBlockWire::OutputText { text: part } => {
                ensure!(
                    role == Role::Assistant,
                    "non-assistant message used output_text"
                );
                text.push_str(&part);
            },
            ResponsesBlockWire::InputImage { image_url } => images.push(image_url),
        }
    }
    Ok(DecodedContent { text, images })
}

fn decode_responses_request(value: &Value) -> anyhow::Result<CanonicalRequest> {
    let wire: ResponsesWire = serde_json::from_value(value.clone())?;
    let mut events = Vec::new();
    for item in wire.input {
        match item {
            ResponsesItemWire::Message { role, content } => {
                let role = if role == Role::Developer {
                    Role::User
                } else {
                    role
                };
                ensure!(
                    matches!(role, Role::User | Role::Assistant),
                    "unexpected responses message role"
                );
                let content = decode_responses_message_content(role, content)?;
                events.push(CanonicalEvent::Message {
                    role,
                    content: content.text,
                    images: content.images,
                });
            },
            ResponsesItemWire::FunctionCall {
                call_id,
                name,
                arguments,
            } => events.push(CanonicalEvent::FunctionCall {
                call_id,
                name,
                arguments,
            }),
            ResponsesItemWire::FunctionCallOutput { call_id, output } => {
                let output = decode_responses_output(output)?;
                events.push(CanonicalEvent::FunctionCallOutput {
                    call_id,
                    output: output.text,
                    images: output.images,
                });
            },
            ResponsesItemWire::Reasoning { content, summary } => {
                let text = content
                    .and_then(|content| content.into_iter().find_map(|item| item.text))
                    .or_else(|| {
                        summary.and_then(|summary| summary.into_iter().next().map(|i| i.text))
                    })
                    .ok_or_else(|| anyhow::anyhow!("responses reasoning item has no text"))?;
                events.push(CanonicalEvent::Reasoning { text });
            },
        }
    }
    let mut tools = Vec::new();
    for tool in wire.tools {
        ensure!(tool.kind == "function", "responses tool is not a function");
        tools.push(CanonicalTool {
            name: tool.name,
            description: tool.description,
            parameters: tool.parameters,
        });
    }
    let output_format = if let Some(format) = wire.text.and_then(|text| text.format) {
        ensure!(
            format.kind == "json_schema",
            "responses format is not json_schema"
        );
        Some(json!({
            "type": "json_schema",
            "name": format.name,
            "strict": format.strict,
            "schema": format.schema,
        }))
    } else {
        None
    };
    Ok(CanonicalRequest {
        model: wire.model,
        instructions: wire.instructions,
        events,
        tools,
        tool_choice: wire.tool_choice,
        stream: wire.stream,
        temperature: wire.temperature,
        top_p: wire.top_p,
        top_k: wire.top_k,
        max_tokens: wire.max_output_tokens,
        reasoning_effort: wire.reasoning.and_then(|reasoning| reasoning.effort),
        output_format,
    })
}

fn expected_max_output_tokens(options: &RequestOptions) -> Option<u32> {
    options
        .override_max_output_tokens
        .or(options.max_output_tokens)
}

fn check_request_equivalence(options: &RequestOptions) -> anyhow::Result<()> {
    let (chat_value, responses_value) = build_request_pair(options)?;
    let chat = decode_chat_request(&chat_value)?;
    let responses = decode_responses_request(&responses_value)?;
    ensure!(
        chat == responses,
        "request semantics differ:\nchat={chat:#?}\nresponses={responses:#?}"
    );
    ensure!(
        chat.max_tokens == expected_max_output_tokens(options).map(|value| json!(value)),
        "max output token mapping mismatch"
    );
    if options.stream {
        ensure!(
            chat_value
                .get("stream_options")
                .and_then(|options| options.get("include_usage"))
                .and_then(Value::as_bool)
                == Some(true),
            "streaming chat request must include usage"
        );
    } else {
        ensure!(
            chat_value.get("stream_options").is_none(),
            "non-streaming chat request must omit stream_options"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishCase {
    Completed,
    ToolCalls,
    TokenLimit,
    ContentFilter,
    Refusal,
}

#[derive(Debug, Clone, Copy)]
enum UsageCase {
    None,
    Partial,
    Complete,
}

#[derive(Debug, Clone, Copy)]
struct UsageValues {
    input: Option<u64>,
    output: Option<u64>,
    total: Option<u64>,
    cached: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
}

fn usage_values(case: UsageCase) -> Option<UsageValues> {
    match case {
        UsageCase::None => None,
        UsageCase::Partial => Some(UsageValues {
            input: Some(10),
            output: Some(4),
            total: None,
            cached: Some(2),
            cache_write: Some(3),
            reasoning: Some(1),
        }),
        UsageCase::Complete => Some(UsageValues {
            input: Some(12),
            output: Some(6),
            total: Some(18),
            cached: Some(4),
            cache_write: Some(2),
            reasoning: Some(3),
        }),
    }
}

#[derive(Debug, Clone, Copy)]
struct ResponseCase {
    id: &'static str,
    model: Option<&'static str>,
    reasoning: Option<&'static str>,
    text: Option<&'static str>,
    calls: &'static [(&'static str, &'static str)],
    finish: FinishCase,
    usage: UsageCase,
}

const RESPONSE_CALLS: &[(&str, &str)] = &[
    ("Read", "{\"path\":\"a.txt\"}"),
    ("Bash", "{\"command\":\"pwd\"}"),
];

fn response_cases() -> [ResponseCase; 5] {
    [
        ResponseCase {
            id: "response-1",
            model: Some("served-model"),
            reasoning: Some("Look closely."),
            text: Some("Checking."),
            calls: RESPONSE_CALLS,
            finish: FinishCase::ToolCalls,
            usage: UsageCase::Complete,
        },
        ResponseCase {
            id: "response-2",
            model: None,
            reasoning: None,
            text: Some("Done."),
            calls: &[],
            finish: FinishCase::Completed,
            usage: UsageCase::Partial,
        },
        ResponseCase {
            id: "response-3",
            model: Some("served-model"),
            reasoning: None,
            text: Some("refused"),
            calls: &[],
            finish: FinishCase::Refusal,
            usage: UsageCase::None,
        },
        ResponseCase {
            id: "response-4",
            model: Some("served-model"),
            reasoning: Some("Still thinking."),
            text: None,
            calls: &[],
            finish: FinishCase::TokenLimit,
            usage: UsageCase::None,
        },
        ResponseCase {
            id: "response-5",
            model: None,
            reasoning: None,
            text: Some("partial"),
            calls: &[],
            finish: FinishCase::ContentFilter,
            usage: UsageCase::Complete,
        },
    ]
}

fn chat_usage_value(usage: UsageCase) -> Value {
    let Some(values) = usage_values(usage) else {
        return Value::Null;
    };
    let mut object = Map::new();
    if let Some(value) = values.input {
        object.insert("prompt_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.output {
        object.insert("completion_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.total {
        object.insert("total_tokens".to_string(), json!(value));
    }
    let mut details = Map::new();
    if let Some(value) = values.cached {
        details.insert("cached_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.cache_write {
        details.insert("cache_write_tokens".to_string(), json!(value));
    }
    if !details.is_empty() {
        object.insert("prompt_tokens_details".to_string(), Value::Object(details));
    }
    if let Some(value) = values.reasoning {
        object.insert(
            "completion_tokens_details".to_string(),
            json!({ "reasoning_tokens": value }),
        );
    }
    Value::Object(object)
}

fn responses_usage_value(usage: UsageCase) -> Value {
    let Some(values) = usage_values(usage) else {
        return Value::Null;
    };
    let mut object = Map::new();
    if let Some(value) = values.input {
        object.insert("input_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.output {
        object.insert("output_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.total {
        object.insert("total_tokens".to_string(), json!(value));
    }
    let mut details = Map::new();
    if let Some(value) = values.cached {
        details.insert("cached_tokens".to_string(), json!(value));
    }
    if let Some(value) = values.cache_write {
        details.insert("cache_write_tokens".to_string(), json!(value));
    }
    if !details.is_empty() {
        object.insert("input_tokens_details".to_string(), Value::Object(details));
    }
    if let Some(value) = values.reasoning {
        object.insert(
            "output_tokens_details".to_string(),
            json!({ "reasoning_tokens": value }),
        );
    }
    Value::Object(object)
}

fn chat_finish_reason(finish: FinishCase) -> &'static str {
    match finish {
        FinishCase::Completed | FinishCase::Refusal => "stop",
        FinishCase::ToolCalls => "tool_calls",
        FinishCase::TokenLimit => "length",
        FinishCase::ContentFilter => "content_filter",
    }
}

fn build_chat_response_json(case: &ResponseCase) -> Value {
    let mut message = Map::new();
    message.insert("content".to_string(), json!(case.text));
    if let Some(reasoning) = case.reasoning {
        message.insert("reasoning_content".to_string(), json!(reasoning));
    }
    if case.finish == FinishCase::Refusal {
        message.insert("refusal".to_string(), json!("refused"));
    }
    if !case.calls.is_empty() {
        let calls: Vec<Value> = case
            .calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": call.0, "arguments": call.1 },
                })
            })
            .collect();
        message.insert("tool_calls".to_string(), Value::Array(calls));
    }
    json!({
        "id": case.id,
        "model": case.model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": chat_finish_reason(case.finish),
        }],
        "usage": chat_usage_value(case.usage),
    })
}

fn build_responses_response_json(case: &ResponseCase) -> Value {
    let mut output = Vec::new();
    if let Some(reasoning) = case.reasoning {
        output.push(json!({
            "type": "reasoning",
            "id": "rs-1",
            "summary": [{ "type": "summary_text", "text": reasoning }],
            "content": [{ "type": "reasoning_text", "text": reasoning }],
        }));
    }
    let refusal = case.finish == FinishCase::Refusal;
    if case.text.is_some() || refusal {
        let mut content = Vec::new();
        if let Some(text) = case.text {
            content.push(json!({ "type": "output_text", "text": text }));
        }
        if refusal {
            content.push(json!({ "type": "refusal", "refusal": "refused" }));
        }
        output.push(json!({
            "type": "message",
            "id": "msg-1",
            "status": "completed",
            "content": content,
        }));
    }
    for (index, call) in case.calls.iter().enumerate() {
        output.push(json!({
            "type": "function_call",
            "id": format!("fc-{index}"),
            "call_id": format!("call-{index}"),
            "name": call.0,
            "arguments": call.1,
            "status": "completed",
        }));
    }
    let (status, reason) = match case.finish {
        FinishCase::Completed | FinishCase::ToolCalls | FinishCase::Refusal => ("completed", None),
        FinishCase::TokenLimit => ("incomplete", Some("max_output_tokens")),
        FinishCase::ContentFilter => ("incomplete", Some("content_filter")),
    };
    let mut response = Map::new();
    response.insert("id".to_string(), json!(case.id));
    response.insert("model".to_string(), json!(case.model));
    response.insert("status".to_string(), json!(status));
    if let Some(reason) = reason {
        response.insert(
            "incomplete_details".to_string(),
            json!({ "reason": reason }),
        );
    }
    response.insert("output".to_string(), Value::Array(output));
    response.insert("usage".to_string(), responses_usage_value(case.usage));
    Value::Object(response)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CanonicalResponseItem {
    Reasoning {
        text: String,
    },
    Message {
        text: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
}

fn canonical_response_items(turn: &TurnResult) -> anyhow::Result<Vec<CanonicalResponseItem>> {
    let mut items = Vec::new();
    for item in &turn.items {
        match item {
            ConversationItem::Reasoning {
                content, summary, ..
            } => {
                let text = content
                    .as_deref()
                    .and_then(|content| {
                        content
                            .iter()
                            .find_map(|item| item.text.as_deref())
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        summary
                            .as_deref()
                            .and_then(|summary| summary.first().map(|item| item.text.clone()))
                    })
                    .ok_or_else(|| anyhow::anyhow!("reasoning item has no text"))?;
                items.push(CanonicalResponseItem::Reasoning { text });
            },
            ConversationItem::Message {
                role: Role::Assistant,
                content,
                ..
            } => items.push(CanonicalResponseItem::Message {
                text: content.clone(),
            }),
            ConversationItem::FunctionCall {
                call_id,
                name,
                arguments,
                ..
            } => items.push(CanonicalResponseItem::FunctionCall {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            other => bail!("unexpected response item: {other:?}"),
        }
    }
    Ok(items)
}

fn canonical_usage(
    turn: &TurnResult,
) -> anyhow::Result<Option<(crate::types::UsagePresence, Value)>> {
    match turn.usage {
        None => Ok(None),
        Some(reported) => Ok(Some((
            reported.presence,
            serde_json::to_value(reported.usage)?,
        ))),
    }
}

fn push_sse(body: &mut String, value: &Value) -> anyhow::Result<()> {
    body.push_str("data: ");
    body.push_str(&serde_json::to_string(value)?);
    body.push_str("\n\n");
    Ok(())
}

fn build_chat_stream_body(case: &ResponseCase) -> anyhow::Result<String> {
    let mut delta = Map::new();
    if let Some(reasoning) = case.reasoning {
        delta.insert("reasoning_content".to_string(), json!(reasoning));
    }
    if let Some(text) = case.text {
        delta.insert("content".to_string(), json!(text));
    }
    if case.finish == FinishCase::Refusal {
        delta.insert("refusal".to_string(), json!("refused"));
    }
    if !case.calls.is_empty() {
        let calls: Vec<Value> = case
            .calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "index": index,
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": call.0, "arguments": call.1 },
                })
            })
            .collect();
        delta.insert("tool_calls".to_string(), Value::Array(calls));
    }
    let mut chunk = Map::new();
    chunk.insert("id".to_string(), json!(case.id));
    if let Some(model) = case.model {
        chunk.insert("model".to_string(), json!(model));
    }
    chunk.insert(
        "choices".to_string(),
        json!([{
            "index": 0,
            "delta": Value::Object(delta),
            "finish_reason": chat_finish_reason(case.finish),
        }]),
    );
    let mut body = String::new();
    push_sse(&mut body, &Value::Object(chunk))?;
    if usage_values(case.usage).is_some() {
        let mut usage_chunk = Map::new();
        usage_chunk.insert("id".to_string(), json!(case.id));
        if let Some(model) = case.model {
            usage_chunk.insert("model".to_string(), json!(model));
        }
        usage_chunk.insert("choices".to_string(), json!([]));
        usage_chunk.insert("usage".to_string(), chat_usage_value(case.usage));
        push_sse(&mut body, &Value::Object(usage_chunk))?;
    }
    body.push_str("data: [DONE]\n\n");
    Ok(body)
}

fn build_responses_stream_body(case: &ResponseCase) -> anyhow::Result<String> {
    let response = build_responses_response_json(case);
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("responses response has no output"))?;
    let mut body = String::new();
    for (index, item) in output.iter().enumerate() {
        push_sse(
            &mut body,
            &json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item,
            }),
        )?;
    }
    let event_type = match case.finish {
        FinishCase::TokenLimit | FinishCase::ContentFilter => "response.incomplete",
        FinishCase::Completed | FinishCase::ToolCalls | FinishCase::Refusal => "response.completed",
    };
    let mut terminal = response
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("responses response is not an object"))?
        .clone();
    terminal.remove("output");
    push_sse(
        &mut body,
        &json!({ "type": event_type, "response": Value::Object(terminal) }),
    )?;
    body.push_str("data: [DONE]\n\n");
    Ok(body)
}

fn turn_termination(turn: &TurnResult) -> anyhow::Result<TerminationClassification> {
    Ok(turn
        .termination
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("response has no termination"))?
        .classification)
}

fn assert_turns_equivalent(
    case: &ResponseCase,
    chat: &TurnResult,
    responses: &TurnResult,
) -> anyhow::Result<()> {
    let chat_items = canonical_response_items(chat)?;
    let responses_items = canonical_response_items(responses)?;
    ensure!(
        chat_items == responses_items,
        "response items differ:\nchat={chat_items:#?}\nresponses={responses_items:#?}"
    );
    ensure!(
        chat.provider_request_id.as_deref() == Some(case.id),
        "chat response id mismatch"
    );
    ensure!(
        responses.provider_request_id.as_deref() == Some(case.id),
        "responses response id mismatch"
    );
    let expected_model = case.model.map(str::to_string);
    ensure!(
        chat.response_model == expected_model,
        "chat response model mismatch"
    );
    ensure!(
        responses.response_model == expected_model,
        "responses response model mismatch"
    );
    ensure!(
        canonical_usage(chat)? == canonical_usage(responses)?,
        "response usage differs"
    );
    let (expected_chat, expected_responses) = match case.finish {
        FinishCase::ToolCalls => (
            TerminationClassification::ToolCalls,
            TerminationClassification::Completed,
        ),
        FinishCase::Completed => (
            TerminationClassification::Completed,
            TerminationClassification::Completed,
        ),
        FinishCase::TokenLimit => (
            TerminationClassification::TokenLimit,
            TerminationClassification::TokenLimit,
        ),
        FinishCase::ContentFilter => (
            TerminationClassification::ContentFilter,
            TerminationClassification::ContentFilter,
        ),
        FinishCase::Refusal => (
            TerminationClassification::Failed,
            TerminationClassification::Failed,
        ),
    };
    let chat_termination = turn_termination(chat)?;
    let responses_termination = turn_termination(responses)?;
    ensure!(
        chat_termination == expected_chat && responses_termination == expected_responses,
        "response termination differs from expected: chat={chat_termination:?}, responses={responses_termination:?}, expected={expected_chat:?}/{expected_responses:?}"
    );
    Ok(())
}

fn check_response_equivalence(case: &ResponseCase) -> anyhow::Result<()> {
    let chat_body = serde_json::to_vec(&build_chat_response_json(case))?;
    let responses_body = serde_json::to_vec(&build_responses_response_json(case))?;
    let chat_response: ChatResponse = serde_json::from_slice(&chat_body)?;
    let chat = chat_completions::turn_result_from_response(chat_response)?;
    let responses = responses::parse_body_bytes(&responses_body, false)?;
    assert_turns_equivalent(case, &chat, &responses)?;

    let chat_stream = chat_stream::parse_complete_body(&build_chat_stream_body(case)?, &[])?;
    let responses_stream =
        responses::parse_streaming_response(&build_responses_stream_body(case)?)?;
    assert_turns_equivalent(case, &chat_stream, &responses_stream)?;
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(PROPTEST_SEED),
        ..ProptestConfig::default()
    })]

    #[test]
    fn chat_and_responses_requests_preserve_shared_semantics(options in request_options()) {
        check_request_equivalence(&options)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }
}

#[test]
fn chat_and_responses_parse_equivalent_responses() -> anyhow::Result<()> {
    for case in response_cases() {
        check_response_equivalence(&case)?;
    }
    Ok(())
}

#[test]
fn sanitized_wire_requests_match_snapshots() -> anyhow::Result<()> {
    let options = wire_snapshot_options();
    check_request_equivalence(&options)?;
    let (chat, responses) = build_request_pair(&options)?;
    insta::assert_json_snapshot!("chat_completions_request_wire", chat);
    insta::assert_json_snapshot!("responses_request_wire", responses);
    Ok(())
}
