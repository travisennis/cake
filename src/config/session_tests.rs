use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::{RngSeed, TestCaseError};
use uuid::Uuid;

use crate::config::session::CURRENT_FORMAT_VERSION;
use crate::config::{DataDir, Session};
use crate::types::session::{
    FunctionCallData, FunctionCallOutputData, MessageData, TaskCompleteData, TaskStartData,
};
use crate::types::{GitState, ReplaySafety, Role, SessionRecord, TaskOutcome, Timestamp, Usage};

#[derive(Debug, Clone)]
struct TranscriptPlan {
    tasks: Vec<TaskPlan>,
}

#[derive(Debug, Clone)]
struct TaskPlan {
    prompt: String,
    outputs: Vec<String>,
    final_message: Option<String>,
    completed: bool,
    interrupted: bool,
}

struct SessionFixture {
    _temp: tempfile::TempDir,
    id: Uuid,
    working_dir: PathBuf,
    path: PathBuf,
}

impl SessionFixture {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let working_dir = temp.path().join("workspace");
        fs::create_dir(&working_dir)?;
        let data_dir = DataDir::for_test(temp.path())?;
        let id = Uuid::from_u128(258);
        let path = data_dir.session_path(id);
        Ok(Self {
            _temp: temp,
            id,
            working_dir,
            path,
        })
    }

    fn transcript_for(
        &self,
        plan: &TranscriptPlan,
    ) -> anyhow::Result<(Vec<SessionRecord>, Vec<u8>, Vec<usize>)> {
        let records = build_transcript(plan, self.id, &self.working_dir)?;
        let Some((meta, body)) = records.split_first() else {
            anyhow::bail!("a transcript requires a session_meta header");
        };
        let mut file = Session::create_on_disk(&self.path, meta)?;
        Session::append_records(&mut file, body)?;
        drop(file);
        let bytes = fs::read(&self.path)?;
        let encoded = encode_records(&records)?;
        anyhow::ensure!(
            bytes == encoded,
            "written transcript did not match the encoded records"
        );
        let boundaries = line_boundaries(&bytes);
        anyhow::ensure!(
            boundaries.len() == records.len(),
            "expected {} newline-terminated records, found {}",
            records.len(),
            boundaries.len()
        );
        Ok((records, bytes, boundaries))
    }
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
        0..=12,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn transcript_plan() -> impl Strategy<Value = TranscriptPlan> {
    let task = (
        text_strategy(),
        prop::collection::vec(text_strategy(), 0..=2),
        prop::option::of(text_strategy()),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(prompt, outputs, final_message, completed, interrupted)| TaskPlan {
                prompt,
                outputs,
                final_message,
                completed,
                interrupted,
            },
        );
    prop::collection::vec(task, 0..=2).prop_map(|tasks| TranscriptPlan { tasks })
}

fn completed_transcript_plan() -> impl Strategy<Value = TranscriptPlan> {
    let task = (
        text_strategy(),
        prop::collection::vec(text_strategy(), 1..=2),
        text_strategy(),
    )
        .prop_map(|(prompt, outputs, final_message)| TaskPlan {
            prompt,
            outputs,
            final_message: Some(final_message),
            completed: true,
            interrupted: false,
        });
    prop::collection::vec(task, 1..=2).prop_map(|tasks| TranscriptPlan { tasks })
}

fn session_meta(session_id: Uuid, working_dir: &Path) -> SessionRecord {
    SessionRecord::SessionMeta {
        format_version: CURRENT_FORMAT_VERSION,
        session_id: session_id.to_string(),
        timestamp: Timestamp::UNIX_EPOCH,
        working_directory: working_dir.to_path_buf(),
        model: None,
        model_config: None,
        provider_identity: None,
        tools: vec!["Read".to_string()],
        cake_version: Some("test".to_string()),
        build_commit: None,
        build_dirty: None,
        system_prompt: None,
        run_config: None,
        context_identity: None,
        parent_session_id: None,
        parent_task_id: None,
        parent_tool_call_id: None,
        subagent: None,
        depth: Some(0),
        git: GitState::default(),
    }
}

