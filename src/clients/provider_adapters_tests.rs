use anyhow::{bail, ensure};
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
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

#[derive(Debug, Clone)]
struct AdapterPlan {
    system: Option<String>,
    turns: Vec<TurnPlan>,
    tools: Vec<ToolPlan>,
    supports_images: bool,
    stream: bool,
    tool_choice: Option<ToolChoice>,
    max_output_tokens: Option<u32>,
    override_max_output_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<u32>,
    reasoning_effort: Option<ReasoningEffort>,
    constraint: Option<ConstraintPlan>,
}

#[derive(Debug, Clone)]
struct TurnPlan {
    pre_messages: Vec<MessagePlan>,
    reasoning: Option<String>,
    assistant_text: Option<String>,
    calls: Vec<CallPlan>,
    post_context: Option<MessagePlan>,
}

#[derive(Debug, Clone)]
struct MessagePlan {
    role: Role,
    content: String,
    images: Vec<ImagePlan>,
}

#[derive(Debug, Clone)]
struct ImagePlan {
    media_type: String,
    data_base64: String,
}

impl ImagePlan {
    fn to_part(&self) -> ImagePart {
        ImagePart {
            media_type: self.media_type.clone(),
            data_base64: self.data_base64.clone(),
            content_id: None,
        }
    }
}

#[derive(Debug, Clone)]
struct CallPlan {
    name: String,
    arguments: String,
    output_suffix: String,
    output_images: Vec<ImagePlan>,
}

#[derive(Debug, Clone)]
struct ToolPlan {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Debug, Clone)]
struct ConstraintPlan {
    name: String,
    schema: Value,
}

fn text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just('a'),
            Just('b'),
            Just('7'),
            Just(' '),
            Just('é'),
            Just('漢'),
            Just('🙂'),
        ],
        0..=8,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn tagged_text(prefix: &'static str) -> impl Strategy<Value = String> {
    text_strategy().prop_map(move |text| format!("{prefix}{text}"))
}

fn image_plan() -> impl Strategy<Value = ImagePlan> {
    (any::<bool>(), any::<bool>()).prop_map(|(jpeg, second)| ImagePlan {
        media_type: if jpeg { "image/jpeg" } else { "image/png" }.to_string(),
        data_base64: if second { "aW1hZ2Uy" } else { "aW1hZ2U=" }.to_string(),
    })
}

fn images_strategy() -> impl Strategy<Value = Vec<ImagePlan>> {
    prop::collection::vec(image_plan(), 0..=2)
}

fn message_plan() -> impl Strategy<Value = MessagePlan> {
    (
        prop_oneof![Just(Role::User), Just(Role::Developer)],
        tagged_text("message "),
        images_strategy(),
    )
        .prop_map(|(role, content, images)| MessagePlan {
            role,
            content,
            images,
        })
}

fn call_plan() -> impl Strategy<Value = CallPlan> {
    (
        prop_oneof![Just("Bash"), Just("Read")],
        text_strategy(),
        images_strategy(),
    )
        .prop_map(|(name, suffix, output_images)| CallPlan {
            name: name.to_string(),
            arguments: json!({ "value": suffix }).to_string(),
            output_suffix: suffix,
            output_images,
        })
}

fn turn_plan() -> impl Strategy<Value = TurnPlan> {
    (
        prop::collection::vec(message_plan(), 0..=2),
        prop::option::of(tagged_text("reasoning ")),
        prop::collection::vec(call_plan(), 0..=2),
        prop::option::of(tagged_text("answer ")),
        prop::option::of(message_plan()),
    )
        .prop_map(
            |(pre_messages, reasoning, calls, assistant_text, post_context)| {
                let assistant_text = if calls.is_empty() {
                    Some(assistant_text.unwrap_or_else(|| "answer".to_string()))
                } else {
                    assistant_text
                };
                TurnPlan {
                    pre_messages,
                    reasoning,
                    assistant_text,
                    calls,
                    post_context,
                }
            },
        )
}

fn tool_plan() -> impl Strategy<Value = ToolPlan> {
    (text_strategy(), text_strategy()).prop_map(|(suffix, description)| {
        let property = format!("arg_{}", suffix.len());
        let parameters = json!({
            "type": "object",
            "properties": { property.clone(): { "type": "string" } },
            "required": [property],
        });
        ToolPlan {
            name: format!("tool_{suffix}"),
            description: format!("description {description}"),
            parameters,
        }
    })
}

