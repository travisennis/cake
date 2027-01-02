use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::clients::subagent::{
    AgentBlueprint, AgentBlueprintParts, CANCEL_FORCE_TIMEOUT, CompletionNotification,
    PromptEnvironment, ResolvedCompaction, RunMeta, SharedHookConfig, SpawnScope, SubagentRuntime,
    SubagentSessionAction, execute_session_tool,
};
use crate::clients::tools::{SUBAGENT_SESSION_NAME, SandboxPolicy, ToolContext};
use crate::config::model::ApiType;
use crate::config::settings::{
    CompactionPolicy, ResolvedImagePolicy, ResolvedLimits, SkillSettings,
};
use crate::config::skills::SkillCatalog;
use crate::config::subagents::ResolvedSubagentsSettings;
use crate::config::{DataDir, ModelConfig, ResolvedModelConfig};
use crate::types::compaction::MessageOrigin;
use crate::types::session::{
    FunctionCallData, FunctionCallOutputData, MessageData, SubagentFinishData, SubagentStartData,
    TaskCompleteSubtype,
};
use crate::types::{Role, SessionRecord, TaskOutcome, Timestamp};

fn test_runtime(data_dir: DataDir, root: &Path) -> Arc<SubagentRuntime> {
    let blueprint = AgentBlueprint::new(AgentBlueprintParts {
        resolved: ResolvedModelConfig {
            model_config: ModelConfig {
                model: "test/model".to_string(),
                api_type: ApiType::ChatCompletions,
                stream: true,
                base_url: "http://offline.invalid".to_string(),
                api_key_env: "CAKE_TEST_UNUSED_KEY".to_string(),
                provider: None,
                provider_headers: None,
                temperature: None,
                top_p: None,
                top_k: None,
                max_output_tokens: None,
                context_window: None,
                reasoning_effort: None,
                reasoning_summary: None,
                reasoning_max_tokens: None,
                providers: Vec::new(),
                supports_images: false,
            },
            api_key: String::new(),
            proxy: None,
        },
        model_config_name: "test".to_string(),
        prompt: PromptEnvironment {
            working_dir: root.to_path_buf(),
            config_dir: root.join("config"),
            cli_system_prompt: None,
            settings_system_prompt: None,
            agents_files: Vec::new(),
            skill_catalog: SkillCatalog {
                skills: Vec::new(),
                diagnostics: Vec::new(),
            },
            skill_settings: SkillSettings::default(),
            include_runtime_context: false,
            include_project_prompt: false,
        },
        tool_context: Arc::new(ToolContext::new(
            root.to_path_buf(),
            &[],
            &[],
            &[],
            SandboxPolicy::ReadOnly,
        )),
        limits: ResolvedLimits::default(),
        image_policy: ResolvedImagePolicy::default(),
        compaction: ResolvedCompaction {
            policy: CompactionPolicy::default(),
            summarizer: None,
            summary_instructions: None,
        },
        toolbox_tools: Vec::new(),
        mcp_servers: Vec::new(),
        mcp_runtime: None,
        tools_enabled: None,
        hooks: SharedHookConfig {
            project_sources: Vec::new(),
            output_limit: None,
            enabled: false,
        },
        data_dir,
        persists_session: false,
        subagents: ResolvedSubagentsSettings::default(),
        model_definitions: HashMap::new(),
        proxy: None,
    });
    SubagentRuntime::new(Arc::new(blueprint))
}

fn root_scope(
    runtime: &Arc<SubagentRuntime>,
    parent_session_id: Uuid,
    parent_task_id: Uuid,
) -> SpawnScope {
    let supervisor = runtime.handle(parent_session_id, 0);
    SpawnScope::for_dispatch(
        parent_session_id,
        parent_task_id,
        0,
        "call-2",
        Some(&supervisor),
        &[],
    )
}

fn finished_run_records(
    parent_session_id: Uuid,
    parent_task_id: Uuid,
    run_id: Uuid,
) -> Vec<SessionRecord> {
    let session_id = parent_session_id.to_string();
    let task_id = parent_task_id.to_string();
    let run_id = run_id.to_string();
    vec![
        SessionRecord::SubagentStart(SubagentStartData {
            session_id: session_id.clone(),
            task_id: task_id.clone(),
            run_id: run_id.clone(),
            definition: None,
            parent_tool_call_id: "call-1".to_string(),
            timestamp: Timestamp::UNIX_EPOCH,
        }),
        SessionRecord::SubagentFinish(SubagentFinishData {
            session_id,
            task_id,
            run_id,
            definition: None,
            parent_tool_call_id: "call-1".to_string(),
            outcome: TaskCompleteSubtype::Success,
            error: None,
            duration_ms: 7,
            timestamp: Timestamp::UNIX_EPOCH,
        }),
    ]
}

