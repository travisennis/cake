use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde_json::Value;
use tokio::sync::mpsc::{Receiver, UnboundedReceiver};
use uuid::Uuid;

use crate::InterruptListeners;
use crate::InvocationLifecycle;
use crate::OutputFormat;
use crate::PreparedRun;
use crate::RunMode;
use crate::SessionRuntime;
use crate::WorktreeGuard;
use crate::cli::CliOutputSink;
use crate::cli::serve::admission::{
    Admission, AdmissionEvent, InputEvent, PrepareOutcome, ReserveOutcome, ResolvedHead, next_event,
};
use crate::cli::serve::ingress::InputReceiver;
use crate::clients::{
    Agent, AgentBlueprint, AgentBlueprintParts, PromptEnvironment, PromptImageSource,
    PromptImageValidator, ResolvedCompaction, SandboxPolicy, SharedHookConfig, SubagentRuntime,
    ToolContext,
};
use crate::config::model::ResolvedModelConfig;
use crate::config::settings::{
    CompactionPolicy, ResolvedImagePolicy, ResolvedLimits, SkillSettings,
};
use crate::config::skills::SkillCatalog;
use crate::config::subagents::ResolvedSubagentsSettings;
use crate::config::trust::{ProjectConfigMode, ProjectTrustReport, TrustState};
use crate::config::{DataDir, HookSource, Session};

use crate::cli::serve::{
    ClientFrame, IdleAction, MAX_QUEUED_BYTES, MAX_QUEUED_PROMPTS, PendingControl, PromptInput,
    PromptQueue, QueuedPrompt, ServeLoop, ServeMcp, ServeOutput, ServeSink, handle_active_event,
    handle_active_frame,
};

const PNG_1X1_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const IMAGE_PROMPT_BYTES: usize = 1 + PNG_1X1_BASE64.len();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TestEnv {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data_dir: DataDir,
}

