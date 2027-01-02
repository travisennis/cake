use std::path::PathBuf;

use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use uuid::Uuid;

use crate::clients::agent_state::{
    ConversationState, PreparationSource, RecordProvenance, SourceRef, retained_record_from_source,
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
    CompactionData, ConversationItem, ImagePart, ReplaySafety, Role, SessionRecord, StreamRecord,
    Timestamp,
};

const SESSION_ID: &str = "00000000-0000-0000-0000-000000000258";
const CHECKPOINT_ID: &str = "checkpoint-258";
const TASK_ID: &str = "task-current";
const SUMMARY: &str = "retired context summary";
const PROPTEST_SEED: u64 = 0x0258_0001;

struct Fixture {
    live: ConversationState,
    restored: ConversationState,
    fresh_prompt_len: usize,
    current_user_raw: usize,
}

#[derive(Debug, Clone, Copy)]
struct RestoreShape {
    seed_developers: usize,
    fresh_developers: usize,
    retained_exchanges: usize,
    raw_exchanges: usize,
}

fn prompt(system: &str, developers: usize) -> Vec<(Role, String)> {
    let mut messages = vec![(Role::System, system.to_string())];
    for index in 0..developers {
        messages.push((Role::Developer, format!("{system} developer {index}")));
    }
    messages
}

fn large_output(label: &str) -> String {
    format!(
        "{}\n{label}",
        "row\n".repeat(TOOL_OUTPUT_EXTERNALIZATION_THRESHOLD_BYTES / 4)
    )
}

fn image(data_base64: &str) -> ImagePart {
    ImagePart {
        media_type: "image/png".to_string(),
        data_base64: data_base64.to_string(),
        content_id: None,
    }
}

fn demo_skill() -> SkillRead {
    SkillRead {
        name: "demo".to_string(),
        path: PathBuf::from("/skills/demo/SKILL.md"),
    }
}

fn push_tool_exchange(
    state: &mut ConversationState,
    call_id: &str,
    tool_name: &str,
    output: String,
    replay: Option<ReplaySafety>,
    images: Vec<ImagePart>,
    skill_read: Option<SkillRead>,
) -> (usize, usize) {
    let call_index = state.history().len();
    let call = ConversationItem::FunctionCall {
        id: format!("item-{call_id}"),
        call_id: call_id.to_string(),
        name: tool_name.to_string(),
        arguments: "{\"input\":\"test\"}".to_string(),
        timestamp: Some(Timestamp::UNIX_EPOCH),
    };
    let call_provenance = RecordProvenance::live(&call, None, replay);
    state.extend_turn_items_with_provenance([(call, call_provenance)]);
    let output_provenance =
        RecordProvenance::live_tool_output(None, replay, skill_read, !images.is_empty());
    state.push_tool_output(
        tool_name,
        call_id.to_string(),
        output,
        images,
        output_provenance,
    );
    (call_index, call_index + 1)
}

fn retained_from(state: &ConversationState, index: usize) -> RetainedRecord {
    retained_record_from_source(&state.history()[index], &state.records.provenance()[index])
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

fn snapshot_json<T: serde::Serialize>(value: &T) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::to_value(value)?)
}

fn active_checkpoint_json(state: &ConversationState) -> anyhow::Result<serde_json::Value> {
    let checkpoint = state
        .checkpoint
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("state has no active checkpoint"))?;
    snapshot_json(checkpoint.checkpoint())
}