fn constraint_plan() -> impl Strategy<Value = ConstraintPlan> {
    text_strategy().prop_map(|suffix| ConstraintPlan {
        name: format!("result_{}", suffix.len()),
        schema: json!({
            "type": "object",
            "properties": { "answer": { "type": "string", "description": suffix } },
            "required": ["answer"]
        }),
    })
}

fn adapter_plan() -> impl Strategy<Value = AdapterPlan> {
    let conversation = (
        prop::option::of(tagged_text("system ")),
        prop::collection::vec(turn_plan(), 0..=2),
        prop::collection::vec(tool_plan(), 0..=2),
        any::<bool>(),
        any::<bool>(),
    );
    let options = (
        prop::option::of(prop_oneof![
            Just(ToolChoice::Auto),
            Just(ToolChoice::None),
            Just(ToolChoice::Required),
        ]),
        prop::option::of(0u32..=2048),
        prop::option::of(0u32..=1024),
        prop::option::of(prop_oneof![Just(0.0), Just(0.2), Just(0.9)]),
        prop::option::of(prop_oneof![Just(0.0), Just(0.5), Just(1.0)]),
        prop::option::of(0u32..=100),
        prop::option::of(prop_oneof![
            Just(ReasoningEffort::None),
            Just(ReasoningEffort::Low),
            Just(ReasoningEffort::Medium),
            Just(ReasoningEffort::High),
            Just(ReasoningEffort::Xhigh),
            Just(ReasoningEffort::Max),
        ]),
        prop::option::of(constraint_plan()),
    );
    (conversation, options).prop_map(
        |(
            (system, mut turns, tools, supports_images, stream),
            (
                tool_choice,
                max_output_tokens,
                override_max_output_tokens,
                temperature,
                top_p,
                top_k,
                reasoning_effort,
                constraint,
            ),
        )| {
            for index in 0..turns.len() {
                let previous_has_tool_turn = index > 0 && !turns[index - 1].calls.is_empty();
                if turns[index].pre_messages.is_empty() && !previous_has_tool_turn {
                    turns[index].pre_messages.push(MessagePlan {
                        role: Role::User,
                        content: "message user".to_string(),
                        images: Vec::new(),
                    });
                }
            }
            AdapterPlan {
                system,
                turns,
                tools,
                supports_images,
                stream,
                tool_choice,
                max_output_tokens,
                override_max_output_tokens,
                temperature,
                top_p,
                top_k,
                reasoning_effort,
                constraint,
            }
        },
    )
}

fn conversation_message(plan: &MessagePlan) -> ConversationItem {
    ConversationItem::Message {
        role: plan.role,
        content: plan.content.clone(),
        id: None,
        status: None,
        timestamp: None,
        images: plan.images.iter().map(ImagePlan::to_part).collect(),
    }
}

fn build_history(plan: &AdapterPlan) -> Vec<ConversationItem> {
    let mut items = Vec::new();
    if let Some(system) = &plan.system {
        items.push(ConversationItem::Message {
            role: Role::System,
            content: system.clone(),
            id: None,
            status: None,
            timestamp: None,
            images: Vec::new(),
        });
    }
    for (turn_index, turn) in plan.turns.iter().enumerate() {
        items.extend(turn.pre_messages.iter().map(conversation_message));
        if let Some(reasoning) = &turn.reasoning {
            items.push(ConversationItem::Reasoning {
                id: format!("reasoning-{turn_index}"),
                summary: Some(vec![ReasoningSummary::summary_text(reasoning.clone())]),
                encrypted_content: None,
                content: Some(vec![ReasoningContent {
                    content_type: ReasoningContentKind::ReasoningText,
                    text: Some(reasoning.clone()),
                }]),
                timestamp: None,
            });
        }
        if let Some(text) = &turn.assistant_text {
            items.push(ConversationItem::Message {
                role: Role::Assistant,
                content: text.clone(),
                id: Some(format!("message-{turn_index}")),
                status: Some("completed".to_string()),
                timestamp: None,
                images: Vec::new(),
            });
        }
        for (call_index, call) in turn.calls.iter().enumerate() {
            items.push(ConversationItem::FunctionCall {
                id: format!("function-{turn_index}-{call_index}"),
                call_id: format!("call-{turn_index}-{call_index}"),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                timestamp: None,
            });
        }
        for (call_index, call) in turn.calls.iter().enumerate() {
            items.push(ConversationItem::FunctionCallOutput {
                call_id: format!("call-{turn_index}-{call_index}"),
                output: format!("output-{turn_index}-{call_index}-{}", call.output_suffix).into(),
                timestamp: None,
                images: call.output_images.iter().map(ImagePlan::to_part).collect(),
            });
        }
        if let Some(post) = &turn.post_context {
            items.push(conversation_message(post));
        }
    }
    items
}