fn build_transcript(
    plan: &TranscriptPlan,
    session_id: Uuid,
    working_dir: &Path,
) -> anyhow::Result<Vec<SessionRecord>> {
    let session_id_string = session_id.to_string();
    let mut records = vec![session_meta(session_id, working_dir)];
    let mut call_index = 0usize;
    for (task_index, task) in plan.tasks.iter().enumerate() {
        let task_id = format!("task-{task_index}");
        records.push(SessionRecord::TaskStart(TaskStartData {
            session_id: session_id_string.clone(),
            task_id: task_id.clone(),
            prompt_id: None,
            timestamp: Timestamp::UNIX_EPOCH,
            model: None,
            model_config: None,
            prompt_prefix: None,
        }));
        records.push(SessionRecord::Message(MessageData {
            role: Role::User,
            content: format!("{}é", task.prompt),
            id: None,
            status: None,
            timestamp: Some(Timestamp::UNIX_EPOCH),
            images: Vec::new(),
            undelivered: false,
            origin: None,
        }));
        for output in &task.outputs {
            let call_id = format!("call-{call_index}");
            records.push(SessionRecord::FunctionCall(FunctionCallData {
                id: format!("item-{call_index}"),
                call_id: call_id.clone(),
                name: "Read".to_string(),
                arguments: "{\"path\":\"README.md\"}".to_string(),
                arguments_parse_error: None,
                replay: Some(ReplaySafety::Never),
                timestamp: Some(Timestamp::UNIX_EPOCH),
                session_id: None,
            }));
            records.push(SessionRecord::FunctionCallOutput(FunctionCallOutputData {
                call_id,
                output: format!("{output}漢"),
                content_id: None,
                replay: Some(ReplaySafety::Never),
                timestamp: Some(Timestamp::UNIX_EPOCH),
                images: Vec::new(),
                session_id: None,
            }));
            call_index += 1;
        }
        if let Some(final_message) = &task.final_message {
            records.push(SessionRecord::Message(MessageData {
                role: Role::Assistant,
                content: format!("{final_message}🙂"),
                id: None,
                status: None,
                timestamp: Some(Timestamp::UNIX_EPOCH),
                images: Vec::new(),
                undelivered: false,
                origin: None,
            }));
        }
        if task.completed {
            let outcome = if task.interrupted {
                TaskOutcome::Interrupted
            } else {
                let result = task
                    .final_message
                    .as_ref()
                    .map_or_else(|| format!("{}漢", task.prompt), |text| format!("{text}漢"));
                TaskOutcome::Success {
                    result: Some(result),
                }
            };
            records.push(SessionRecord::TaskComplete(TaskCompleteData {
                outcome,
                duration_ms: 13,
                turn_count: 1,
                tool_call_count: Some(u32::try_from(task.outputs.len())?),
                session_id: session_id_string.clone(),
                task_id,
                usage: Usage::default(),
                permission_denials: None,
            }));
        }
    }
    Ok(records)
}

fn sentinel_message() -> SessionRecord {
    SessionRecord::Message(MessageData {
        role: Role::Assistant,
        content: "appended after repair".to_string(),
        id: None,
        status: None,
        timestamp: Some(Timestamp::UNIX_EPOCH),
        images: Vec::new(),
        undelivered: false,
        origin: None,
    })
}

fn encode_records(records: &[SessionRecord]) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Session::append_records(&mut bytes, records)?;
    Ok(bytes)
}

fn line_boundaries(bytes: &[u8]) -> Vec<usize> {
    bytes
        .iter()
        .enumerate()
        .filter_map(|(index, byte)| (*byte == b'\n').then_some(index + 1))
        .collect()
}

