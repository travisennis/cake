use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::sync::watch;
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

struct TestEnv {
    temp: tempfile::TempDir,
    data_dir: DataDir,
    parent_session_id: Uuid,
    parent_task_id: Uuid,
}

impl TestEnv {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let data_dir = DataDir::for_test(temp.path())?;
        Ok(Self {
            temp,
            data_dir,
            parent_session_id: Uuid::from_u128(1),
            parent_task_id: Uuid::from_u128(2),
        })
    }

    fn session(&self) -> TestSession<'_> {
        TestSession {
            env: self,
            runtime: test_runtime(self.data_dir.clone(), self.temp.path()),
        }
    }

    fn run_records(&self, run_id: Uuid) -> Vec<SessionRecord> {
        finished_run_records(self.parent_session_id, self.parent_task_id, run_id)
    }
}

struct TestSession<'a> {
    env: &'a TestEnv,
    runtime: Arc<SubagentRuntime>,
}

impl TestSession<'_> {
    fn scope_for(&self, parent_session_id: Uuid) -> SpawnScope {
        root_scope(&self.runtime, parent_session_id, self.env.parent_task_id)
    }

    fn register_live(&self) -> (Uuid, watch::Receiver<bool>) {
        self.runtime.register_live(live_meta(
            self.env.parent_session_id,
            self.env.parent_task_id,
        ))
    }

    fn finish(&self, run_id: Uuid, outcome: TaskOutcome, duration_ms: u64) {
        self.runtime.finish_run(run_id, outcome, duration_ms);
    }

    async fn try_tool(&self, action: SubagentSessionAction) -> anyhow::Result<String> {
        execute_session_tool(self.scope_for(self.env.parent_session_id), action)
            .await
            .map_err(|error| anyhow::anyhow!("subagent session action failed: {error}"))
    }

    async fn wait(&self, run_id: Uuid, timeout: Duration) -> anyhow::Result<String> {
        self.try_tool(SubagentSessionAction::Wait { run_id, timeout })
            .await
    }

    async fn cancel(&self, run_id: Uuid) -> anyhow::Result<String> {
        self.try_tool(SubagentSessionAction::Cancel { run_id })
            .await
    }

    async fn status(&self, run_id: Uuid) -> anyhow::Result<String> {
        self.try_tool(SubagentSessionAction::Status { run_id })
            .await
    }

    fn pending(&self) -> Vec<CompletionNotification> {
        self.runtime
            .take_pending_notifications(self.env.parent_session_id, 8)
    }

    fn reconcile(&self, records: &[SessionRecord]) {
        self.runtime
            .reconcile_resumed(self.env.parent_session_id, records, &self.env.data_dir);
    }

    fn terminal_outcome(&self, run_id: Uuid) -> Option<TaskOutcome> {
        self.runtime
            .terminal_snapshot(run_id)
            .map(|terminal| terminal.outcome)
    }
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

fn completion_notification_record(content: String) -> SessionRecord {
    SessionRecord::Message(MessageData {
        role: Role::Developer,
        content,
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

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let mut context = Context::from_waker(Waker::noop());
    future.poll(&mut context)
}

#[tokio::test]
async fn zero_time_wait_acknowledges_terminal_run_without_duplicate_notification()
-> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let session = env.session();
    let run_id = Uuid::from_u128(3);
    session.reconcile(&env.run_records(run_id));
    let output = session.wait(run_id, Duration::ZERO).await?;
    assert!(
        session.pending().is_empty(),
        "terminal wait left an automatic completion notification queued"
    );
    let repeated = session.wait(run_id, Duration::ZERO).await?;
    assert_eq!(repeated, output);
    let status = session.status(run_id).await?;
    assert_eq!(status, output);
    assert!(session.pending().is_empty());
    Ok(())
}

#[tokio::test]
async fn zero_time_wait_while_live_preserves_later_notification() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let session = env.session();
    let (run_id, _cancel) = session.register_live();
    session.wait(run_id, Duration::ZERO).await?;
    assert!(
        session.pending().is_empty(),
        "live wait queued an automatic completion notification"
    );
    let outcome = TaskOutcome::Success {
        result: Some("done".to_string()),
    };
    let expected_label = outcome.status_label();
    session.finish(run_id, outcome, 5);
    let notifications = session.pending();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0].run_id, run_id);
    assert_eq!(notifications[0].outcome_label, expected_label);
    assert!(session.pending().is_empty());
    Ok(())
}