fn config_for(plan: &AdapterPlan, api_type: ApiType) -> ResolvedModelConfig {
    ResolvedModelConfig {
        model_config: ModelConfig {
            model: "test/model".to_string(),
            api_type,
            stream: plan.stream,
            base_url: "http://offline.invalid".to_string(),
            api_key_env: "CAKE_TEST_UNUSED_KEY".to_string(),
            provider: None,
            provider_headers: None,
            temperature: plan.temperature,
            top_p: plan.top_p,
            top_k: plan.top_k,
            max_output_tokens: plan.max_output_tokens,
            context_window: None,
            reasoning_effort: plan.reasoning_effort,
            reasoning_summary: None,
            reasoning_max_tokens: None,
            providers: Vec::new(),
            supports_images: plan.supports_images,
        },
        api_key: String::new(),
        proxy: None,
    }
}

fn build_request_pair(plan: &AdapterPlan) -> anyhow::Result<(Value, Value)> {
    let history = build_history(plan);
    let tools: Vec<Tool> = plan
        .tools
        .iter()
        .map(|tool| Tool {
            type_: "function".to_string(),
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
        })
        .collect();
    let constraint = plan
        .constraint
        .as_ref()
        .map(|constraint| FinalOutputConstraint {
            name: &constraint.name,
            schema: &constraint.schema,
        });
    let overrides = RequestOverrides::new(plan.override_max_output_tokens, None);
    let chat_config = config_for(plan, ApiType::ChatCompletions);
    let responses_config = config_for(plan, ApiType::Responses);
    let chat_request = TurnRequest::new(
        &chat_config,
        &history,
        &tools,
        plan.tool_choice,
        constraint,
        plan.stream,
    );
    let responses_request = TurnRequest::new(
        &responses_config,
        &history,
        &tools,
        plan.tool_choice,
        constraint,
        plan.stream,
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

fn check_request_equivalence(plan: &AdapterPlan) -> anyhow::Result<()> {
    let (chat_value, responses_value) = build_request_pair(plan)?;
    let chat = decode_chat_request(&chat_value)?;
    let responses = decode_responses_request(&responses_value)?;
    ensure!(
        chat == responses,
        "request semantics differ:\nchat={chat:#?}\nresponses={responses:#?}"
    );
    if plan.stream {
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

#[derive(Debug, Clone)]
struct ResponsePlan {
    id: String,
    model: Option<String>,
    reasoning: Option<String>,
    text: Option<String>,
    calls: Vec<ResponseCall>,
    finish: FinishPlan,
    usage: UsagePlan,
}

#[derive(Debug, Clone)]
struct ResponseCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishPlan {
    Completed,
    ToolCalls,
    TokenLimit,
    ContentFilter,
    Refusal,
}

#[derive(Debug, Clone)]
struct UsagePlan {
    present: bool,
    input: Option<u64>,
    output: Option<u64>,
    total: Option<u64>,
    cached: Option<u64>,
    cache_write: Option<u64>,
    reasoning: Option<u64>,
}

fn response_call_plan() -> impl Strategy<Value = ResponseCall> {
    (prop_oneof![Just("Bash"), Just("Read")], text_strategy()).prop_map(|(name, suffix)| {
        ResponseCall {
            name: name.to_string(),
            arguments: json!({ "value": suffix }).to_string(),
        }
    })
}

fn usage_plan() -> impl Strategy<Value = UsagePlan> {
    (
        any::<bool>(),
        prop::option::of(0u64..=1000),
        prop::option::of(0u64..=1000),
        prop::option::of(0u64..=2000),
        prop::option::of(0u64..=1000),
        prop::option::of(0u64..=1000),
        prop::option::of(0u64..=1000),
    )
        .prop_map(
            |(present, input, output, total, cached, cache_write, reasoning)| UsagePlan {
                present,
                input,
                output,
                total,
                cached,
                cache_write,
                reasoning,
            },
        )
}

fn response_plan() -> impl Strategy<Value = ResponsePlan> {
    (
        tagged_text("response-"),
        prop::option::of(tagged_text("served-")),
        prop::option::of(tagged_text("reasoning ")),
        prop::option::of(tagged_text("answer ")),
        prop::collection::vec(response_call_plan(), 0..=2),
        prop_oneof![
            Just(FinishPlan::Completed),
            Just(FinishPlan::TokenLimit),
            Just(FinishPlan::ContentFilter),
            Just(FinishPlan::Refusal),
        ],
        usage_plan(),
    )
        .prop_map(|(id, model, reasoning, text, calls, finish, usage)| {
            let finish = if calls.is_empty() {
                finish
            } else {
                FinishPlan::ToolCalls
            };
            let text = if finish == FinishPlan::Refusal && text.is_none() {
                Some("refused".to_string())
            } else if reasoning.is_none() && text.is_none() && calls.is_empty() {
                Some("answer".to_string())
            } else {
                text
            };
            ResponsePlan {
                id,
                model,
                reasoning,
                text,
                calls,
                finish,
                usage,
            }
        })
}

fn chat_usage_value(usage: &UsagePlan) -> Value {
    if !usage.present {
        return Value::Null;
    }
    let mut object = Map::new();
    if let Some(value) = usage.input {
        object.insert("prompt_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.output {
        object.insert("completion_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.total {
        object.insert("total_tokens".to_string(), json!(value));
    }
    let mut details = Map::new();
    if let Some(value) = usage.cached {
        details.insert("cached_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.cache_write {
        details.insert("cache_write_tokens".to_string(), json!(value));
    }
    if !details.is_empty() {
        object.insert("prompt_tokens_details".to_string(), Value::Object(details));
    }
    if let Some(value) = usage.reasoning {
        object.insert(
            "completion_tokens_details".to_string(),
            json!({ "reasoning_tokens": value }),
        );
    }
    Value::Object(object)
}

fn responses_usage_value(usage: &UsagePlan) -> Value {
    if !usage.present {
        return Value::Null;
    }
    let mut object = Map::new();
    if let Some(value) = usage.input {
        object.insert("input_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.output {
        object.insert("output_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.total {
        object.insert("total_tokens".to_string(), json!(value));
    }
    let mut details = Map::new();
    if let Some(value) = usage.cached {
        details.insert("cached_tokens".to_string(), json!(value));
    }
    if let Some(value) = usage.cache_write {
        details.insert("cache_write_tokens".to_string(), json!(value));
    }
    if !details.is_empty() {
        object.insert("input_tokens_details".to_string(), Value::Object(details));
    }
    if let Some(value) = usage.reasoning {
        object.insert(
            "output_tokens_details".to_string(),
            json!({ "reasoning_tokens": value }),
        );
    }
    Value::Object(object)
}

fn chat_finish_reason(finish: FinishPlan) -> &'static str {
    match finish {
        FinishPlan::Completed | FinishPlan::Refusal => "stop",
        FinishPlan::ToolCalls => "tool_calls",
        FinishPlan::TokenLimit => "length",
        FinishPlan::ContentFilter => "content_filter",
    }
}

fn build_chat_response_json(plan: &ResponsePlan) -> Value {
    let mut message = Map::new();
    message.insert("content".to_string(), json!(plan.text));
    if let Some(reasoning) = &plan.reasoning {
        message.insert("reasoning_content".to_string(), json!(reasoning));
    }
    if plan.finish == FinishPlan::Refusal {
        message.insert("refusal".to_string(), json!("refused"));
    }
    if !plan.calls.is_empty() {
        let calls: Vec<Value> = plan
            .calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments },
                })
            })
            .collect();
        message.insert("tool_calls".to_string(), Value::Array(calls));
    }
    json!({
        "id": plan.id,
        "model": plan.model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": chat_finish_reason(plan.finish),
        }],
        "usage": chat_usage_value(&plan.usage),
    })
}

fn build_responses_response_json(plan: &ResponsePlan) -> Value {
    let mut output = Vec::new();
    if let Some(reasoning) = &plan.reasoning {
        output.push(json!({
            "type": "reasoning",
            "id": "rs-1",
            "summary": [{ "type": "summary_text", "text": reasoning }],
            "content": [{ "type": "reasoning_text", "text": reasoning }],
        }));
    }
    let refusal = plan.finish == FinishPlan::Refusal;
    if plan.text.is_some() || refusal {
        let mut content = Vec::new();
        if let Some(text) = &plan.text {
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
    for (index, call) in plan.calls.iter().enumerate() {
        output.push(json!({
            "type": "function_call",
            "id": format!("fc-{index}"),
            "call_id": format!("call-{index}"),
            "name": call.name,
            "arguments": call.arguments,
            "status": "completed",
        }));
    }
    let (status, reason) = match plan.finish {
        FinishPlan::Completed | FinishPlan::ToolCalls | FinishPlan::Refusal => ("completed", None),
        FinishPlan::TokenLimit => ("incomplete", Some("max_output_tokens")),
        FinishPlan::ContentFilter => ("incomplete", Some("content_filter")),
    };
    let mut response = Map::new();
    response.insert("id".to_string(), json!(plan.id));
    response.insert("model".to_string(), json!(plan.model));
    response.insert("status".to_string(), json!(status));
    if let Some(reason) = reason {
        response.insert(
            "incomplete_details".to_string(),
            json!({ "reason": reason }),
        );
    }
    response.insert("output".to_string(), Value::Array(output));
    response.insert("usage".to_string(), responses_usage_value(&plan.usage));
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

fn build_chat_stream_body(plan: &ResponsePlan) -> anyhow::Result<String> {
    let mut delta = Map::new();
    if let Some(reasoning) = &plan.reasoning {
        delta.insert("reasoning_content".to_string(), json!(reasoning));
    }
    if let Some(text) = &plan.text {
        delta.insert("content".to_string(), json!(text));
    }
    if plan.finish == FinishPlan::Refusal {
        delta.insert("refusal".to_string(), json!("refused"));
    }
    if !plan.calls.is_empty() {
        let calls: Vec<Value> = plan
            .calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "index": index,
                    "id": format!("call-{index}"),
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments },
                })
            })
            .collect();
        delta.insert("tool_calls".to_string(), Value::Array(calls));
    }
    let mut chunk = Map::new();
    chunk.insert("id".to_string(), json!(plan.id));
    if let Some(model) = &plan.model {
        chunk.insert("model".to_string(), json!(model));
    }
    chunk.insert(
        "choices".to_string(),
        json!([{
            "index": 0,
            "delta": Value::Object(delta),
            "finish_reason": chat_finish_reason(plan.finish),
        }]),
    );
    let mut body = String::new();
    push_sse(&mut body, &Value::Object(chunk))?;
    if plan.usage.present {
        let mut usage_chunk = Map::new();
        usage_chunk.insert("id".to_string(), json!(plan.id));
        if let Some(model) = &plan.model {
            usage_chunk.insert("model".to_string(), json!(model));
        }
        usage_chunk.insert("choices".to_string(), json!([]));
        usage_chunk.insert("usage".to_string(), chat_usage_value(&plan.usage));
        push_sse(&mut body, &Value::Object(usage_chunk))?;
    }
    body.push_str("data: [DONE]\n\n");
    Ok(body)
}

