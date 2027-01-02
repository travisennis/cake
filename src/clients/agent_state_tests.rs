use std::path::PathBuf;

use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use uuid::Uuid;

use crate::clients::agent_state::{
    ActiveCheckpoint, ConversationState, PreparationSource, RecordProvenance, SourceRef,
    retained_record_from_source,
};
use crate::clients::compaction::{
    ImageConsumption, InvocationPinKind, SUMMARY_INSTRUCTION_VERSION,
};
use crate::config::Session;
use crate::config::blob_store::TOOL_OUTPUT_EXTERNALIZATION_THRESHOLD_BYTES;
use crate::types::compaction::{
    CHECKPOINT_VERSION, CompactionTrigger, EstimateBasis, EstimatedInput, HistoricalSummaryLookup,
    ModelIdentity, PinReason, RetainedConversationRecord, RetainedRecord, SkillRead,
    SummaryInstructionProvenance,
};
use crate::types::session::MessageData;
use crate::types::{
    CompactionData, ConversationItem, ImagePart, ReasoningContent, ReasoningContentKind,
    ReasoningSummary, ReplaySafety, Role, SessionRecord, StreamRecord, Timestamp,
};

const SESSION_ID: &str = "00000000-0000-0000-0000-000000000258";
const CHECKPOINT_ID: &str = "checkpoint-258";
const TASK_ID: &str = "task-current";
const SUMMARY: &str = "retired context summary";

#[derive(Debug, Clone)]
struct RestorePlan {
    seed_prompt: Vec<(Role, String)>,
    fresh_prompt: Vec<(Role, String)>,
    pre_events: Vec<EventPlan>,
    post_events: Vec<EventPlan>,
    include_lookup: bool,
}

#[derive(Debug, Clone)]
struct EventPlan {
    kind: EventKind,
    retention: Option<RetentionSpec>,
    current_user: bool,
}

#[derive(Debug, Clone)]
enum EventKind {
    User {
        content: String,
        images: Vec<ImageSeed>,
        synthetic: bool,
        source_task: Option<String>,
    },
    Assistant {
        content: String,
    },
    Reasoning {
        content: String,
    },
    Developer {
        content: String,
        agent: bool,
        source_task: Option<String>,
    },
    Tool(ToolPlan),
}

#[derive(Debug, Clone)]
struct ToolPlan {
    tool_name: String,
    output: OutputPlan,
    images: Vec<ImageSeed>,
    replay: Option<ReplaySafety>,
    skill_read: Option<SkillRead>,
    source_task: Option<String>,
}

#[derive(Debug, Clone)]
struct OutputPlan {
    large: bool,
    suffix: String,
}

#[derive(Debug, Clone)]
struct ImageSeed {
    media_type: String,
    data_base64: String,
    content_id: Option<String>,
}

impl ImageSeed {
    fn to_part(&self) -> ImagePart {
        ImagePart {
            media_type: self.media_type.clone(),
            data_base64: self.data_base64.clone(),
            content_id: self.content_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinChoice {
    None,
    UserInput,
    SyntheticInput,
    DeveloperContext,
    SkillInstructions,
    UnconsumedImage,
}

#[derive(Debug, Clone)]
struct RetentionSpec {
    pin: PinChoice,
    unconsumed_images: bool,
}

struct Fixture {
    live: ConversationState,
    restored: ConversationState,
    checkpoint: CompactionData,
    fresh_prompt_len: usize,
    current_user_raw: usize,
    lookup: Option<HistoricalSummaryLookup>,
}

#[derive(Debug, Clone, Copy)]
enum CurrentUserPlacement {
    Retained,
    Raw,
}

#[derive(Debug, Clone, Copy)]
enum RetainedImageMode {
    LegacyPin,
    UnconsumedFlag,
}

#[derive(Debug, Clone, Copy)]
enum LookupNote {
    Absent,
    Present,
}

struct PlanOptions {
    suffix: String,
    seed_developer: bool,
    fresh_developer: bool,
    current_user: CurrentUserPlacement,
    image_mode: RetainedImageMode,
    lookup: LookupNote,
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
        0..=10,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn image_strategy() -> impl Strategy<Value = ImageSeed> {
    (any::<bool>(), any::<bool>()).prop_map(|(jpeg, externalized)| {
        let media_type = if jpeg { "image/jpeg" } else { "image/png" }.to_string();
        if externalized {
            ImageSeed {
                media_type,
                data_base64: String::new(),
                content_id: Some(format!("{:064x}", if jpeg { 2 } else { 1 })),
            }
        } else {
            ImageSeed {
                media_type,
                data_base64: if jpeg { "aW1hZ2Uy" } else { "aW1hZ2Ux" }.to_string(),
                content_id: None,
            }
        }
    })
}

fn tool_name_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Bash"),
        Just("BashSession"),
        Just("mcp__demo__run"),
        Just("tb__demo"),
        Just("Read"),
        Just("ReadImage"),
    ]
    .prop_map(str::to_string)
}

fn task_strategy() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        Just(None::<String>),
        Just(Some(TASK_ID.to_string())),
        Just(Some("task-other".to_string())),
    ]
}

fn replay_strategy() -> impl Strategy<Value = Option<ReplaySafety>> {
    prop_oneof![
        Just(None),
        Just(Some(ReplaySafety::Safe)),
        Just(Some(ReplaySafety::Never)),
    ]
}

fn demo_skill() -> SkillRead {
    SkillRead {
        name: "demo".to_string(),
        path: PathBuf::from("/skills/demo/SKILL.md"),
    }
}

fn skill_strategy() -> impl Strategy<Value = Option<SkillRead>> {
    prop_oneof![Just(None), Just(Some(demo_skill()))]
}