fn assert_loaded_records(
    loaded: &Session,
    fixture: &SessionFixture,
    expected: &[SessionRecord],
    context: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        loaded.id == fixture.id,
        "{context}: loaded session id {}, expected {}",
        loaded.id,
        fixture.id
    );
    anyhow::ensure!(
        loaded.working_dir == fixture.working_dir,
        "{context}: loaded working directory {}, expected {}",
        loaded.working_dir.display(),
        fixture.working_dir.display()
    );
    anyhow::ensure!(
        loaded.records.len() == expected.len(),
        "{context}: loaded {} record(s), expected {}",
        loaded.records.len(),
        expected.len()
    );
    let loaded_bytes = encode_records(&loaded.records)?;
    let expected_bytes = encode_records(expected)?;
    anyhow::ensure!(
        loaded_bytes == expected_bytes,
        "{context}: loaded records differ from the expected prefix"
    );
    Ok(())
}

fn check_every_record_prefix(plan: &TranscriptPlan) -> anyhow::Result<()> {
    let fixture = SessionFixture::new()?;
    let (records, bytes, boundaries) = fixture.transcript_for(plan)?;
    for (index, boundary) in boundaries.iter().enumerate() {
        fs::write(&fixture.path, &bytes[..*boundary])?;
        let loaded = Session::load(&fixture.path)
            .with_context(|| format!("failed to load valid prefix of {} record(s)", index + 1))?;
        assert_loaded_records(
            &loaded,
            &fixture,
            &records[..=index],
            &format!("prefix of {} record(s)", index + 1),
        )?;
    }
    Ok(())
}

fn cut_offset(line: &[u8], choice: u8) -> anyhow::Result<usize> {
    let len = line.len();
    anyhow::ensure!(len > 2, "target record is too short to tear");
    let offset = match choice {
        0 => 1,
        1 => len / 2,
        2 => len - 1,
        3 => multibyte_inner_offset(line)?,
        _ => anyhow::bail!("invalid cut choice {choice}"),
    };
    anyhow::ensure!(
        offset > 0 && offset < len,
        "cut offset {offset} is outside a record of {len} bytes"
    );
    Ok(offset)
}

fn multibyte_inner_offset(line: &[u8]) -> anyhow::Result<usize> {
    let text = std::str::from_utf8(line)?;
    text.char_indices()
        .find_map(|(index, character)| (character.len_utf8() > 1).then_some(index + 1))
        .ok_or_else(|| anyhow::anyhow!("target record contains no multibyte character"))
}

fn assert_target_absent(loaded: &Session, target: &SessionRecord) -> anyhow::Result<()> {
    match target {
        SessionRecord::FunctionCallOutput(output) => {
            let invented = loaded.records.iter().any(|record| {
                matches!(
                    record,
                    SessionRecord::FunctionCallOutput(found) if found.call_id == output.call_id
                )
            });
            anyhow::ensure!(
                !invented,
                "torn tail invented an output for call {}",
                output.call_id
            );
        },
        SessionRecord::TaskComplete(complete) => {
            let invented = loaded.records.iter().any(|record| {
                matches!(
                    record,
                    SessionRecord::TaskComplete(found) if found.task_id == complete.task_id
                )
            });
            anyhow::ensure!(
                !invented,
                "torn tail invented a completion for task {}",
                complete.task_id
            );
        },
        _ => anyhow::bail!("torn-tail target was not a completed call or task"),
    }
    Ok(())
}