fn build_responses_stream_body(plan: &ResponsePlan) -> anyhow::Result<String> {
    let response = build_responses_response_json(plan);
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
    let event_type = match plan.finish {
        FinishPlan::TokenLimit | FinishPlan::ContentFilter => "response.incomplete",
        FinishPlan::Completed | FinishPlan::ToolCalls | FinishPlan::Refusal => "response.completed",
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

fn assert_turns_equivalent(
    plan: &ResponsePlan,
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
        chat.provider_request_id.as_deref() == Some(plan.id.as_str()),
        "chat response id mismatch"
    );
    ensure!(
        responses.provider_request_id.as_deref() == Some(plan.id.as_str()),
        "responses response id mismatch"
    );
    ensure!(
        chat.response_model == plan.model,
        "chat response model mismatch"
    );
    ensure!(
        responses.response_model == plan.model,
        "responses response model mismatch"
    );
    ensure!(
        canonical_usage(chat)? == canonical_usage(responses)?,
        "response usage differs"
    );
    let chat_termination = chat
        .termination
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("chat response has no termination"))?
        .classification;
    let responses_termination = responses
        .termination
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("responses response has no termination"))?
        .classification;
    if plan.finish == FinishPlan::ToolCalls {
        ensure!(
            chat_termination == TerminationClassification::ToolCalls,
            "chat tool response termination mismatch"
        );
        ensure!(
            responses_termination == TerminationClassification::Completed,
            "responses tool response termination mismatch"
        );
    } else {
        let expected = match plan.finish {
            FinishPlan::Completed => TerminationClassification::Completed,
            FinishPlan::TokenLimit => TerminationClassification::TokenLimit,
            FinishPlan::ContentFilter => TerminationClassification::ContentFilter,
            FinishPlan::Refusal => TerminationClassification::Failed,
            FinishPlan::ToolCalls => bail!("tool-call finish in non-tool branch"),
        };
        ensure!(
            chat_termination == expected && responses_termination == expected,
            "response termination differs from expected: chat={chat_termination:?}, responses={responses_termination:?}, expected={expected:?}"
        );
    }
    Ok(())
}