fn tool_plan_strategy() -> impl Strategy<Value = ToolPlan> {
    (
        tool_name_strategy(),
        any::<bool>(),
        text_strategy(),
        prop::collection::vec(image_strategy(), 0..=2),
        replay_strategy(),
        skill_strategy(),
        task_strategy(),
    )
        .prop_map(
            |(tool_name, large, suffix, images, replay, skill_read, source_task)| ToolPlan {
                tool_name,
                output: OutputPlan { large, suffix },
                images,
                replay,
                skill_read,
                source_task,
            },
        )
}

fn user_kind_strategy(allow_synthetic: bool) -> impl Strategy<Value = EventKind> {
    (
        text_strategy(),
        prop::collection::vec(image_strategy(), 0..=2),
        any::<bool>(),
        task_strategy(),
    )
        .prop_map(move |(suffix, images, synthetic, source_task)| {
            let synthetic = allow_synthetic && synthetic;
            EventKind::User {
                content: format!("user {suffix}"),
                images: if synthetic { Vec::new() } else { images },
                synthetic,
                source_task,
            }
        })
}

fn developer_kind_strategy() -> impl Strategy<Value = EventKind> {
    (text_strategy(), any::<bool>(), task_strategy()).prop_map(|(suffix, agent, source_task)| {
        EventKind::Developer {
            content: format!("developer {suffix}"),
            agent,
            source_task,
        }
    })
}

fn event_kind_strategy(allow_synthetic: bool) -> impl Strategy<Value = EventKind> {
    prop_oneof![
        user_kind_strategy(allow_synthetic),
        text_strategy().prop_map(|suffix| EventKind::Assistant {
            content: format!("assistant {suffix}"),
        }),
        text_strategy().prop_map(|suffix| EventKind::Reasoning {
            content: format!("reasoning {suffix}"),
        }),
        developer_kind_strategy(),
        tool_plan_strategy().prop_map(EventKind::Tool),
    ]
}

fn event_images(kind: &EventKind) -> usize {
    match kind {
        EventKind::User { images, .. } => images.len(),
        EventKind::Tool(tool) => tool.images.len(),
        EventKind::Assistant { .. } | EventKind::Reasoning { .. } | EventKind::Developer { .. } => {
            0
        },
    }
}

fn retention_for(kind: &EventKind, choice: u8, mark_unconsumed: bool) -> RetentionSpec {
    let carries_images = event_images(kind) > 0;
    let pin = match kind {
        EventKind::User {
            synthetic: true, ..
        } => {
            if choice.is_multiple_of(2) {
                PinChoice::SyntheticInput
            } else {
                PinChoice::None
            }
        },
        EventKind::User {
            synthetic: false, ..
        } => match choice % 4 {
            1 => PinChoice::UserInput,
            2 if carries_images => PinChoice::UnconsumedImage,
            _ => PinChoice::None,
        },
        EventKind::Developer { .. } => {
            if choice.is_multiple_of(2) {
                PinChoice::DeveloperContext
            } else {
                PinChoice::None
            }
        },
        EventKind::Tool(tool) => match choice % 4 {
            1 if tool.skill_read.is_some() => PinChoice::SkillInstructions,
            2 if carries_images => PinChoice::UnconsumedImage,
            _ => PinChoice::None,
        },
        EventKind::Assistant { .. } | EventKind::Reasoning { .. } => PinChoice::None,
    };
    RetentionSpec {
        pin,
        unconsumed_images: carries_images && mark_unconsumed,
    }
}

fn pre_event_strategy() -> impl Strategy<Value = EventPlan> {
    (event_kind_strategy(true), 0u8..4, 0u8..4, any::<bool>()).prop_map(
        |(kind, skip, choice, mark_unconsumed)| {
            let retention = (skip != 0).then(|| retention_for(&kind, choice, mark_unconsumed));
            EventPlan {
                kind,
                retention,
                current_user: false,
            }
        },
    )
}

fn post_event_strategy() -> impl Strategy<Value = EventPlan> {
    event_kind_strategy(false).prop_map(|kind| {
        let kind = match kind {
            EventKind::Developer { content, agent, .. } => EventKind::Developer {
                content,
                agent,
                source_task: None,
            },
            other => other,
        };
        EventPlan {
            kind,
            retention: None,
            current_user: false,
        }
    })
}

type PromptMessages = Vec<(Role, String)>;

fn prompt_pair(
    suffix: &str,
    seed_developer: bool,
    fresh_developer: bool,
) -> (PromptMessages, PromptMessages) {
    let mut seed = vec![(Role::System, format!("old system {suffix}"))];
    if seed_developer {
        seed.push((Role::Developer, format!("old developer {suffix}")));
    }
    let mut fresh = vec![(Role::System, format!("fresh system {suffix}"))];
    if fresh_developer {
        fresh.push((Role::Developer, format!("fresh developer {suffix}")));
    }
    (seed, fresh)
}

fn tool_event(
    tool_name: &str,
    output: OutputPlan,
    images: Vec<ImageSeed>,
    replay: Option<ReplaySafety>,
    skill_read: Option<SkillRead>,
    source_task: Option<String>,
    retention: Option<RetentionSpec>,
) -> EventPlan {
    EventPlan {
        kind: EventKind::Tool(ToolPlan {
            tool_name: tool_name.to_string(),
            output,
            images,
            replay,
            skill_read,
            source_task,
        }),
        retention,
        current_user: false,
    }
}

fn probe_image() -> ImageSeed {
    ImageSeed {
        media_type: "image/png".to_string(),
        data_base64: "aW1hZ2U=".to_string(),
        content_id: None,
    }
}