#[tokio::test]
async fn status_and_wrong_owner_leave_pending_notification_untouched() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let session = env.session();
    let run_id = Uuid::from_u128(3);
    session.reconcile(&env.run_records(run_id));
    session.status(run_id).await?;
    let wrong_owner = execute_session_tool(
        session.scope_for(Uuid::from_u128(9)),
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
    let unknown = session
        .try_tool(SubagentSessionAction::Wait {
            run_id: Uuid::from_u128(403),
            timeout: Duration::ZERO,
        })
        .await;
    assert!(unknown.is_err(), "unknown run was observed: {unknown:?}");
    let pending = session.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].run_id, run_id);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_force_finalizes_live_run_and_ignores_late_success() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let session = env.session();
    let (run_id, cancel) = session.register_live();
    let mut cancel_future = std::pin::pin!(execute_session_tool(
        session.scope_for(env.parent_session_id),
        SubagentSessionAction::Cancel { run_id },
    ));
    assert!(
        poll_once(cancel_future.as_mut()).is_pending(),
        "live cancel returned before waiting for the child"
    );
    assert!(
        *cancel.borrow(),
        "cancel action did not signal the live run"
    );
    let half = CANCEL_FORCE_TIMEOUT / 2;
    tokio::time::advance(half).await;
    assert!(
        poll_once(cancel_future.as_mut()).is_pending(),
        "cancel force-finalized before its deadline"
    );
    let remaining = CANCEL_FORCE_TIMEOUT
        .checked_sub(half)
        .ok_or_else(|| anyhow::anyhow!("cancel timeout is shorter than half its duration"))?;
    tokio::time::advance(remaining).await;
    let cancelled = match poll_once(cancel_future.as_mut()) {
        Poll::Ready(Ok(output)) => output,
        Poll::Ready(Err(error)) => anyhow::bail!("cancel failed: {error}"),
        Poll::Pending => anyhow::bail!("cancel did not force-finalize at its deadline"),
    };
    assert_eq!(
        session.terminal_outcome(run_id),
        Some(TaskOutcome::Interrupted)
    );
    session.finish(
        run_id,
        TaskOutcome::Success {
            result: Some("late success".to_string()),
        },
        99,
    );
    assert_eq!(
        session.terminal_outcome(run_id),
        Some(TaskOutcome::Interrupted)
    );
    assert!(
        session.pending().is_empty(),
        "cancelled run queued an automatic completion notification"
    );
    let repeated = session.cancel(run_id).await?;
    assert_eq!(repeated, cancelled);
    let waited = session.wait(run_id, Duration::ZERO).await?;
    assert_eq!(waited, cancelled);
    assert!(session.pending().is_empty());
    Ok(())
}

#[tokio::test]
async fn terminal_cancel_acknowledges_pending_outcome_once() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let session = env.session();
    let (run_id, _cancel) = session.register_live();
    let outcome = TaskOutcome::Success {
        result: Some("finished".to_string()),
    };
    session.finish(run_id, outcome.clone(), 7);
    let cancelled = session.cancel(run_id).await?;
    assert!(
        session.pending().is_empty(),
        "terminal cancel left an automatic completion notification queued"
    );
    assert_eq!(session.terminal_outcome(run_id), Some(outcome));
    let status = session.status(run_id).await?;
    assert_eq!(cancelled, status);
    let repeated = session.cancel(run_id).await?;
    assert_eq!(repeated, cancelled);
    assert!(session.pending().is_empty());
    Ok(())
}

#[tokio::test]
async fn resume_delivery_markers_suppress_duplicate_notifications() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let producer = env.session();
    let mut records = Vec::new();

    let (wait_delivered, _wait_cancel) = producer.register_live();
    producer.finish(
        wait_delivered,
        TaskOutcome::Success {
            result: Some("wait result".to_string()),
        },
        7,
    );
    let wait_output = producer.wait(wait_delivered, Duration::ZERO).await?;
    records.extend(env.run_records(wait_delivered));
    records.extend(session_call_records(wait_delivered, "wait", &wait_output));

    let (cancel_delivered, _cancel_signal) = producer.register_live();
    producer.finish(
        cancel_delivered,
        TaskOutcome::Success {
            result: Some("cancel result".to_string()),
        },
        7,
    );
    let cancel_output = producer.cancel(cancel_delivered).await?;
    records.extend(env.run_records(cancel_delivered));
    records.extend(session_call_records(
        cancel_delivered,
        "cancel",
        &cancel_output,
    ));

    let (notified_delivered, _notified_signal) = producer.register_live();
    producer.finish(
        notified_delivered,
        TaskOutcome::Success {
            result: Some("notified result".to_string()),
        },
        7,
    );
    let notification = producer
        .pending()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("finished run produced no completion notification"))?;
    records.extend(env.run_records(notified_delivered));
    records.push(completion_notification_record(notification.render()));

    let (undelivered, _undelivered_signal) = producer.register_live();
    let running_output = producer.wait(undelivered, Duration::ZERO).await?;
    producer.finish(
        undelivered,
        TaskOutcome::Success {
            result: Some("undelivered result".to_string()),
        },
        7,
    );
    records.extend(env.run_records(undelivered));
    records.extend(session_call_records(undelivered, "wait", &running_output));

    let restored = env.session();
    restored.reconcile(&records);
    let pending = restored.pending();
    assert_eq!(
        pending.len(),
        1,
        "resume queued {} notification(s), expected 1",
        pending.len()
    );
    assert_eq!(pending[0].run_id, undelivered);
    assert!(restored.pending().is_empty());
    for run_id in [wait_delivered, cancel_delivered, notified_delivered] {
        restored.wait(run_id, Duration::ZERO).await?;
        assert!(
            restored.pending().is_empty(),
            "delivered run {run_id} queued another completion notification"
        );
    }
    Ok(())
}