fn check_response_equivalence(plan: &ResponsePlan) -> anyhow::Result<()> {
    let chat_body = serde_json::to_vec(&build_chat_response_json(plan))?;
    let responses_body = serde_json::to_vec(&build_responses_response_json(plan))?;
    let chat_response: ChatResponse = serde_json::from_slice(&chat_body)?;
    let chat = chat_completions::turn_result_from_response(chat_response)?;
    let responses = responses::parse_body_bytes(&responses_body, false)?;
    assert_turns_equivalent(plan, &chat, &responses)?;

    let chat_stream = chat_stream::parse_complete_body(&build_chat_stream_body(plan)?, &[])?;
    let responses_stream =
        responses::parse_streaming_response(&build_responses_stream_body(plan)?)?;
    assert_turns_equivalent(plan, &chat_stream, &responses_stream)?;
    Ok(())
}

fn wire_snapshot_plan() -> AdapterPlan {
    let image = ImagePlan {
        media_type: "image/png".to_string(),
        data_base64: "aW1hZ2U=".to_string(),
    };
    AdapterPlan {
        system: Some("System prompt".to_string()),
        turns: vec![TurnPlan {
            pre_messages: vec![
                MessagePlan {
                    role: Role::Developer,
                    content: "Project context".to_string(),
                    images: Vec::new(),
                },
                MessagePlan {
                    role: Role::User,
                    content: "Inspect the image".to_string(),
                    images: vec![image.clone()],
                },
            ],
            reasoning: Some("Look closely.".to_string()),
            assistant_text: Some("Checking.".to_string()),
            calls: vec![CallPlan {
                name: "Read".to_string(),
                arguments: json!({ "path": "shot.png" }).to_string(),
                output_suffix: "shot.png".to_string(),
                output_images: vec![image],
            }],
            post_context: None,
        }],
        tools: vec![ToolPlan {
            name: "Read".to_string(),
            description: "Read a file".to_string(),
            parameters: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        }],
        supports_images: true,
        stream: true,
        tool_choice: Some(ToolChoice::Auto),
        max_output_tokens: Some(512),
        override_max_output_tokens: None,
        temperature: Some(0.2),
        top_p: Some(0.9),
        top_k: Some(40),
        reasoning_effort: Some(ReasoningEffort::Medium),
        constraint: None,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn chat_and_responses_requests_preserve_shared_semantics(plan in adapter_plan()) {
        check_request_equivalence(&plan)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }

    #[test]
    fn chat_and_responses_parse_equivalent_responses(plan in response_plan()) {
        check_response_equivalence(&plan)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }
}

#[test]
fn sanitized_wire_requests_match_snapshots() -> anyhow::Result<()> {
    let plan = wire_snapshot_plan();
    check_request_equivalence(&plan)?;
    let (chat, responses) = build_request_pair(&plan)?;
    insta::assert_json_snapshot!("chat_completions_request_wire", chat);
    insta::assert_json_snapshot!("responses_request_wire", responses);
    Ok(())
}