fn append_pre_probes(
    suffix: &str,
    random_pre: Vec<EventPlan>,
    pre_events: &mut Vec<EventPlan>,
    retained_current_user: bool,
    legacy_image_pin: bool,
) {
    pre_events.push(tool_event(
        "Bash",
        OutputPlan {
            large: true,
            suffix: format!("retained {suffix}"),
        },
        Vec::new(),
        Some(ReplaySafety::Safe),
        Some(demo_skill()),
        Some(TASK_ID.to_string()),
        Some(RetentionSpec {
            pin: PinChoice::SkillInstructions,
            unconsumed_images: false,
        }),
    ));
    pre_events.extend(random_pre);
    pre_events.push(EventPlan {
        kind: EventKind::Developer {
            content: format!("retained developer {suffix}"),
            agent: false,
            source_task: Some(TASK_ID.to_string()),
        },
        retention: Some(RetentionSpec {
            pin: PinChoice::DeveloperContext,
            unconsumed_images: false,
        }),
        current_user: false,
    });
    pre_events.push(tool_event(
        "ReadImage",
        OutputPlan {
            large: false,
            suffix: format!("image {suffix}"),
        },
        vec![probe_image()],
        None,
        None,
        Some("task-other".to_string()),
        Some(RetentionSpec {
            pin: if legacy_image_pin {
                PinChoice::UnconsumedImage
            } else {
                PinChoice::None
            },
            unconsumed_images: !legacy_image_pin,
        }),
    ));
    if retained_current_user {
        pre_events.push(EventPlan {
            kind: EventKind::User {
                content: format!("retained current {suffix}"),
                images: Vec::new(),
                synthetic: false,
                source_task: Some("task-other".to_string()),
            },
            retention: Some(RetentionSpec {
                pin: PinChoice::UserInput,
                unconsumed_images: false,
            }),
            current_user: true,
        });
    }
}

fn append_post_probes(suffix: &str, post_events: &mut Vec<EventPlan>, retained_current_user: bool) {
    post_events.push(tool_event(
        "mcp__demo__run",
        OutputPlan {
            large: true,
            suffix: format!("raw {suffix}"),
        },
        Vec::new(),
        Some(ReplaySafety::Never),
        None,
        Some("task-other".to_string()),
        None,
    ));
    post_events.push(tool_event(
        "Bash",
        OutputPlan {
            large: true,
            suffix: format!("raw image {suffix}"),
        },
        vec![probe_image()],
        Some(ReplaySafety::Safe),
        None,
        Some("task-other".to_string()),
        None,
    ));
    if !retained_current_user {
        post_events.push(EventPlan {
            kind: EventKind::User {
                content: format!("raw current {suffix}"),
                images: Vec::new(),
                synthetic: false,
                source_task: Some(TASK_ID.to_string()),
            },
            retention: None,
            current_user: true,
        });
    }
}

fn build_restore_plan(
    options: &PlanOptions,
    random_pre: Vec<EventPlan>,
    random_post: Vec<EventPlan>,
) -> RestorePlan {
    let (seed_prompt, fresh_prompt) = prompt_pair(
        &options.suffix,
        options.seed_developer,
        options.fresh_developer,
    );
    let retained_current_user = matches!(options.current_user, CurrentUserPlacement::Retained);
    let legacy_image_pin = matches!(options.image_mode, RetainedImageMode::LegacyPin);
    let mut pre_events = Vec::new();
    append_pre_probes(
        &options.suffix,
        random_pre,
        &mut pre_events,
        retained_current_user,
        legacy_image_pin,
    );
    let mut post_events = random_post;
    append_post_probes(&options.suffix, &mut post_events, retained_current_user);
    RestorePlan {
        seed_prompt,
        fresh_prompt,
        pre_events,
        post_events,
        include_lookup: matches!(options.lookup, LookupNote::Present),
    }
}

fn restore_plan() -> impl Strategy<Value = RestorePlan> {
    (
        text_strategy(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(pre_event_strategy(), 0..=3),
        prop::collection::vec(post_event_strategy(), 0..=3),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                suffix,
                seed_developer,
                fresh_developer,
                random_pre,
                random_post,
                retained_current_user,
                legacy_image_pin,
                include_lookup,
            )| {
                build_restore_plan(
                    &PlanOptions {
                        suffix,
                        seed_developer,
                        fresh_developer,
                        current_user: if retained_current_user {
                            CurrentUserPlacement::Retained
                        } else {
                            CurrentUserPlacement::Raw
                        },
                        image_mode: if legacy_image_pin {
                            RetainedImageMode::LegacyPin
                        } else {
                            RetainedImageMode::UnconsumedFlag
                        },
                        lookup: if include_lookup {
                            LookupNote::Present
                        } else {
                            LookupNote::Absent
                        },
                    },
                    random_pre,
                    random_post,
                )
            },
        )
}

fn tool_output_text(plan: &ToolPlan) -> String {
    if plan.output.large {
        format!(
            "{}\n{}",
            "row\n".repeat(TOOL_OUTPUT_EXTERNALIZATION_THRESHOLD_BYTES / 4),
            plan.output.suffix
        )
    } else {
        format!("short {}", plan.output.suffix)
    }
}