impl TestEnv {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("work");
        std::fs::create_dir_all(&root)?;
        let data_dir = DataDir::for_test(temp.path())?;
        Ok(Self {
            _temp: temp,
            root,
            data_dir,
        })
    }

    fn tool_context(&self) -> Arc<ToolContext> {
        Arc::new(ToolContext::new(
            self.root.clone(),
            &[],
            &[],
            &[],
            SandboxPolicy::ReadOnly,
        ))
    }

    fn validator(&self, supports_images: bool) -> Arc<PromptImageValidator> {
        Arc::new(PromptImageValidator::new(
            self.tool_context(),
            ResolvedImagePolicy::default(),
            supports_images,
            "test/model".to_string(),
            None,
            self.data_dir.session_blob_store(Uuid::from_u128(1)),
        ))
    }

    fn serve_fixture(&self, started: bool, accepted: &[&str]) -> anyhow::Result<ServeFixture> {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&frames);
        let sink: ServeSink = Arc::new(move |json: &str| {
            let frame: Value = serde_json::from_str(json)?;
            lock(&captured).push(frame);
            Ok(())
        });
        let (admission, input_events, prepared_events) = Admission::new(self.validator(false))?;
        let (mcp, mcp_events) = ServeMcp::new(None);
        let serve = ServeLoop {
            inbound: InputReceiver::detached(),
            signals: test_signals(),
            queue: PromptQueue::default(),
            outstanding: HashSet::new(),
            last_task_id: None,
            pending_start: None,
            admission,
            input_events,
            prepared_events,
            mcp,
            mcp_events,
            output: ServeOutput { sink },
        };
        let mut fixture = ServeFixture {
            frames,
            serve,
            runtime: self.runtime(Uuid::from_u128(1))?,
        };
        fixture.runtime.lifecycle = InvocationLifecycle::new_for_task();
        if started {
            fixture
                .runtime
                .lifecycle
                .start_task(&mut fixture.runtime.agent)?;
        }
        fixture.runtime.session_started = true;
        fixture.runtime.session_ended = false;
        let ServeLoop {
            queue,
            outstanding,
            admission,
            ..
        } = &mut fixture.serve;
        for id in accepted {
            if !outstanding.insert((*id).to_string()) {
                anyhow::bail!("test prompt id {id} was already outstanding");
            }
            let prompt = QueuedPrompt::new((*id).to_string(), format!("queued-{id}"), Vec::new());
            if queue.push(prompt).is_err() {
                anyhow::bail!("test queue rejected {id}");
            }
        }
        for id in ["r1", "r2"] {
            let content = format!("pending-{id}");
            let outcome = reserve(
                admission,
                queue,
                outstanding,
                text_prompt(id, &content),
                content.len(),
            );
            if !matches!(outcome, ReserveOutcome::Reserved) {
                anyhow::bail!("test reservation {id} was rejected");
            }
        }
        Ok(fixture)
    }

    fn active_fixture(&self, started: bool) -> anyhow::Result<ServeFixture> {
        self.serve_fixture(started, &["q1", "q2"])
    }

    fn runtime(&self, session_id: Uuid) -> anyhow::Result<SessionRuntime> {
        let resolved = test_config()?;
        let tool_context = self.tool_context();
        let blueprint = Arc::new(AgentBlueprint::new(AgentBlueprintParts {
            resolved: resolved.clone(),
            model_config_name: "test".to_string(),
            prompt: PromptEnvironment {
                working_dir: self.root.clone(),
                config_dir: self.root.join("config"),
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
            tool_context: Arc::clone(&tool_context),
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
            data_dir: self.data_dir.clone(),
            persists_session: false,
            subagents: ResolvedSubagentsSettings::default(),
            model_definitions: HashMap::new(),
            proxy: None,
        }));
        let subagent_runtime = SubagentRuntime::new(Arc::clone(&blueprint));
        let agent = Agent::new(resolved, &[])
            .with_tool_context(tool_context)
            .with_session_id(session_id);
        let session = Session::new(session_id, self.root.clone());
        Ok(SessionRuntime {
            data_dir: self.data_dir.clone(),
            prepared: PreparedRun {
                current_dir: self.root.clone(),
                additional_dirs: Vec::new(),
                toolbox_dirs: Vec::new(),
                mcp_config_paths: Vec::new(),
                force_eager_mcp_servers: HashSet::new(),
                _worktree: WorktreeGuard::Inactive,
                content: String::new(),
                output_schema: None,
            },
            agent,
            session,
            session_writer: None,
            subagent_runtime,
            base_hook_runner: None,
            hook_runner: None,
            output: CliOutputSink::new(OutputFormat::StreamJson, false),
            lifecycle: InvocationLifecycle::idle(),
            run_mode: RunMode::Ephemeral,
            session_start_source: HookSource::SessionStart("serve".to_string()),
            task_id: Uuid::from_u128(10),
            task_started_at: Instant::now(),
            session_started: false,
            session_ended: false,
            follow_ups_allowed: true,
            profile: None,
            provider_identity: None,
            backend: "chat_completions".to_string(),
            project_trust: ProjectTrustReport {
                state: TrustState::NotRequired,
                mode: ProjectConfigMode::Ignore,
                project_root: self.root.clone(),
                project_key: String::new(),
                record_path: self.root.join("trust.json"),
                authority: Vec::new(),
                changes: Vec::new(),
                invalid_reason: None,
            },
            context_rebind: None,
            prompt_prefix: None,
            session_model_change_override: false,
        })
    }
}

fn reserve(
    admission: &mut Admission,
    queue: &PromptQueue,
    outstanding: &mut HashSet<String>,
    prompt: PromptInput,
    initial_bytes: usize,
) -> ReserveOutcome {
    admission.reserve(
        prompt,
        initial_bytes,
        queue.prompts.len(),
        queue.bytes,
        outstanding,
    )
}

fn push_queued(fixture: &mut AdmissionFixture, id: &str, bytes: usize) -> anyhow::Result<()> {
    let mut prompt = QueuedPrompt::new(id.to_string(), String::new(), Vec::new());
    prompt.bytes = bytes;
    if fixture.queue.push(prompt).is_err() {
        anyhow::bail!("test queue rejected {id}");
    }
    fixture.outstanding.insert(id.to_string());
    Ok(())
}