fn session_call_records(run_id: Uuid, action: &str, output: &str) -> [SessionRecord; 2] {
    let call_id = format!("call-{run_id}");
    [
        SessionRecord::FunctionCall(FunctionCallData {
            id: format!("id-{run_id}"),
            call_id: call_id.clone(),
            name: SUBAGENT_SESSION_NAME.to_string(),
            arguments: serde_json::json!({
                "action": action,
                "run_id": run_id.to_string(),
            })
            .to_string(),
            arguments_parse_error: None,
            replay: None,
            timestamp: None,
            session_id: None,
        }),
        SessionRecord::FunctionCallOutput(FunctionCallOutputData {
            call_id,
            output: output.to_string(),
            content_id: None,
            replay: None,
            timestamp: None,
            images: Vec::new(),
            session_id: None,
        }),
    ]
}

fn completion_notification_record(run_id: Uuid) -> SessionRecord {
    SessionRecord::Message(MessageData {
        role: Role::Developer,
        content: format!(
            "[Subagent completion] run_id: {run_id}; definition: unnamed; outcome: success; duration_ms: 7\nfinished"
        ),
        id: None,
        status: None,
        timestamp: None,
        images: Vec::new(),
        undelivered: false,
        origin: Some(MessageOrigin::Agent),
    })
}

fn live_meta(parent_session_id: Uuid, parent_task_id: Uuid) -> RunMeta {
    RunMeta {
        parent_session_id,
        parent_task_id,
        parent_tool_call_id: "call-1".to_string(),
        definition: None,
        depth: 1,
        started_at: Timestamp::UNIX_EPOCH,
        telemetry: None,
    }
}

#[tokio::test]
async fn zero_time_wait_acknowledges_terminal_run_without_duplicate_notification()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir.clone(), temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let run_id = Uuid::from_u128(3);
    runtime.reconcile_resumed(
        parent_session_id,
        &finished_run_records(parent_session_id, parent_task_id, run_id),
        &data_dir,
    );
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let output = execute_session_tool(
        scope.clone(),
        SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::ZERO,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("wait failed: {error}"))?;
    assert!(
        output.contains("status success"),
        "unexpected wait output: {output}"
    );
    assert!(
        output.contains(&run_id.to_string()),
        "unexpected wait output: {output}"
    );
    let duplicates = runtime.take_pending_notifications(parent_session_id, 8);
    assert!(
        duplicates.is_empty(),
        "terminal wait left {} automatic completion notification(s) queued",
        duplicates.len()
    );
    let repeated = execute_session_tool(
        scope,
        SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::ZERO,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("repeated wait failed: {error}"))?;
    assert_eq!(repeated, output);
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn zero_time_wait_while_live_preserves_later_notification() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir, temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let (run_id, _cancel) = runtime.register_live(RunMeta {
        parent_session_id,
        parent_task_id,
        parent_tool_call_id: "call-1".to_string(),
        definition: None,
        depth: 1,
        started_at: Timestamp::UNIX_EPOCH,
        telemetry: None,
    });
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let output = execute_session_tool(
        scope,
        SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::ZERO,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("wait failed: {error}"))?;
    assert!(
        output.contains("status running"),
        "unexpected wait output: {output}"
    );
    runtime.finish_run(
        run_id,
        TaskOutcome::Success {
            result: Some("done".to_string()),
        },
        5,
    );
    let notifications = runtime.take_pending_notifications(parent_session_id, 8);
    assert_eq!(notifications.len(), 1);
    let rendered = notifications[0].render();
    assert!(
        rendered.contains(&run_id.to_string()) && rendered.contains("outcome: success"),
        "unexpected notification: {rendered}"
    );
    Ok(())
}