fn append_event(
    state: &mut ConversationState,
    event: &EventPlan,
    next_call: &mut usize,
) -> anyhow::Result<Vec<usize>> {
    let start = state.history().len();
    match &event.kind {
        EventKind::User {
            content,
            images,
            synthetic,
            source_task,
        } => {
            if *synthetic {
                state.push_synthetic_user_message(content.clone(), source_task.as_deref());
            } else {
                let parts = images.iter().map(ImageSeed::to_part).collect();
                state.push_user_message(content.clone(), source_task.as_deref(), parts);
            }
        },
        EventKind::Assistant { content } => {
            let item = ConversationItem::Message {
                role: Role::Assistant,
                content: content.clone(),
                id: Some(format!("assistant-{start}")),
                status: Some("completed".to_string()),
                timestamp: Some(Timestamp::UNIX_EPOCH),
                images: Vec::new(),
            };
            let provenance = RecordProvenance::live(&item, None, None);
            state.extend_turn_items_with_provenance([(item, provenance)]);
        },
        EventKind::Reasoning { content } => {
            let item = ConversationItem::Reasoning {
                id: format!("reasoning-{start}"),
                summary: Some(vec![ReasoningSummary::summary_text(content.clone())]),
                encrypted_content: Some(format!("encrypted-{start}")),
                content: Some(vec![ReasoningContent {
                    content_type: ReasoningContentKind::ReasoningText,
                    text: Some(content.clone()),
                }]),
                timestamp: Some(Timestamp::UNIX_EPOCH),
            };
            let provenance = RecordProvenance::live(&item, None, None);
            state.extend_turn_items_with_provenance([(item, provenance)]);
        },
        EventKind::Developer {
            content,
            agent,
            source_task,
        } => {
            if *agent {
                state.append_agent_notification(content.clone(), source_task.as_deref());
            } else {
                let items =
                    state.append_developer_context(vec![content.clone()], source_task.as_deref());
                anyhow::ensure!(
                    items.len() == 1,
                    "developer event did not append one message"
                );
            }
        },
        EventKind::Tool(tool) => {
            let call_id = format!("call-{}", *next_call);
            *next_call += 1;
            let call = ConversationItem::FunctionCall {
                id: format!("item-{call_id}"),
                call_id: call_id.clone(),
                name: tool.tool_name.clone(),
                arguments: format!("{{\"input\":\"{}\"}}", tool.output.suffix),
                timestamp: Some(Timestamp::UNIX_EPOCH),
            };
            let call_provenance =
                RecordProvenance::live(&call, tool.source_task.clone(), tool.replay);
            state.extend_turn_items_with_provenance([(call, call_provenance)]);
            let images: Vec<ImagePart> = tool.images.iter().map(ImageSeed::to_part).collect();
            let has_images = !images.is_empty();
            let provenance = RecordProvenance::live_tool_output(
                tool.source_task.clone(),
                tool.replay,
                tool.skill_read.clone(),
                has_images,
            );
            state.push_tool_output(
                &tool.tool_name,
                call_id,
                tool_output_text(tool),
                images,
                provenance,
            );
        },
    }
    Ok((start..state.history().len()).collect())
}

fn retained_record_with_spec(
    live: &ConversationState,
    index: usize,
    spec: &RetentionSpec,
) -> anyhow::Result<RetainedRecord> {
    let mut record =
        retained_record_from_source(&live.history()[index], &live.records.provenance()[index]);
    record.unconsumed_images = spec.unconsumed_images;
    record.pin = match spec.pin {
        PinChoice::None => None,
        PinChoice::UserInput => {
            record.source_task = Some(TASK_ID.to_string());
            Some(PinReason::UserInput)
        },
        PinChoice::SyntheticInput => Some(PinReason::SyntheticInput),
        PinChoice::DeveloperContext => Some(PinReason::DeveloperContext),
        PinChoice::SkillInstructions => {
            let skill = record
                .skill_read
                .clone()
                .ok_or_else(|| anyhow::anyhow!("skill pin without skill provenance"))?;
            Some(PinReason::SkillInstructions {
                name: skill.name,
                path: skill.path,
            })
        },
        PinChoice::UnconsumedImage => Some(PinReason::UnconsumedImage),
    };
    Ok(record)
}

fn build_retained(
    live: &ConversationState,
    events: &[EventPlan],
    indices: &[Vec<usize>],
) -> anyhow::Result<Vec<RetainedRecord>> {
    let mut retained = Vec::new();
    for (event, event_indices) in events.iter().zip(indices) {
        let Some(spec) = event.retention.as_ref() else {
            continue;
        };
        if let EventKind::Tool(_) = &event.kind {
            let [call_index, output_index] = event_indices.as_slice() else {
                anyhow::bail!("tool event must append one call and one output");
            };
            retained.push(retained_record_from_source(
                &live.history()[*call_index],
                &live.records.provenance()[*call_index],
            ));
            retained.push(retained_record_with_spec(live, *output_index, spec)?);
        } else {
            let [index] = event_indices.as_slice() else {
                anyhow::bail!("message event must append one raw item");
            };
            retained.push(retained_record_with_spec(live, *index, spec)?);
        }
    }
    Ok(retained)
}

fn build_checkpoint(retained: Vec<RetainedRecord>) -> CompactionData {
    CompactionData {
        checkpoint_version: CHECKPOINT_VERSION,
        checkpoint_id: CHECKPOINT_ID.to_string(),
        session_id: SESSION_ID.to_string(),
        task_id: TASK_ID.to_string(),
        timestamp: Timestamp::UNIX_EPOCH,
        trigger: CompactionTrigger::Manual,
        cause: None,
        strategy: None,
        strategy_fallback: false,
        summary_target_tokens: None,
        estimated_summary_tokens: None,
        summary: SUMMARY.to_string(),
        retained,
        model: ModelIdentity {
            model: "test-model".to_string(),
            model_config: None,
            reasoning_effort: None,
        },
        summary_instruction_version: SUMMARY_INSTRUCTION_VERSION,
        summary_instruction_provenance: Some(Box::new(SummaryInstructionProvenance::from_base(
            None,
        ))),
        estimated_input: EstimatedInput {
            before_tokens: 100,
            after_tokens: 50,
            basis: EstimateBasis::ContentClass,
        },
        summary_usage: None,
        summary_time_ms: None,
    }
}