struct AdmissionFixture {
    _env: TestEnv,
    admission: Admission,
    queue: PromptQueue,
    outstanding: HashSet<String>,
    input_events: UnboundedReceiver<InputEvent>,
    prepared_events: Receiver<PrepareOutcome>,
}

impl AdmissionFixture {
    fn new(supports_images: bool) -> anyhow::Result<Self> {
        let env = TestEnv::new()?;
        let (admission, input_events, prepared_events) =
            Admission::new(env.validator(supports_images))?;
        Ok(Self {
            _env: env,
            admission,
            queue: PromptQueue::default(),
            outstanding: HashSet::new(),
            input_events,
            prepared_events,
        })
    }

    fn reserve_ok(&mut self, prompt: PromptInput, initial_bytes: usize) -> anyhow::Result<()> {
        let outcome = reserve(
            &mut self.admission,
            &self.queue,
            &mut self.outstanding,
            prompt,
            initial_bytes,
        );
        if !matches!(outcome, ReserveOutcome::Reserved) {
            anyhow::bail!("test reservation was rejected below the payload bound");
        }
        Ok(())
    }

    fn assert_queue_full(&mut self, id: &str) {
        let outcome = reserve(
            &mut self.admission,
            &self.queue,
            &mut self.outstanding,
            text_prompt(id, "x"),
            1,
        );
        assert!(matches!(outcome, ReserveOutcome::QueueFull));
    }

    async fn next_prepared(&mut self) -> anyhow::Result<PrepareOutcome> {
        match next_event(&mut self.input_events, &mut self.prepared_events).await {
            AdmissionEvent::Prepared(outcome) => Ok(outcome),
            AdmissionEvent::Input(_) => anyhow::bail!("expected an image preparation event"),
        }
    }

    fn resolve_head(&mut self) -> ResolvedHead {
        self.admission.resolve_head(&[], &mut self.outstanding)
    }

    fn assert_head_wait(&mut self, message: &str) -> anyhow::Result<()> {
        if !matches!(self.resolve_head(), ResolvedHead::Wait) {
            anyhow::bail!("{message}");
        }
        Ok(())
    }

    fn apply_prepared(&mut self, outcome: PrepareOutcome, queued_bytes: usize) -> Vec<String> {
        self.admission
            .apply_prepared(outcome, queued_bytes, &mut self.outstanding)
    }
}

struct ServeFixture {
    frames: Arc<Mutex<Vec<Value>>>,
    serve: ServeLoop,
    runtime: SessionRuntime,
}

impl ServeFixture {
    fn take_frames(&self) -> Vec<Value> {
        std::mem::take(&mut *lock(&self.frames))
    }

    fn active_control(&mut self, frame: ClientFrame) -> anyhow::Result<PendingControl> {
        let ServeLoop {
            admission,
            queue,
            outstanding,
            mcp,
            ..
        } = &mut self.serve;
        handle_active_frame(Ok(frame), admission, queue, outstanding, &[], mcp)?
            .ok_or_else(|| anyhow::anyhow!("frame did not produce a pending control"))
    }

    async fn handle_control(&mut self, control: PendingControl) -> anyhow::Result<bool> {
        self.serve
            .handle_control(&mut self.runtime, "active", control)
            .await
    }
}

fn test_config() -> anyhow::Result<ResolvedModelConfig> {
    let model_config = serde_json::from_value(serde_json::json!({
        "model": "test/model",
        "api_type": "chat_completions",
        "stream": true,
        "base_url": "http://offline.invalid",
        "api_key_env": "CAKE_TEST_UNUSED_KEY",
        "providers": [],
        "supports_images": false,
    }))?;
    Ok(ResolvedModelConfig {
        model_config,
        api_key: String::new(),
        proxy: None,
    })
}

fn test_signals() -> InterruptListeners {
    #[cfg(unix)]
    {
        InterruptListeners {
            sigint: None,
            sigterm: None,
        }
    }
    #[cfg(not(unix))]
    {
        InterruptListeners {}
    }
}