fn restore_fixture(
    live: ConversationState,
    fresh_prompt: &[(Role, String)],
    seed_prompt: &[(Role, String)],
    boundary: usize,
    checkpoint: &CompactionData,
    current_user_raw: usize,
) -> anyhow::Result<Fixture> {
    let fresh_prompt_len = fresh_prompt.len();
    let mut session = Session::new(Uuid::from_u128(258), PathBuf::from("/workspace"));
    for (role, content) in seed_prompt {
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
    for index in fresh_prompt_len..boundary {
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
    for index in boundary..history.len() {
        session.records.push(SessionRecord::from(
            StreamRecord::from_conversation_item_with_replay(
                &history[index],
                provenance[index].replay,
            ),
        ));
    }
    let seed = session.context_seed();
    let expected_boundary = seed_prompt.len() + boundary.saturating_sub(fresh_prompt_len);
    anyhow::ensure!(
        seed.boundary == Some(expected_boundary),
        "seed boundary {:?}, expected {expected_boundary}",
        seed.boundary
    );
    anyhow::ensure!(
        seed.checkpoint.is_some(),
        "checkpoint was not restored from session seed"
    );
    let mut restored = ConversationState::new(fresh_prompt);
    restored.with_restored_context(seed)?;
    let expected_checkpoint = snapshot_json(checkpoint)?;
    anyhow::ensure!(
        active_checkpoint_json(&live)? == expected_checkpoint,
        "live checkpoint changed"
    );
    anyhow::ensure!(
        active_checkpoint_json(&restored)? == expected_checkpoint,
        "restored checkpoint differs"
    );
    anyhow::ensure!(
        live.leading_prompt_messages().as_slice() == fresh_prompt,
        "live prompt differs from the fresh prompt"
    );
    anyhow::ensure!(
        restored.leading_prompt_messages().as_slice() == fresh_prompt,
        "restored prompt differs from the fresh prompt"
    );
    Ok(Fixture {
        live,
        restored,
        fresh_prompt_len,
        current_user_raw,
    })
}

fn replay_for(index: usize) -> Option<ReplaySafety> {
    match index % 3 {
        0 => Some(ReplaySafety::Safe),
        1 => Some(ReplaySafety::Never),
        _ => None,
    }
}

fn shape_fixture(shape: RestoreShape) -> anyhow::Result<Fixture> {
    let fresh_prompt = prompt("fresh", shape.fresh_developers);
    let seed_prompt = prompt("seed", shape.seed_developers);
    let mut live = ConversationState::new(&fresh_prompt);
    let mut retained = Vec::new();
    for index in 0..shape.retained_exchanges {
        let call_id = format!("retained-{index}");
        let tool_name = if index.is_multiple_of(2) {
            "Bash"
        } else {
            "mcp__demo__run"
        };
        let output = if index == 0 {
            large_output("retained")
        } else {
            format!("retained short {index}")
        };
        let skill_read = (index == 0).then(demo_skill);
        let (call_index, output_index) = push_tool_exchange(
            &mut live,
            &call_id,
            tool_name,
            output,
            replay_for(index),
            Vec::new(),
            skill_read.clone(),
        );
        retained.push(retained_from(&live, call_index));
        let mut output_record = retained_from(&live, output_index);
        if let Some(skill) = skill_read {
            output_record.pin = Some(PinReason::SkillInstructions {
                name: skill.name,
                path: skill.path,
            });
        }
        retained.push(output_record);
    }
    let developer_index = live.history().len();
    let appended =
        live.append_developer_context(vec!["retained developer".to_string()], Some(TASK_ID));
    anyhow::ensure!(
        appended.len() == 1,
        "developer context did not append one message"
    );
    let mut developer = retained_from(&live, developer_index);
    developer.pin = Some(PinReason::DeveloperContext);
    retained.push(developer);
    let user_index = live.history().len();
    live.push_user_message(
        "retained current user".to_string(),
        Some("task-other"),
        Vec::new(),
    );
    let mut user = retained_from(&live, user_index);
    user.pin = Some(PinReason::UserInput);
    user.source_task = Some(TASK_ID.to_string());
    retained.push(user);
    let boundary = live.history().len();
    let checkpoint = build_checkpoint(retained);
    live.activate_checkpoint(checkpoint.clone())?;
    for index in 0..shape.raw_exchanges {
        let call_id = format!("raw-{index}");
        let tool_name = if index.is_multiple_of(2) {
            "Bash"
        } else {
            "tb__demo"
        };
        let output = if index == 0 {
            large_output("raw")
        } else {
            format!("raw short {index}")
        };
        push_tool_exchange(
            &mut live,
            &call_id,
            tool_name,
            output,
            replay_for(index),
            Vec::new(),
            None,
        );
    }
    restore_fixture(
        live,
        &fresh_prompt,
        &seed_prompt,
        boundary,
        &checkpoint,
        user_index,
    )
}

fn restore_shape() -> impl Strategy<Value = RestoreShape> {
    (0usize..=2, 0usize..=2, 1usize..=3, 1usize..=3).prop_map(
        |(seed_developers, fresh_developers, retained_exchanges, raw_exchanges)| RestoreShape {
            seed_developers,
            fresh_developers,
            retained_exchanges,
            raw_exchanges,
        },
    )
}

fn summary_lookup() -> HistoricalSummaryLookup {
    HistoricalSummaryLookup::new(SESSION_ID, PathBuf::from("/sessions/session-258.jsonl"))
}

fn preparation_sources(
    fixture: &Fixture,
    project_tool_outputs: bool,
    lookup: Option<&HistoricalSummaryLookup>,
) -> anyhow::Result<(PreparationSource, PreparationSource)> {
    let live = fixture.live.preparation_source(
        fixture.current_user_raw,
        fixture.current_user_raw,
        TASK_ID,
        project_tool_outputs,
        lookup,
    )?;
    let restored = fixture.restored.preparation_source(
        fixture.current_user_raw,
        fixture.current_user_raw,
        TASK_ID,
        project_tool_outputs,
        lookup,
    )?;
    Ok((live, restored))
}

fn normalized_request(items: &[ConversationItem], prompt_len: usize) -> Vec<ConversationItem> {
    let mut normalized = items.to_vec();
    for item in normalized.iter_mut().take(prompt_len) {
        if let ConversationItem::Message { timestamp, .. } = item {
            *timestamp = None;
        }
    }
    normalized
}

fn record_image_count(record: &RetainedRecord) -> usize {
    match &record.record {
        RetainedConversationRecord::Message(data) => data.images.len(),
        RetainedConversationRecord::FunctionCallOutput(data) => data.images.len(),
        RetainedConversationRecord::Reasoning(_) | RetainedConversationRecord::FunctionCall(_) => 0,
    }
}

fn expected_image_consumption(
    source_ref: SourceRef,
    record: &RetainedRecord,
) -> (ImageConsumption, ImageConsumption) {
    match source_ref {
        SourceRef::Prompt | SourceRef::Summary => {
            (ImageConsumption::Consumed, ImageConsumption::Consumed)
        },
        SourceRef::Retained(_) => {
            let expected =
                if record.unconsumed_images || record.pin == Some(PinReason::UnconsumedImage) {
                    ImageConsumption::Unconsumed
                } else {
                    ImageConsumption::Consumed
                };
            (expected, expected)
        },
        SourceRef::Raw(_) if record_image_count(record) > 0 => {
            (ImageConsumption::Unconsumed, ImageConsumption::Unknown)
        },
        SourceRef::Raw(_) => (ImageConsumption::Consumed, ImageConsumption::Consumed),
    }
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

fn assert_checkpoint_parity(fixture: &Fixture) -> anyhow::Result<()> {
    assert_eq!(
        active_checkpoint_json(&fixture.live)?,
        active_checkpoint_json(&fixture.restored)?
    );
    Ok(())
}

fn assert_raw_restore_parity(fixture: &Fixture) -> anyhow::Result<()> {
    let prompt_len = fixture.fresh_prompt_len;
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
    assert_checkpoint_parity(fixture)
}

fn assert_request_context_parity(
    fixture: &Fixture,
    source_refs: &[SourceRef],
    lookup: &HistoricalSummaryLookup,
) {
    let prompt_len = fixture.fresh_prompt_len;
    for lookup_option in [None, Some(lookup)] {
        for project_tool_outputs in [false, true] {
            let live_context = fixture
                .live
                .request_context(project_tool_outputs, lookup_option);
            let restored_context = fixture
                .restored
                .request_context(project_tool_outputs, lookup_option);
            assert_eq!(live_context.len(), source_refs.len());
            assert_eq!(restored_context.len(), source_refs.len());
            assert_eq!(
                normalized_request(&live_context, prompt_len),
                normalized_request(&restored_context, prompt_len)
            );
        }
    }
}

fn assert_preparation_record_parity(
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
    source_refs: &[SourceRef],
) -> anyhow::Result<()> {
    for (index, (source_ref, live_record)) in
        source_refs.iter().zip(&live_source.records).enumerate()
    {
        let restored_record = &restored_source.records[index];
        if matches!(source_ref, SourceRef::Raw(_)) {
            assert_eq!(
                snapshot_json(&live_record.record)?,
                snapshot_json(&restored_record.record)?
            );
        } else if !matches!(source_ref, SourceRef::Prompt) {
            assert_eq!(snapshot_json(live_record)?, snapshot_json(restored_record)?);
        }
        assert_eq!(
            (
                live_source.image_consumption[index],
                restored_source.image_consumption[index],
            ),
            expected_image_consumption(*source_ref, live_record)
        );
    }
    Ok(())
}

fn assert_projection_sources(
    fixture: &Fixture,
    source_refs: &[SourceRef],
    live_source: &PreparationSource,
    lookup: &HistoricalSummaryLookup,
) {
    let base_context = fixture.live.request_context(false, Some(lookup));
    let projected_context = fixture.live.request_context(true, Some(lookup));
    let mut retained_projections = 0usize;
    let mut raw_projections = 0usize;
    for (index, (source_ref, projection)) in
        source_refs.iter().zip(&live_source.projections).enumerate()
    {
        if projection.is_some() {
            assert_ne!(base_context.get(index), projected_context.get(index));
            match source_ref {
                SourceRef::Retained(_) => retained_projections += 1,
                SourceRef::Raw(_) => raw_projections += 1,
                SourceRef::Prompt | SourceRef::Summary => {},
            }
        }
    }
    assert!(retained_projections > 0, "no retained projection");
    assert!(raw_projections > 0, "no raw projection");
}

fn assert_preparation_parity(
    fixture: &Fixture,
    source_refs: &[SourceRef],
    lookup: &HistoricalSummaryLookup,
    require_projection_sources: bool,
) -> anyhow::Result<()> {
    let prompt_len = fixture.fresh_prompt_len;
    for project_tool_outputs in [false, true] {
        let (live_source, restored_source) =
            preparation_sources(fixture, project_tool_outputs, Some(lookup))?;
        assert_eq!(live_source.prompt_prefix_len, prompt_len);
        assert_eq!(restored_source.prompt_prefix_len, prompt_len);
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
        assert_eq!(live_source.projections, restored_source.projections);
        assert_eq!(live_source.records.len(), source_refs.len());
        assert_eq!(live_source.image_consumption.len(), source_refs.len());
        assert_preparation_record_parity(&live_source, &restored_source, source_refs)?;
        if project_tool_outputs && require_projection_sources {
            assert_projection_sources(fixture, source_refs, &live_source, lookup);
        }
    }
    Ok(())
}

fn assert_restore_parity(
    fixture: &Fixture,
    require_projection_sources: bool,
) -> anyhow::Result<()> {
    assert_raw_restore_parity(fixture)?;
    let source_refs = fixture.live.request_source_refs();
    assert_eq!(source_refs, fixture.restored.request_source_refs());
    let lookup = summary_lookup();
    assert_request_context_parity(fixture, &source_refs, &lookup);
    assert_preparation_parity(fixture, &source_refs, &lookup, require_projection_sources)?;
    let entries = entry_snapshot(&fixture.live);
    assert_eq!(entries, entry_snapshot(&fixture.restored));
    if require_projection_sources {
        anyhow::ensure!(!entries.is_empty(), "projection entries missing");
    }
    Ok(())
}

fn check_shape_restore(shape: RestoreShape) -> anyhow::Result<()> {
    let fixture = shape_fixture(shape)?;
    assert_restore_parity(&fixture, true)?;
    let lookup = summary_lookup();
    let (live_source, _) = preparation_sources(&fixture, true, Some(&lookup))?;
    assert!(
        live_source
            .invocation_pins
            .iter()
            .any(|pin| pin.kind == InvocationPinKind::DeveloperContext)
    );
    Ok(())
}

fn preparation_index_of_call_output(fixture: &Fixture, call_id: &str) -> anyhow::Result<usize> {
    let raw_index = fixture
        .live
        .history()
        .iter()
        .position(|item| {
            matches!(
                item,
                ConversationItem::FunctionCallOutput { call_id: found, .. } if found == call_id
            )
        })
        .ok_or_else(|| anyhow::anyhow!("missing call output {call_id}"))?;
    fixture
        .live
        .request_source_refs()
        .iter()
        .position(|source_ref| *source_ref == SourceRef::Raw(raw_index))
        .ok_or_else(|| anyhow::anyhow!("call output {call_id} is not in the preparation source"))
}

fn image_fixture() -> anyhow::Result<Fixture> {
    let fresh_prompt = prompt("fresh", 1);
    let seed_prompt = prompt("seed", 0);
    let mut live = ConversationState::new(&fresh_prompt);
    let retained_user_raw = live.history().len();
    live.push_user_message(
        "retained image".to_string(),
        Some("task-other"),
        vec![image("aW1hZ2U=")],
    );
    let mut retained_user = retained_from(&live, retained_user_raw);
    retained_user.pin = Some(PinReason::UserInput);
    retained_user.unconsumed_images = true;
    retained_user.source_task = Some(TASK_ID.to_string());

    let (retained_call_raw, retained_output_raw) = push_tool_exchange(
        &mut live,
        "retained-image",
        "ReadImage",
        "short image".to_string(),
        None,
        vec![image("aW1hZ2Uy")],
        None,
    );
    let retained_call = retained_from(&live, retained_call_raw);
    let mut retained_output = retained_from(&live, retained_output_raw);
    retained_output.pin = Some(PinReason::UnconsumedImage);
    let boundary = live.history().len();
    let checkpoint = build_checkpoint(vec![retained_user, retained_call, retained_output]);
    live.activate_checkpoint(checkpoint.clone())?;

    let raw_user_index = live.history().len();
    live.push_user_message(
        "raw current image".to_string(),
        Some(TASK_ID),
        vec![image("aW1hZ2Uz")],
    );
    push_tool_exchange(
        &mut live,
        "raw-image",
        "Bash",
        large_output("raw image"),
        Some(ReplaySafety::Never),
        vec![image("aW1hZ2U0")],
        None,
    );
    restore_fixture(
        live,
        &fresh_prompt,
        &seed_prompt,
        boundary,
        &checkpoint,
        raw_user_index,
    )
}

fn assert_retained_image_pins(
    live_source: &PreparationSource,
    retained_user_index: usize,
    retained_output_index: usize,
) {
    assert_eq!(
        live_source.records[retained_user_index].pin,
        Some(PinReason::UserInput)
    );
    assert!(live_source.records[retained_user_index].unconsumed_images);
    assert_eq!(
        live_source.records[retained_output_index].pin,
        Some(PinReason::UnconsumedImage)
    );
    assert!(!live_source.records[retained_output_index].unconsumed_images);
}

fn assert_raw_image_output_not_projected(
    fixture: &Fixture,
    live_source: &PreparationSource,
    restored_source: &PreparationSource,
    lookup: &HistoricalSummaryLookup,
    raw_output_index: usize,
) -> anyhow::Result<()> {
    assert!(live_source.projections[raw_output_index].is_none());
    assert!(restored_source.projections[raw_output_index].is_none());
    let entries = entry_snapshot(&fixture.live);
    assert_eq!(entries, entry_snapshot(&fixture.restored));
    assert!(!entries.iter().any(|entry| entry.2 == "raw-image"));
    let RetainedConversationRecord::FunctionCallOutput(raw_output) =
        &live_source.records[raw_output_index].record
    else {
        anyhow::bail!("raw image output missing from preparation source");
    };
    assert_eq!(raw_output.images.len(), 1);
    let live_full = fixture.live.request_context(true, Some(lookup));
    let restored_full = fixture.restored.request_context(true, Some(lookup));
    assert_eq!(
        live_full.get(raw_output_index),
        restored_full.get(raw_output_index)
    );
    match live_full.get(raw_output_index) {
        Some(ConversationItem::FunctionCallOutput { output, .. }) => {
            assert_eq!(output.as_ref(), raw_output.output.as_str());
            Ok(())
        },
        other => anyhow::bail!("raw image output projected to unexpected item {other:?}"),
    }
}

fn image_source_indices(source_refs: &[SourceRef], live_source: &PreparationSource) -> Vec<usize> {
    let indices: Vec<usize> = source_refs
        .iter()
        .zip(&live_source.records)
        .enumerate()
        .filter_map(|(index, (source_ref, record))| {
            (record_image_count(record) > 0
                && !matches!(source_ref, SourceRef::Prompt | SourceRef::Summary))
            .then_some(index)
        })
        .collect();
    assert_eq!(indices.len(), 4);
    assert!(
        indices
            .iter()
            .any(|index| matches!(source_refs[*index], SourceRef::Retained(_)))
    );
    assert!(
        indices
            .iter()
            .any(|index| matches!(source_refs[*index], SourceRef::Raw(_)))
    );
    indices
}

fn mark_images_and_check(
    fixture: &mut Fixture,
    source_refs: &[SourceRef],
    image_indices: &[usize],
    lookup: &HistoricalSummaryLookup,
    retained_user_index: usize,
    retained_output_index: usize,
) -> anyhow::Result<()> {
    let image_refs: Vec<SourceRef> = image_indices
        .iter()
        .map(|index| source_refs[*index])
        .collect();
    fixture.live.mark_images_consumed(&image_refs);
    fixture.restored.mark_images_consumed(&image_refs);
    assert_checkpoint_parity(fixture)?;
    let (live_marked, restored_marked) = preparation_sources(fixture, true, Some(lookup))?;
    for index in image_indices {
        assert_eq!(
            live_marked.image_consumption[*index],
            ImageConsumption::Consumed
        );
        assert_eq!(
            restored_marked.image_consumption[*index],
            ImageConsumption::Consumed
        );
    }
    for records in [&live_marked.records, &restored_marked.records] {
        assert_eq!(records[retained_user_index].pin, Some(PinReason::UserInput));
        assert!(!records[retained_user_index].unconsumed_images);
        assert_eq!(records[retained_output_index].pin, None);
        assert!(!records[retained_output_index].unconsumed_images);
    }
    Ok(())
}

fn drop_images_and_check(
    fixture: &mut Fixture,
    lookup: &HistoricalSummaryLookup,
    retained_user_index: usize,
    retained_output_index: usize,
) -> anyhow::Result<()> {
    let live_dropped = fixture.live.drop_images();
    let restored_dropped = fixture.restored.drop_images();
    assert_eq!(live_dropped, restored_dropped);
    assert!(live_dropped > 0);
    assert_eq!(fixture.live.drop_images(), 0);
    assert_eq!(fixture.restored.drop_images(), 0);
    for item in fixture
        .live
        .history()
        .iter()
        .chain(fixture.restored.history())
    {
        assert_eq!(item.image_count(), 0);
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
    assert_restore_parity(fixture, false)?;
    let (live_after, restored_after) = preparation_sources(fixture, true, Some(lookup))?;
    for records in [&live_after.records, &restored_after.records] {
        assert!(records.iter().all(|record| record_image_count(record) == 0));
        assert!(!records[retained_user_index].unconsumed_images);
        assert_eq!(records[retained_user_index].pin, Some(PinReason::UserInput));
        assert_eq!(records[retained_output_index].pin, None);
    }
    Ok(())
}

#[test]
fn restored_image_state_is_conservative_and_reconcilable() -> anyhow::Result<()> {
    let mut fixture = image_fixture()?;
    assert_restore_parity(&fixture, false)?;
    let lookup = summary_lookup();
    let (live_source, restored_source) = preparation_sources(&fixture, true, Some(&lookup))?;
    let source_refs = fixture.live.request_source_refs();
    let prompt_len = fixture.fresh_prompt_len;
    let retained_user_index = prompt_len + 1;
    let retained_output_index = prompt_len + 3;
    assert_retained_image_pins(&live_source, retained_user_index, retained_output_index);
    let raw_output_index = preparation_index_of_call_output(&fixture, "raw-image")?;
    assert_raw_image_output_not_projected(
        &fixture,
        &live_source,
        &restored_source,
        &lookup,
        raw_output_index,
    )?;
    let image_indices = image_source_indices(&source_refs, &live_source);
    mark_images_and_check(
        &mut fixture,
        &source_refs,
        &image_indices,
        &lookup,
        retained_user_index,
        retained_output_index,
    )?;
    drop_images_and_check(
        &mut fixture,
        &lookup,
        retained_user_index,
        retained_output_index,
    )?;
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(PROPTEST_SEED),
        ..ProptestConfig::default()
    })]

    #[test]
    fn checkpoint_restore_matches_live_context_for_boundary_shapes(shape in restore_shape()) {
        check_shape_restore(shape)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }
}