fn session_for_seed(
    plan: &RestorePlan,
    live: &ConversationState,
    prompt_len: usize,
    boundary_raw: usize,
    checkpoint: &CompactionData,
) -> Session {
    let mut session = Session::new(Uuid::from_u128(258), PathBuf::from("/workspace"));
    for (role, content) in &plan.seed_prompt {
        session.records.push(SessionRecord::Message(MessageData {
            role: *role,
            content: content.clone(),
            id: None,
            status: None,
            timestamp: Some(Timestamp::UNIX_EPOCH),
            images: Vec::new(),
            undelivered: false,
            origin: None,
        }));
    }
    let history = live.history();
    let provenance = live.records.provenance();
    for index in prompt_len..boundary_raw {
        session.records.push(SessionRecord::from(
            StreamRecord::from_conversation_item_with_replay(
                &history[index],
                provenance[index].replay,
            ),
        ));
    }
    session
        .records
        .push(SessionRecord::Compaction(checkpoint.clone()));
    for index in boundary_raw..history.len() {
        session.records.push(SessionRecord::from(
            StreamRecord::from_conversation_item_with_replay(
                &history[index],
                provenance[index].replay,
            ),
        ));
    }
    session
}

fn build_fixture(plan: &RestorePlan) -> anyhow::Result<Fixture> {
    let fresh_prompt_len = plan.fresh_prompt.len();
    let mut live = ConversationState::new(&plan.fresh_prompt);
    let mut next_call = 0usize;
    let mut pre_indices = Vec::new();
    let mut current_user_raw = None;
    for event in &plan.pre_events {
        let start = live.history().len();
        let indices = append_event(&mut live, event, &mut next_call)?;
        if event.current_user {
            anyhow::ensure!(
                indices.len() == 1,
                "current user event appended multiple items"
            );
            current_user_raw = Some(start);
        }
        pre_indices.push(indices);
    }
    let boundary_raw = live.history().len();
    let retained = build_retained(&live, &plan.pre_events, &pre_indices)?;
    let checkpoint = build_checkpoint(retained);
    live.activate_checkpoint(checkpoint.clone())?;
    for event in &plan.post_events {
        let start = live.history().len();
        let _ = append_event(&mut live, event, &mut next_call)?;
        if event.current_user {
            current_user_raw = Some(start);
        }
    }
    let current_user_raw =
        current_user_raw.ok_or_else(|| anyhow::anyhow!("restore plan has no current user"))?;
    let session = session_for_seed(plan, &live, fresh_prompt_len, boundary_raw, &checkpoint);
    let seed = session.context_seed();
    let expected_boundary = plan.seed_prompt.len() + boundary_raw.saturating_sub(fresh_prompt_len);
    anyhow::ensure!(
        seed.boundary == Some(expected_boundary),
        "seed boundary {:?}, expected {expected_boundary}",
        seed.boundary
    );
    anyhow::ensure!(
        seed.checkpoint.is_some(),
        "checkpoint was not restored from session seed"
    );
    let mut restored = ConversationState::new(&plan.fresh_prompt);
    restored.with_restored_context(seed)?;
    let lookup = plan.include_lookup.then(|| {
        HistoricalSummaryLookup::new(SESSION_ID, PathBuf::from("/sessions/session-258.jsonl"))
    });
    Ok(Fixture {
        live,
        restored,
        checkpoint,
        fresh_prompt_len,
        current_user_raw,
        lookup,
    })
}

fn snapshot_json<T: serde::Serialize>(value: &T) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::to_value(value)?)
}

fn prompt_snapshot(items: &[ConversationItem], prompt_len: usize) -> Vec<ConversationItem> {
    let mut snapshot: Vec<ConversationItem> = items.iter().take(prompt_len).cloned().collect();
    for item in &mut snapshot {
        if let ConversationItem::Message { timestamp, .. } = item {
            *timestamp = None;
        }
    }
    snapshot
}

fn entry_snapshot(state: &ConversationState) -> Vec<(String, String, String, String, usize)> {
    state
        .tool_output_entries()
        .into_iter()
        .map(|entry| {
            (
                entry.handle,
                entry.tool_name,
                entry.call_id,
                entry.output.to_string(),
                entry.line_count,
            )
        })
        .collect()
}

fn retained_record_image_count(record: &RetainedRecord) -> usize {
    match &record.record {
        RetainedConversationRecord::Message(data) => data.images.len(),
        RetainedConversationRecord::FunctionCallOutput(data) => data.images.len(),
        RetainedConversationRecord::Reasoning(_) | RetainedConversationRecord::FunctionCall(_) => 0,
    }
}

fn expected_retained_consumption(record: &RetainedRecord) -> ImageConsumption {
    if record.unconsumed_images || record.pin == Some(PinReason::UnconsumedImage) {
        ImageConsumption::Unconsumed
    } else {
        ImageConsumption::Consumed
    }
}

fn assert_request_context_parity(fixture: &Fixture, prompt_len: usize, source_len: usize) {
    for project_tool_outputs in [false, true] {
        let live_context = fixture
            .live
            .request_context(project_tool_outputs, fixture.lookup.as_ref());
        let restored_context = fixture
            .restored
            .request_context(project_tool_outputs, fixture.lookup.as_ref());
        assert_eq!(live_context.len(), restored_context.len());
        assert_eq!(live_context.len(), source_len);
        assert_eq!(
            live_context.get(prompt_len..),
            restored_context.get(prompt_len..)
        );
        assert_eq!(
            prompt_snapshot(&live_context, prompt_len),
            prompt_snapshot(&restored_context, prompt_len)
        );
    }
}