fn text_prompt(id: &str, content: &str) -> PromptInput {
    PromptInput {
        id: id.to_string(),
        content: content.to_string(),
        images: Vec::new(),
    }
}

fn image_prompt(id: &str) -> PromptInput {
    PromptInput {
        id: id.to_string(),
        content: "i".to_string(),
        images: vec![PromptImageSource::Base64 {
            data_base64: PNG_1X1_BASE64.to_string(),
            media_type: Some("image/png".to_string()),
        }],
    }
}

fn frame_type(frame: &Value) -> Option<&str> {
    frame.get("type").and_then(Value::as_str)
}

fn cancellations(frames: &[Value]) -> Vec<(&str, &str)> {
    frames
        .iter()
        .filter_map(|frame| {
            if frame_type(frame)? != "prompt_cancelled" {
                return None;
            }
            Some((frame.get("id")?.as_str()?, frame.get("reason")?.as_str()?))
        })
        .collect()
}

fn assert_active_end(frames: &[Value], cancelled: &[(&str, &str)], last_task_id: Option<Uuid>) {
    assert_eq!(frames.len(), cancelled.len() + 1);
    assert_eq!(cancellations(frames), cancelled);
    let idle = &frames[cancelled.len()];
    assert_eq!(frame_type(idle), Some("idle"));
    let outcome = idle.get("outcome").and_then(Value::as_str);
    assert_eq!(outcome, Some("interrupted"));
    let last_task_id = last_task_id.map(|id| id.to_string());
    let last = idle.get("last_task_id").and_then(Value::as_str);
    assert_eq!(last, last_task_id.as_deref());
}

fn assert_finished(fixture: &ServeFixture) {
    assert_eq!(queued_ids(&fixture.serve).len(), 0);
    assert_eq!(fixture.serve.outstanding.len(), 0);
    assert!(fixture.runtime.session_ended);
}

fn assert_idle_exit(fixture: &ServeFixture, cancelled: &[(&str, &str)]) {
    let frames = fixture.take_frames();
    assert_eq!(frames.len(), cancelled.len());
    assert_eq!(cancellations(&frames), cancelled);
    assert_finished(fixture);
}

fn queued_ids(serve: &ServeLoop) -> Vec<String> {
    serve
        .queue
        .prompts
        .iter()
        .map(|prompt| prompt.id.clone())
        .collect()
}

#[test]
fn reservations_enforce_prompt_count_shared_by_pending_and_queued() -> anyhow::Result<()> {
    let mut full = AdmissionFixture::new(false)?;
    for index in 0..MAX_QUEUED_PROMPTS {
        let id = format!("p{index}");
        full.reserve_ok(text_prompt(&id, "x"), 1)?;
    }
    assert_eq!(full.outstanding.len(), MAX_QUEUED_PROMPTS);
    full.assert_queue_full("overflow");
    assert_eq!(full.outstanding.len(), MAX_QUEUED_PROMPTS);
    assert!(!full.outstanding.contains("overflow"));

    let mut shared = AdmissionFixture::new(false)?;
    for index in 0..MAX_QUEUED_PROMPTS - 1 {
        push_queued(&mut shared, &format!("q{index}"), 1)?;
    }
    shared.reserve_ok(text_prompt("pending", "x"), 1)?;
    shared.assert_queue_full("overflow");
    assert_eq!(shared.queue.prompts.len(), MAX_QUEUED_PROMPTS - 1);
    assert_eq!(shared.outstanding.len(), MAX_QUEUED_PROMPTS);
    assert!(!shared.outstanding.contains("overflow"));
    Ok(())
}