#[tokio::test]
async fn status_and_wrong_owner_leave_pending_notification_untouched() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir.clone(), temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let run_id = Uuid::from_u128(3);
    runtime.reconcile_resumed(
        parent_session_id,
        &finished_run_records(parent_session_id, parent_task_id, run_id),
        &data_dir,
    );
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let status = execute_session_tool(scope, SubagentSessionAction::Status { run_id })
        .await
        .map_err(|error| anyhow::anyhow!("status failed: {error}"))?;
    assert!(
        status.contains("status success"),
        "unexpected status output: {status}"
    );
    let other_parent = Uuid::from_u128(9);
    let other_scope = root_scope(&runtime, other_parent, parent_task_id);
    let wrong_owner = execute_session_tool(
        other_scope,
        SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::ZERO,
        },
    )
    .await;
    assert!(
        wrong_owner.is_err(),
        "wrong parent observed run: {wrong_owner:?}"
    );
    let unknown_scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let unknown = execute_session_tool(
        unknown_scope,
        SubagentSessionAction::Wait {
            run_id: Uuid::from_u128(403),
            timeout: Duration::ZERO,
        },
    )
    .await;
    assert!(unknown.is_err(), "unknown run was observed: {unknown:?}");
    assert_eq!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .len(),
        1
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_force_finalizes_live_run_and_ignores_late_success() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir, temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let (run_id, cancel) = runtime.register_live(live_meta(parent_session_id, parent_task_id));
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let cancel_task = tokio::spawn(execute_session_tool(
        scope.clone(),
        SubagentSessionAction::Cancel { run_id },
    ));
    tokio::task::yield_now().await;
    assert!(
        *cancel.borrow(),
        "cancel action did not signal the live run"
    );
    tokio::time::advance(CANCEL_FORCE_TIMEOUT).await;
    let cancelled = cancel_task
        .await
        .map_err(|error| anyhow::anyhow!("cancel task join failed: {error}"))?
        .map_err(|error| anyhow::anyhow!("cancel failed: {error}"))?;
    assert!(
        cancelled.contains("status interrupted"),
        "unexpected cancel output: {cancelled}"
    );
    assert!(
        cancelled.contains("Subagent run was cancelled."),
        "unexpected cancel output: {cancelled}"
    );
    runtime.finish_run(
        run_id,
        TaskOutcome::Success {
            result: Some("late success".to_string()),
        },
        99,
    );
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty(),
        "cancelled run queued an automatic completion notification"
    );
    let repeated = execute_session_tool(scope.clone(), SubagentSessionAction::Cancel { run_id })
        .await
        .map_err(|error| anyhow::anyhow!("repeated cancel failed: {error}"))?;
    assert_eq!(repeated, cancelled);
    let waited = execute_session_tool(
        scope,
        SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::ZERO,
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("wait failed: {error}"))?;
    assert_eq!(waited, cancelled);
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn terminal_cancel_acknowledges_pending_outcome_once() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir, temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let (run_id, _cancel) = runtime.register_live(live_meta(parent_session_id, parent_task_id));
    runtime.finish_run(
        run_id,
        TaskOutcome::Success {
            result: Some("finished".to_string()),
        },
        7,
    );
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    let cancelled = execute_session_tool(scope.clone(), SubagentSessionAction::Cancel { run_id })
        .await
        .map_err(|error| anyhow::anyhow!("cancel failed: {error}"))?;
    assert!(
        cancelled.contains("status success") && cancelled.contains("finished"),
        "unexpected cancel output: {cancelled}"
    );
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty(),
        "terminal cancel left an automatic completion notification queued"
    );
    let repeated = execute_session_tool(scope, SubagentSessionAction::Cancel { run_id })
        .await
        .map_err(|error| anyhow::anyhow!("repeated cancel failed: {error}"))?;
    assert_eq!(repeated, cancelled);
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn resume_delivery_markers_suppress_duplicate_notifications() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let data_dir = DataDir::for_test(temp.path())?;
    let runtime = test_runtime(data_dir.clone(), temp.path());
    let parent_session_id = Uuid::from_u128(1);
    let parent_task_id = Uuid::from_u128(2);
    let wait_delivered = Uuid::from_u128(11);
    let cancel_delivered = Uuid::from_u128(12);
    let notified_delivered = Uuid::from_u128(13);
    let undelivered = Uuid::from_u128(14);
    let mut records = Vec::new();
    records.extend(finished_run_records(
        parent_session_id,
        parent_task_id,
        wait_delivered,
    ));
    records.extend(session_call_records(
        wait_delivered,
        "wait",
        &format!(
            "Subagent run {wait_delivered} (definition: unnamed): status success (duration_ms: 7)\nfinished"
        ),
    ));
    records.extend(finished_run_records(
        parent_session_id,
        parent_task_id,
        cancel_delivered,
    ));
    records.extend(session_call_records(
        cancel_delivered,
        "cancel",
        &format!(
            "Subagent run {cancel_delivered} (definition: unnamed): status success (duration_ms: 7)\nfinished"
        ),
    ));
    records.extend(finished_run_records(
        parent_session_id,
        parent_task_id,
        notified_delivered,
    ));
    records.push(completion_notification_record(notified_delivered));
    records.extend(finished_run_records(
        parent_session_id,
        parent_task_id,
        undelivered,
    ));
    records.extend(session_call_records(
        undelivered,
        "wait",
        &format!(
            "Subagent run {undelivered} (definition: unnamed): status running (duration_ms: 0)\nstill running"
        ),
    ));
    runtime.reconcile_resumed(parent_session_id, &records, &data_dir);
    let pending = runtime.take_pending_notifications(parent_session_id, 8);
    let rendered: Vec<String> = pending.iter().map(CompletionNotification::render).collect();
    assert_eq!(
        rendered.len(),
        1,
        "resume queued unexpected notifications: {rendered:?}"
    );
    assert!(
        rendered[0].contains(&undelivered.to_string()),
        "unexpected notification: {}",
        rendered[0]
    );
    assert!(
        runtime
            .take_pending_notifications(parent_session_id, 8)
            .is_empty()
    );
    let scope = root_scope(&runtime, parent_session_id, parent_task_id);
    for run_id in [wait_delivered, cancel_delivered, notified_delivered] {
        let output = execute_session_tool(
            scope.clone(),
            SubagentSessionAction::Wait {
                run_id,
                timeout: Duration::ZERO,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("wait failed: {error}"))?;
        assert!(
            output.contains("status success"),
            "unexpected wait output: {output}"
        );
        assert!(
            runtime
                .take_pending_notifications(parent_session_id, 8)
                .is_empty()
        );
    }
    Ok(())
}