fn live_retained_len(fixture: &Fixture) -> anyhow::Result<usize> {
    fixture
        .live
        .checkpoint
        .as_ref()
        .map(ActiveCheckpoint::retained_len)
        .ok_or_else(|| anyhow::anyhow!("live state has no active checkpoint"))
}

fn assert_raw_state_parity(fixture: &Fixture, prompt_len: usize) -> anyhow::Result<()> {
    assert_eq!(
        fixture.live.leading_prompt_messages(),
        fixture.restored.leading_prompt_messages()
    );
    assert_eq!(
        fixture.live.history().len(),
        fixture.restored.history().len()
    );
    assert_eq!(
        fixture.live.history().get(prompt_len..),
        fixture.restored.history().get(prompt_len..)
    );
    for index in prompt_len..fixture.live.history().len() {
        assert_eq!(
            fixture.live.records.provenance()[index].replay,
            fixture.restored.records.provenance()[index].replay
        );
    }
    let live_checkpoint = fixture
        .live
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("live state has no active checkpoint"))?;
    let restored_checkpoint = fixture
        .restored
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("restored state has no active checkpoint"))?;
    assert_eq!(
        snapshot_json(live_checkpoint.checkpoint())?,
        snapshot_json(restored_checkpoint.checkpoint())?
    );
    assert_eq!(
        snapshot_json(&fixture.checkpoint)?,
        snapshot_json(restored_checkpoint.checkpoint())?
    );
    Ok(())
}

fn assert_live_projection_application(
    fixture: &Fixture,
    source_refs: &[SourceRef],
    lookup: Option<&HistoricalSummaryLookup>,
) {
    let full_context = fixture.live.request_context(false, lookup);
    let projected_context = fixture.live.request_context(true, lookup);
    let mut retained_projected = 0usize;
    let mut raw_projected = 0usize;
    for (index, source_ref) in source_refs.iter().enumerate() {
        if full_context.get(index) != projected_context.get(index) {
            match source_ref {
                SourceRef::Retained(_) => retained_projected += 1,
                SourceRef::Raw(_) => raw_projected += 1,
                SourceRef::Prompt | SourceRef::Summary => {},
            }
        }
    }
    assert!(
        retained_projected > 0,
        "retained projection was not applied to the live request"
    );
    assert!(
        raw_projected > 0,
        "raw projection was not applied to the live request"
    );
    let live_entries = entry_snapshot(&fixture.live);
    assert_eq!(live_entries, entry_snapshot(&fixture.restored));
    assert_ne!(live_entries.len(), 0);
}

fn assert_preparation_records(
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
    prompt_len: usize,
    retained_end: usize,
) -> anyhow::Result<()> {
    for index in prompt_len..retained_end {
        assert_eq!(
            snapshot_json(&live_source.records[index])?,
            snapshot_json(&restored_source.records[index])?
        );
    }
    for index in retained_end..live_source.records.len() {
        assert_eq!(
            snapshot_json(&live_source.records[index].record)?,
            snapshot_json(&restored_source.records[index].record)?
        );
        assert_eq!(
            live_source.records[index].unconsumed_images,
            restored_source.records[index].unconsumed_images
        );
    }
    Ok(())
}

fn assert_preparation_images(
    source_refs: &[SourceRef],
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
    prompt_len: usize,
) {
    for (index, (source_ref, record)) in source_refs
        .iter()
        .zip(&live_source.records)
        .enumerate()
        .skip(prompt_len)
    {
        match source_ref {
            SourceRef::Prompt | SourceRef::Summary => {
                assert_eq!(
                    live_source.image_consumption[index],
                    ImageConsumption::Consumed
                );
                assert_eq!(
                    restored_source.image_consumption[index],
                    ImageConsumption::Consumed
                );
            },
            SourceRef::Retained(_) => {
                let expected = expected_retained_consumption(record);
                assert_eq!(live_source.image_consumption[index], expected);
                assert_eq!(restored_source.image_consumption[index], expected);
            },
            SourceRef::Raw(_) => {
                if retained_record_image_count(record) == 0 {
                    assert_eq!(
                        live_source.image_consumption[index],
                        ImageConsumption::Consumed
                    );
                    assert_eq!(
                        restored_source.image_consumption[index],
                        ImageConsumption::Consumed
                    );
                } else {
                    assert_eq!(
                        live_source.image_consumption[index],
                        ImageConsumption::Unconsumed
                    );
                    assert_eq!(
                        restored_source.image_consumption[index],
                        ImageConsumption::Unknown
                    );
                }
            },
        }
    }
}

fn assert_preparation_projections(source_refs: &[SourceRef], live_source: &PreparationSource) {
    let mut retained_some = 0usize;
    let mut raw_some = 0usize;
    for (source_ref, projection) in source_refs.iter().zip(&live_source.projections) {
        if projection.is_some() {
            match source_ref {
                SourceRef::Retained(_) => retained_some += 1,
                SourceRef::Raw(_) => raw_some += 1,
                SourceRef::Prompt | SourceRef::Summary => {},
            }
        }
    }
    assert!(retained_some > 0);
    assert!(raw_some > 0);
}