#[test]
fn reservations_enforce_payload_bound_shared_by_pending_and_queued() -> anyhow::Result<()> {
    let mut queued_full = AdmissionFixture::new(false)?;
    push_queued(&mut queued_full, "queued", MAX_QUEUED_BYTES - 4)?;
    queued_full.reserve_ok(text_prompt("pending", "abcd"), 4)?;
    queued_full.assert_queue_full("over");
    assert_eq!(queued_full.outstanding.len(), 2);
    assert!(!queued_full.outstanding.contains("over"));

    let mut pending_full = AdmissionFixture::new(false)?;
    push_queued(&mut pending_full, "queued", MAX_QUEUED_BYTES - 5)?;
    pending_full.reserve_ok(text_prompt("pending", "abcde"), 5)?;
    pending_full.assert_queue_full("over");
    assert_eq!(pending_full.outstanding.len(), 2);
    assert!(!pending_full.outstanding.contains("over"));
    Ok(())
}

#[tokio::test]
async fn prepared_images_commit_in_fifo_order_and_evict_overflowing_tail() -> anyhow::Result<()> {
    let mut fixture = AdmissionFixture::new(true)?;
    fixture.reserve_ok(image_prompt("a"), IMAGE_PROMPT_BYTES)?;
    fixture.reserve_ok(text_prompt("b", "0123456789"), 10)?;
    fixture.reserve_ok(text_prompt("c", "0123456789"), 10)?;
    fixture.assert_head_wait("a later reservation bypassed the preparing head")?;
    let outcome = fixture.next_prepared().await?;
    let queued_bytes = MAX_QUEUED_BYTES - (IMAGE_PROMPT_BYTES + 10 + 9);
    let rejected = fixture.apply_prepared(outcome, queued_bytes);
    assert_eq!(rejected, vec!["c".to_string()]);
    assert_eq!(fixture.outstanding.len(), 2);
    match fixture.resolve_head() {
        ResolvedHead::Accepted { id, images, .. } => {
            assert_eq!(id, "a");
            assert_eq!(images.len(), 1);
        },
        _ => anyhow::bail!("expected the prepared head to be accepted"),
    }
    match fixture.resolve_head() {
        ResolvedHead::Accepted { id, images, .. } => {
            assert_eq!(id, "b");
            assert_eq!(images.len(), 0);
        },
        _ => anyhow::bail!("expected the prepared head to be accepted"),
    }
    Ok(())
}

#[tokio::test]
async fn prepared_image_budget_and_epoch_rejections_discard_stale_work() -> anyhow::Result<()> {
    let mut over = AdmissionFixture::new(true)?;
    over.reserve_ok(image_prompt("only"), IMAGE_PROMPT_BYTES)?;
    let outcome = over.next_prepared().await?;
    let rejected = over.apply_prepared(outcome, MAX_QUEUED_BYTES);
    assert_eq!(rejected, vec!["only".to_string()]);
    assert_eq!(over.outstanding.len(), 0);
    over.assert_head_wait("a rejected prompt remained in the queue")?;

    let mut stale = AdmissionFixture::new(true)?;
    stale.reserve_ok(image_prompt("stale"), IMAGE_PROMPT_BYTES)?;
    stale.reserve_ok(text_prompt("after", "0123456789"), 10)?;
    let outcome = stale.next_prepared().await?;
    stale.admission.advance_epoch();
    let rejected = stale.apply_prepared(outcome, 0);
    assert_eq!(rejected.len(), 0);
    stale.assert_head_wait("a stale preparation was accepted")?;
    let cancelled = stale.admission.cancel_all(&mut stale.outstanding);
    assert_eq!(cancelled, vec!["stale".to_string(), "after".to_string()]);
    assert_eq!(stale.outstanding.len(), 0);
    Ok(())
}

#[tokio::test]
async fn idle_interrupt_cancels_reservations_and_keeps_queue() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let mut fixture = env.serve_fixture(false, &["q1"])?;
    let action = fixture
        .serve
        .handle_idle_frame(
            &mut fixture.runtime,
            Ok(ClientFrame::Interrupt { keep_queue: true }),
        )
        .await?;
    assert!(matches!(action, IdleAction::Continue));
    let frames = fixture.take_frames();
    assert_eq!(frames.len(), 2);
    assert_eq!(
        cancellations(&frames),
        [("r1", "interrupted"), ("r2", "interrupted")]
    );
    assert_eq!(queued_ids(&fixture.serve), vec!["q1"]);
    assert_eq!(fixture.serve.outstanding.len(), 1);
    assert!(fixture.serve.outstanding.contains("q1"));
    assert!(!fixture.runtime.session_ended);
    Ok(())
}