fn check_torn_tail(
    plan: &TranscriptPlan,
    target_completion: bool,
    target_choice: Index,
    cut_choice: u8,
) -> anyhow::Result<()> {
    let fixture = SessionFixture::new()?;
    let (records, bytes, boundaries) = fixture.transcript_for(plan)?;
    let candidates = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            let matches = if target_completion {
                matches!(record, SessionRecord::TaskComplete(_))
            } else {
                matches!(record, SessionRecord::FunctionCallOutput(_))
            };
            matches.then_some(index)
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(!candidates.is_empty(), "no torn-tail target records");
    let target_index = target_choice.get(&candidates).to_owned();
    let line_start = if target_index == 0 {
        0
    } else {
        boundaries[target_index - 1]
    };
    let line_end = boundaries[target_index]
        .checked_sub(1)
        .ok_or_else(|| anyhow::anyhow!("record boundary has no newline"))?;
    let target_line = &bytes[line_start..line_end];
    let cut = cut_offset(target_line, cut_choice)?;
    let mut torn = bytes[..line_start].to_vec();
    torn.extend_from_slice(&target_line[..cut]);
    fs::write(&fixture.path, &torn)?;
    let expected = &records[..target_index];
    let loaded = Session::load(&fixture.path).with_context(|| {
        format!("failed to load torn tail at byte {cut} of record {target_index}")
    })?;
    assert_loaded_records(&loaded, &fixture, expected, "torn-tail recovery")?;
    assert_target_absent(&loaded, &records[target_index])?;

    let sentinel = sentinel_message();
    {
        let mut file = Session::open_for_append(&fixture.path)?;
        Session::append_record(&mut file, &sentinel)?;
    }
    let mut repaired_expected = expected.to_vec();
    repaired_expected.push(sentinel);
    let repaired_bytes = fs::read(&fixture.path)?;
    anyhow::ensure!(
        repaired_bytes == encode_records(&repaired_expected)?,
        "append repair did not discard the torn tail before appending"
    );
    let loaded = Session::load(&fixture.path)?;
    assert_loaded_records(
        &loaded,
        &fixture,
        &repaired_expected,
        "append after torn tail",
    )?;
    Ok(())
}

const PROPTEST_SEED: u64 = 0x0258_0003;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(PROPTEST_SEED),
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_record_boundary_prefix_loads_exactly(plan in transcript_plan()) {
        check_every_record_prefix(&plan)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }

    #[test]
    fn torn_tail_recovers_only_complete_prefix(
        plan in completed_transcript_plan(),
        target_completion in any::<bool>(),
        target_choice in any::<Index>(),
        cut_choice in 0u8..4,
    ) {
        check_torn_tail(&plan, target_completion, target_choice, cut_choice)
            .map_err(|error| TestCaseError::fail(error.to_string()))?;
    }
}

#[test]
fn complete_unterminated_final_record_is_kept_and_repaired() -> anyhow::Result<()> {
    let fixture = SessionFixture::new()?;
    let plan = TranscriptPlan {
        tasks: vec![TaskPlan {
            prompt: "prompt".to_string(),
            outputs: vec!["output".to_string()],
            final_message: Some("done".to_string()),
            completed: true,
            interrupted: false,
        }],
    };
    let (records, bytes, _) = fixture.transcript_for(&plan)?;
    let unterminated_len = bytes
        .len()
        .checked_sub(1)
        .ok_or_else(|| anyhow::anyhow!("transcript is empty"))?;
    fs::write(&fixture.path, &bytes[..unterminated_len])?;
    let loaded = Session::load(&fixture.path)?;
    assert_loaded_records(&loaded, &fixture, &records, "complete unterminated tail")?;

    let sentinel = sentinel_message();
    {
        let mut file = Session::open_for_append(&fixture.path)?;
        Session::append_record(&mut file, &sentinel)?;
    }
    let mut expected = records;
    expected.push(sentinel);
    let repaired = fs::read(&fixture.path)?;
    anyhow::ensure!(
        repaired == encode_records(&expected)?,
        "append repair did not preserve the complete final record"
    );
    let loaded = Session::load(&fixture.path)?;
    assert_loaded_records(
        &loaded,
        &fixture,
        &expected,
        "append after complete unterminated tail",
    )?;
    Ok(())
}