fn assert_preparation_parity(
    fixture: &Fixture,
    prompt_len: usize,
    source_refs: &[SourceRef],
    lookup: Option<&HistoricalSummaryLookup>,
    retained_len: usize,
) -> anyhow::Result<()> {
    let retained_end = prompt_len + 1 + retained_len;
    for project_tool_outputs in [false, true] {
        let live_source = fixture.live.preparation_source(
            fixture.current_user_raw,
            fixture.current_user_raw,
            TASK_ID,
            project_tool_outputs,
            lookup,
        )?;
        let restored_source = fixture.restored.preparation_source(
            fixture.current_user_raw,
            fixture.current_user_raw,
            TASK_ID,
            project_tool_outputs,
            lookup,
        )?;
        assert_eq!(live_source.prompt_prefix_len, prompt_len);
        assert_eq!(
            live_source.prompt_prefix_len,
            restored_source.prompt_prefix_len
        );
        assert_eq!(
            live_source.current_user_input,
            restored_source.current_user_input
        );
        assert!(live_source.current_user_input.is_some());
        assert_eq!(live_source.invocation_pins, restored_source.invocation_pins);
        assert!(
            live_source
                .invocation_pins
                .iter()
                .any(|pin| pin.kind == InvocationPinKind::UserInput)
        );
        assert!(
            live_source
                .invocation_pins
                .iter()
                .any(|pin| pin.kind == InvocationPinKind::DeveloperContext)
        );
        assert_eq!(live_source.projections, restored_source.projections);
        assert_eq!(live_source.records.len(), source_refs.len());
        assert_eq!(live_source.image_consumption.len(), source_refs.len());
        assert_preparation_records(&live_source, &restored_source, prompt_len, retained_end)?;
        assert_preparation_images(source_refs, &live_source, &restored_source, prompt_len);
        if project_tool_outputs {
            assert_preparation_projections(source_refs, &live_source);
        }
    }
    Ok(())
}

fn check_projection_restore_parity(plan: &RestorePlan) -> anyhow::Result<()> {
    let fixture = build_fixture(plan)?;
    let prompt_len = fixture.fresh_prompt_len;
    let lookup = fixture.lookup.as_ref();
    let source_refs = fixture.live.request_source_refs();
    assert_eq!(source_refs, fixture.restored.request_source_refs());
    assert_raw_state_parity(&fixture, prompt_len)?;
    assert_request_context_parity(&fixture, prompt_len, source_refs.len());
    assert_live_projection_application(&fixture, &source_refs, lookup);
    let retained_len = live_retained_len(&fixture)?;
    assert_preparation_parity(&fixture, prompt_len, &source_refs, lookup, retained_len)?;
    Ok(())
}

fn assert_checkpoint_parity(fixture: &Fixture) -> anyhow::Result<()> {
    let live_checkpoint = fixture
        .live
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("live state has no active checkpoint"))?;
    let restored_checkpoint = fixture
        .restored
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("restored state has no active checkpoint"))?;
    assert_eq!(
        snapshot_json(live_checkpoint.checkpoint())?,
        snapshot_json(restored_checkpoint.checkpoint())?
    );
    Ok(())
}

fn preparation_sources(
    fixture: &Fixture,
    project_tool_outputs: bool,
) -> anyhow::Result<(PreparationSource, PreparationSource)> {
    let live = fixture.live.preparation_source(
        fixture.current_user_raw,
        fixture.current_user_raw,
        TASK_ID,
        project_tool_outputs,
        fixture.lookup.as_ref(),
    )?;
    let restored = fixture.restored.preparation_source(
        fixture.current_user_raw,
        fixture.current_user_raw,
        TASK_ID,
        project_tool_outputs,
        fixture.lookup.as_ref(),
    )?;
    Ok((live, restored))
}

fn image_source_refs(source_refs: &[SourceRef], live_source: &PreparationSource) -> Vec<SourceRef> {
    let image_refs: Vec<SourceRef> = source_refs
        .iter()
        .zip(&live_source.records)
        .filter_map(|(source_ref, record)| {
            (retained_record_image_count(record) > 0
                && !matches!(source_ref, SourceRef::Prompt | SourceRef::Summary))
            .then_some(*source_ref)
        })
        .collect();
    assert!(
        image_refs
            .iter()
            .any(|source| matches!(source, SourceRef::Retained(_)))
    );
    assert!(
        image_refs
            .iter()
            .any(|source| matches!(source, SourceRef::Raw(_)))
    );
    image_refs
}

fn assert_initial_image_consumption(
    source_refs: &[SourceRef],
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
) {
    for (index, (source_ref, record)) in source_refs.iter().zip(&live_source.records).enumerate() {
        match source_ref {
            SourceRef::Retained(_) => {
                let expected = expected_retained_consumption(record);
                assert_eq!(live_source.image_consumption[index], expected);
                assert_eq!(restored_source.image_consumption[index], expected);
            },
            SourceRef::Raw(_) if retained_record_image_count(record) > 0 => {
                assert_eq!(
                    live_source.image_consumption[index],
                    ImageConsumption::Unconsumed
                );
                assert_eq!(
                    restored_source.image_consumption[index],
                    ImageConsumption::Unknown
                );
            },
            _ => {},
        }
    }
}

fn assert_image_output_projection_disabled(
    fixture: &Fixture,
    source_refs: &[SourceRef],
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
) -> anyhow::Result<()> {
    let live_full = fixture.live.request_context(true, fixture.lookup.as_ref());
    let restored_full = fixture
        .restored
        .request_context(true, fixture.lookup.as_ref());
    assert_eq!(live_full.len(), source_refs.len());
    assert_eq!(restored_full.len(), source_refs.len());
    let mut found = false;
    for (index, (source_ref, record)) in source_refs.iter().zip(&live_source.records).enumerate() {
        if !matches!(source_ref, SourceRef::Raw(_)) {
            continue;
        }
        let RetainedConversationRecord::FunctionCallOutput(data) = &record.record else {
            continue;
        };
        if data.images.is_empty() || data.output.len() < TOOL_OUTPUT_EXTERNALIZATION_THRESHOLD_BYTES
        {
            continue;
        }
        found = true;
        assert!(live_source.projections[index].is_none());
        assert!(restored_source.projections[index].is_none());
        assert!(
            !fixture
                .live
                .tool_output_entries()
                .iter()
                .any(|entry| entry.call_id == data.call_id)
        );
        assert_eq!(live_full.get(index), restored_full.get(index));
        match live_full.get(index) {
            Some(ConversationItem::FunctionCallOutput { output, .. }) => {
                assert_eq!(output.as_ref(), data.output.as_str());
            },
            other => anyhow::bail!("raw output projected to unexpected item {other:?}"),
        }
    }
    assert!(found, "fixture has no oversized image-bearing output");
    Ok(())
}