#[tokio::test]
async fn idle_eof_and_shutdown_cancel_reservations_then_queue() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let mut eof = env.serve_fixture(false, &["q1"])?;
    let action = eof
        .serve
        .handle_idle_event(&mut eof.runtime, AdmissionEvent::Input(InputEvent::Eof))
        .await?;
    assert!(matches!(action, IdleAction::Exit));
    assert_idle_exit(&eof, &[("r1", "eof"), ("r2", "eof"), ("q1", "eof")]);

    let mut shutdown = env.serve_fixture(false, &["q1"])?;
    let action = shutdown
        .serve
        .handle_idle_frame(&mut shutdown.runtime, Ok(ClientFrame::Shutdown))
        .await?;
    assert!(matches!(action, IdleAction::Exit));
    assert_idle_exit(
        &shutdown,
        &[("r1", "shutdown"), ("r2", "shutdown"), ("q1", "shutdown")],
    );
    Ok(())
}

#[tokio::test]
async fn active_interrupt_queue_policy_cancels_reservations() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let mut keep = env.active_fixture(true)?;
    let control = keep.active_control(ClientFrame::Interrupt { keep_queue: true })?;
    assert!(keep.handle_control(control).await?);
    let frames = keep.take_frames();
    assert_active_end(
        &frames,
        &[("r1", "interrupted"), ("r2", "interrupted")],
        Some(keep.runtime.task_id),
    );
    assert_eq!(queued_ids(&keep.serve), vec!["q1", "q2"]);
    assert_eq!(keep.serve.outstanding.len(), 2);
    assert!(!keep.runtime.session_ended);

    let mut cancel = env.active_fixture(false)?;
    let control = cancel.active_control(ClientFrame::Interrupt { keep_queue: false })?;
    assert!(cancel.handle_control(control).await?);
    let frames = cancel.take_frames();
    assert_active_end(
        &frames,
        &[
            ("active", "interrupted"),
            ("q1", "interrupted"),
            ("q2", "interrupted"),
            ("r1", "interrupted"),
            ("r2", "interrupted"),
        ],
        None,
    );
    assert_eq!(queued_ids(&cancel.serve).len(), 0);
    assert_eq!(cancel.serve.outstanding.len(), 0);
    assert!(!cancel.runtime.session_ended);
    Ok(())
}

#[tokio::test]
async fn active_eof_and_shutdown_cancel_work_and_shut_down() -> anyhow::Result<()> {
    let env = TestEnv::new()?;
    let mut eof = env.active_fixture(false)?;
    let ServeLoop {
        admission,
        queue,
        outstanding,
        mcp,
        ..
    } = &mut eof.serve;
    let control = handle_active_event(
        AdmissionEvent::Input(InputEvent::Eof),
        admission,
        queue,
        outstanding,
        &[],
        mcp,
    )?
    .ok_or_else(|| anyhow::anyhow!("EOF did not produce a pending control"))?;
    assert!(!eof.handle_control(control).await?);
    let frames = eof.take_frames();
    assert_active_end(
        &frames,
        &[
            ("active", "eof"),
            ("q1", "eof"),
            ("q2", "eof"),
            ("r1", "eof"),
            ("r2", "eof"),
        ],
        None,
    );
    assert_finished(&eof);

    let mut shutdown = env.active_fixture(true)?;
    let control = shutdown.active_control(ClientFrame::Shutdown)?;
    assert!(!shutdown.handle_control(control).await?);
    let frames = shutdown.take_frames();
    assert_active_end(
        &frames,
        &[
            ("q1", "shutdown"),
            ("q2", "shutdown"),
            ("r1", "shutdown"),
            ("r2", "shutdown"),
        ],
        Some(shutdown.runtime.task_id),
    );
    assert_finished(&shutdown);
    Ok(())
}