fn expected_marked_pin(pin: Option<&PinReason>) -> Option<PinReason> {
    if pin == Some(&PinReason::UnconsumedImage) {
        None
    } else {
        pin.cloned()
    }
}

fn assert_marked_image_records(
    source_refs: &[SourceRef],
    image_refs: &[SourceRef],
    pins_before: &[Option<PinReason>],
    live_marked: &PreparationSource,
    restored_marked: &PreparationSource,
) {
    for (index, source_ref) in source_refs.iter().enumerate() {
        if !image_refs.contains(source_ref) {
            continue;
        }
        assert_eq!(
            live_marked.image_consumption[index],
            ImageConsumption::Consumed
        );
        assert_eq!(
            restored_marked.image_consumption[index],
            ImageConsumption::Consumed
        );
        if matches!(source_ref, SourceRef::Retained(_)) {
            let expected_pin = expected_marked_pin(pins_before[index].as_ref());
            assert!(!live_marked.records[index].unconsumed_images);
            assert!(!restored_marked.records[index].unconsumed_images);
            assert_eq!(live_marked.records[index].pin, expected_pin);
            assert_eq!(restored_marked.records[index].pin, expected_pin);
        }
    }
}

fn mark_images_and_assert(
    fixture: &mut Fixture,
    source_refs: &[SourceRef],
    image_refs: &[SourceRef],
    pins_before: &[Option<PinReason>],
) -> anyhow::Result<()> {
    fixture.live.mark_images_consumed(image_refs);
    fixture.restored.mark_images_consumed(image_refs);
    assert_checkpoint_parity(fixture)?;
    let (live_marked, restored_marked) = preparation_sources(fixture, true)?;
    assert_marked_image_records(
        source_refs,
        image_refs,
        pins_before,
        &live_marked,
        &restored_marked,
    );
    Ok(())
}

fn assert_no_images_after_drop(fixture: &Fixture) -> anyhow::Result<()> {
    for item in fixture
        .live
        .history()
        .iter()
        .chain(fixture.restored.history())
    {
        assert_eq!(item.image_count(), 0);
    }
    for record in fixture
        .live
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("live state has no active checkpoint"))?
        .retained_records()
        .iter()
        .chain(
            fixture
                .restored
                .checkpoint
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("restored state has no active checkpoint"))?
                .retained_records(),
        )
    {
        assert_eq!(retained_record_image_count(record), 0);
        assert!(!record.unconsumed_images);
        assert!(!matches!(record.pin, Some(PinReason::UnconsumedImage)));
    }
    for provenance in fixture
        .live
        .records
        .provenance()
        .iter()
        .chain(fixture.restored.records.provenance())
    {
        assert_eq!(provenance.image_consumption, ImageConsumption::Consumed);
    }
    assert_checkpoint_parity(fixture)
}

fn assert_after_image_drop(
    fixture: &mut Fixture,
    prompt_len: usize,
    source_refs: &[SourceRef],
) -> anyhow::Result<()> {
    let live_dropped = fixture.live.drop_images();
    let restored_dropped = fixture.restored.drop_images();
    assert_eq!(live_dropped, restored_dropped);
    assert!(live_dropped > 0);
    assert_eq!(fixture.live.drop_images(), 0);
    assert_eq!(fixture.restored.drop_images(), 0);
    assert_no_images_after_drop(fixture)?;
    assert_request_context_parity(fixture, prompt_len, source_refs.len());
    let (live_after, restored_after) = preparation_sources(fixture, true)?;
    for source in [&live_after, &restored_after] {
        assert!(
            source
                .image_consumption
                .iter()
                .all(|consumption| *consumption == ImageConsumption::Consumed)
        );
        assert_eq!(
            source
                .records
                .iter()
                .map(retained_record_image_count)
                .sum::<usize>(),
            0
        );
    }
    Ok(())
}

fn check_image_state_restore(plan: &RestorePlan) -> anyhow::Result<()> {
    let mut fixture = build_fixture(plan)?;
    let prompt_len = fixture.fresh_prompt_len;
    let source_refs = fixture.live.request_source_refs();
    assert_eq!(source_refs, fixture.restored.request_source_refs());
    assert_checkpoint_parity(&fixture)?;
    assert_request_context_parity(&fixture, prompt_len, source_refs.len());
    let (live_source, restored_source) = preparation_sources(&fixture, true)?;
    assert_eq!(live_source.projections, restored_source.projections);
    let image_refs = image_source_refs(&source_refs, &live_source);
    assert_initial_image_consumption(&source_refs, &live_source, &restored_source);
    assert_image_output_projection_disabled(
        &fixture,
        &source_refs,
        &live_source,
        &restored_source,
    )?;
    let pins_before: Vec<Option<PinReason>> = live_source
        .records
        .iter()
        .map(|record| record.pin.clone())
        .collect();
    mark_images_and_assert(&mut fixture, &source_refs, &image_refs, &pins_before)?;
    assert_after_image_drop(&mut fixture, prompt_len, &source_refs)?;
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn checkpoint_projection_restore_matches_live_context_and_provenance(plan in restore_plan()) {
        check_projection_restore_parity(&plan)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }

    #[test]
    fn checkpoint_restore_preserves_image_state_and_conservative_consumption(
        plan in restore_plan(),
    ) {
        check_image_state_restore(&plan)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }
}
