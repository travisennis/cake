//! `cake serve` NDJSON session owner.
//!
//! One process owns one session and accepts `prompt`, `interrupt`, and
//! `shutdown` frames on stdin. Stream-json records and serve control frames
//! share stdout; diagnostics stay on stderr.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc::{Receiver, UnboundedReceiver};

use crate::ActiveTaskControl;
use crate::InterruptListeners;
use crate::Interrupted;
use crate::ServeTaskOutcome;
use crate::SessionRuntime;
use crate::TaskRunState;
use crate::cli::CliOutputSink;
use crate::cli::serve::admission::{
    Admission, AdmissionEvent, InputEvent, ParsedInput, ParserJob, PrepareOutcome, ReserveOutcome,
    ResolvedHead, next_event,
};
use crate::cli::serve::ingress::{Inbound, InputReceiver};
use crate::clients::{PromptImageSource, PromptImageValidator};
use crate::types::ImagePart;

mod admission;
mod ingress;

const PROTOCOL: &str = "cake-serve";
const VERSION: u32 = 1;
const MAX_PROMPT_BYTES: usize = 10 * 1024 * 1024;
const MAX_PROMPT_ID_BYTES: usize = 128;
const MAX_PROMPT_IMAGES: usize = 256;
const MAX_IMAGE_PATH_BYTES: usize = 4096;
const MAX_MEDIA_TYPE_BYTES: usize = 64;
const MAX_QUEUED_PROMPTS: usize = 32;
const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;

/// Own one session and accept prompts over a newline-delimited JSON control
/// channel on stdio.
#[derive(Clone, Debug, clap::Args)]
pub struct ServeCommand {
    /// Session to own: `new` or an existing session UUID
    #[arg(long, value_name = "UUID|new")]
    pub session: String,

    /// Speak the serve control protocol over stdin and stdout
    #[arg(long)]
    pub stdio: bool,

    /// Expose no tools for the life of the owner
    #[arg(long)]
    pub no_tools: bool,

    /// Load no skills for the life of the owner
    #[arg(long)]
    pub no_skills: bool,

    /// Constrain every final response with this JSON Schema file
    #[arg(long, value_name = "PATH")]
    pub output_schema: Option<String>,

    /// Add a read-only directory grant. Can be repeated.
    #[arg(long, value_name = "DIR")]
    pub add_dir: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServeFrame {
    Ready {
        protocol: &'static str,
        version: u32,
        session_id: String,
        resumed: bool,
        cwd: PathBuf,
        features: Vec<&'static str>,
    },
    Idle {
        #[serde(skip_serializing_if = "Option::is_none")]
        last_task_id: Option<String>,
        outcome: &'static str,
    },
    PromptAccepted {
        id: String,
    },
    Queued {
        id: String,
        position: usize,
        queue_depth: usize,
    },
    PromptCancelled {
        id: String,
        reason: String,
    },
    ServeError {
        code: &'static str,
        message: String,
        fatal: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_type: Option<String>,
    },
}

#[derive(Debug)]
struct PromptInput {
    id: String,
    content: String,
    images: Vec<PromptImageSource>,
}

#[derive(Debug)]
enum ClientFrame {
    Prompt(PromptInput),
    Interrupt { keep_queue: bool },
    Shutdown,
}

#[derive(Debug)]
struct FrameError {
    code: &'static str,
    message: String,
    prompt_id: Option<String>,
    request_type: Option<String>,
}

#[derive(Debug)]
struct QueuedPrompt {
    id: String,
    content: String,
    images: Vec<ImagePart>,
    bytes: usize,
}

impl QueuedPrompt {
    fn new(id: String, content: String, images: Vec<ImagePart>) -> Self {
        let image_bytes = images.iter().fold(0usize, |total, image| {
            total.saturating_add(image.data_base64.len())
        });
        let bytes = content.len().saturating_add(image_bytes);
        Self {
            id,
            content,
            images,
            bytes,
        }
    }
}

#[derive(Default)]
struct PromptQueue {
    prompts: VecDeque<QueuedPrompt>,
    bytes: usize,
}

impl PromptQueue {
    fn push(&mut self, prompt: QueuedPrompt) -> Result<usize, QueuedPrompt> {
        if self.prompts.len() >= MAX_QUEUED_PROMPTS
            || self.bytes.saturating_add(prompt.bytes) > MAX_QUEUED_BYTES
        {
            return Err(prompt);
        }
        self.bytes = self.bytes.saturating_add(prompt.bytes);
        self.prompts.push_back(prompt);
        Ok(self.prompts.len())
    }

    fn pop_front(&mut self) -> Option<QueuedPrompt> {
        let prompt = self.prompts.pop_front()?;
        self.bytes = self.bytes.saturating_sub(prompt.bytes);
        Some(prompt)
    }

    fn drain(&mut self) -> Vec<QueuedPrompt> {
        self.bytes = 0;
        self.prompts.drain(..).collect()
    }
}

enum ActiveWait {
    Task(TaskRunState),
    TaskWithPending {
        state: TaskRunState,
        pending: Box<Self>,
    },
    Interrupt {
        keep_queue: bool,
    },
    Shutdown(&'static str),
    Signal,
    ReadError(String),
    TransportClosed,
}

enum IdleWait {
    Input(Inbound),
    Admission(AdmissionEvent),
    Signal,
}

enum IdleAction {
    Continue,
    StartTask,
    Exit,
    TransportClosed,
}

struct ServeLoop {
    inbound: InputReceiver,
    signals: InterruptListeners,
    queue: PromptQueue,
    outstanding: HashSet<String>,
    last_task_id: Option<String>,
    pending_start: Option<QueuedPrompt>,
    admission: Admission,
    input_events: UnboundedReceiver<InputEvent>,
    prepared_events: Receiver<PrepareOutcome>,
}

impl ServeLoop {
    fn new(images: Arc<PromptImageValidator>) -> anyhow::Result<Self> {
        let inbound = InputReceiver::spawn();
        let (admission, input_events, prepared_events) = Admission::new(images)?;
        Ok(Self {
            inbound,
            signals: InterruptListeners::install(),
            queue: PromptQueue::default(),
            outstanding: HashSet::new(),
            last_task_id: None,
            pending_start: None,
            admission,
            input_events,
            prepared_events,
        })
    }

    async fn step(&mut self, runtime: &mut SessionRuntime) -> anyhow::Result<bool> {
        if let Some(prompt) = self.pending_start.take().or_else(|| self.queue.pop_front()) {
            self.run_active(runtime, prompt).await
        } else {
            self.run_idle(runtime).await
        }
    }

    async fn run_active(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt: QueuedPrompt,
    ) -> anyhow::Result<bool> {
        let mut base_images = runtime.request_image_parts();
        base_images.extend(prompt.images.iter().cloned());
        if !commit_active_admissions(
            &mut self.admission,
            &mut self.queue,
            &mut self.outstanding,
            &base_images,
        )? {
            runtime.shutdown_success().await;
            return Ok(false);
        }
        let prompt_id = prompt.id.clone();
        let wait = wait_active(
            runtime,
            &prompt_id,
            prompt.content,
            prompt.images,
            ActiveInputs {
                inbound: &self.inbound,
                signals: &mut self.signals,
                queue: &mut self.queue,
                outstanding: &mut self.outstanding,
                admission: &mut self.admission,
                input_events: &mut self.input_events,
                prepared_events: &mut self.prepared_events,
                base_images: &base_images,
            },
        )
        .await?;
        self.outstanding.remove(&prompt_id);
        self.dispatch_active(runtime, &prompt_id, wait).await
    }

    async fn dispatch_active(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        wait: ActiveWait,
    ) -> anyhow::Result<bool> {
        match wait {
            ActiveWait::Task(state) => self.handle_task(runtime, prompt_id, state).await,
            ActiveWait::TaskWithPending { state, pending } => {
                self.handle_task_with_pending(runtime, prompt_id, state, *pending)
                    .await
            },
            ActiveWait::Interrupt { keep_queue } => {
                self.handle_interrupt(runtime, prompt_id, keep_queue).await
            },
            ActiveWait::Shutdown(reason) => {
                self.handle_shutdown(runtime, prompt_id, reason).await?;
                Ok(false)
            },
            ActiveWait::Signal => self.handle_signal(runtime, prompt_id).await,
            ActiveWait::ReadError(message) => {
                self.handle_read_error(runtime, prompt_id, &message).await
            },
            ActiveWait::TransportClosed => self.handle_transport_closed(runtime).await,
        }
    }

    async fn run_idle(&mut self, runtime: &mut SessionRuntime) -> anyhow::Result<bool> {
        loop {
            let wait = wait_idle(
                &self.inbound,
                &mut self.input_events,
                &mut self.prepared_events,
                &mut self.signals,
            )
            .await;
            match wait {
                IdleWait::Input(inbound) => route_inbound(inbound, &self.admission),
                IdleWait::Admission(event) => match self.handle_idle_event(runtime, event).await? {
                    IdleAction::Continue => {},
                    IdleAction::StartTask => return Ok(true),
                    IdleAction::Exit => return Ok(false),
                    IdleAction::TransportClosed => {
                        runtime.shutdown_success().await;
                        return Ok(false);
                    },
                },
                IdleWait::Signal => {
                    drop(self.cancel_reservations("interrupted"));
                    runtime.shutdown_interrupted().await;
                    return Err(anyhow::Error::new(Interrupted));
                },
            }
        }
    }

    async fn handle_task(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        state: TaskRunState,
    ) -> anyhow::Result<bool> {
        match state {
            TaskRunState::Completed(outcome) => {
                self.last_task_id = Some(runtime.task_id.to_string());
                if !emit_idle(self.last_task_id.as_deref(), outcome_label(outcome))? {
                    runtime.shutdown_success().await;
                    return Ok(false);
                }
                Ok(true)
            },
            TaskRunState::NeverStarted(error) => {
                if !self.handle_never_started(prompt_id, &error)? {
                    runtime.shutdown_success().await;
                    return Ok(false);
                }
                Ok(true)
            },
            TaskRunState::Fatal(error) => {
                drop(emit(&fatal_error(prompt_id, &error)));
                runtime.shutdown_error().await;
                Err(error)
            },
            TaskRunState::TransportClosed => {
                runtime.shutdown_success().await;
                Ok(false)
            },
        }
    }

    async fn handle_task_with_pending(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        state: TaskRunState,
        pending: ActiveWait,
    ) -> anyhow::Result<bool> {
        match state {
            TaskRunState::Completed(outcome) => {
                self.last_task_id = Some(runtime.task_id.to_string());
                self.complete_task_with_pending(runtime, prompt_id, outcome, pending)
                    .await
            },
            TaskRunState::Fatal(error) => {
                drop(emit(&fatal_error(prompt_id, &error)));
                runtime.shutdown_error().await;
                Err(error)
            },
            TaskRunState::TransportClosed => {
                runtime.shutdown_success().await;
                Ok(false)
            },
            TaskRunState::NeverStarted(error) => {
                if !self.handle_never_started(prompt_id, &error)? {
                    runtime.shutdown_success().await;
                    return Ok(false);
                }
                self.apply_pending_after_optional(runtime, prompt_id, pending)
                    .await
            },
        }
    }

    async fn complete_task_with_pending(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        outcome: ServeTaskOutcome,
        pending: ActiveWait,
    ) -> anyhow::Result<bool> {
        let label = outcome_label(outcome);
        let last_task_id = self.last_task_id.clone();
        match pending {
            ActiveWait::Interrupt { keep_queue } => {
                if !keep_queue {
                    drop(self.cancel_queue("interrupted"));
                }
                drop(self.cancel_reservations("interrupted"));
                if !emit_idle(last_task_id.as_deref(), label)? {
                    runtime.shutdown_success().await;
                    return Ok(false);
                }
                Ok(true)
            },
            ActiveWait::Shutdown(reason) => {
                drop(self.cancel_queue(reason));
                drop(self.cancel_reservations(reason));
                drop(emit_idle(last_task_id.as_deref(), label));
                runtime.shutdown_success().await;
                Ok(false)
            },
            ActiveWait::Signal => {
                drop(self.cancel_queue("interrupted"));
                drop(self.cancel_reservations("interrupted"));
                drop(emit_idle(last_task_id.as_deref(), label));
                runtime.shutdown_interrupted().await;
                Err(anyhow::Error::new(Interrupted))
            },
            ActiveWait::ReadError(message) => {
                drop(emit(&serve_error(
                    "input_failed",
                    format!("failed to read serve input: {message}"),
                    true,
                    Some(prompt_id.to_string()),
                    None,
                )));
                drop(self.cancel_reservations("input_failed"));
                drop(emit_idle(last_task_id.as_deref(), label));
                runtime.shutdown_error().await;
                Err(anyhow::anyhow!("serve input failed: {message}"))
            },
            ActiveWait::TransportClosed
            | ActiveWait::Task(_)
            | ActiveWait::TaskWithPending { .. } => {
                runtime.shutdown_success().await;
                Ok(false)
            },
        }
    }

    async fn apply_pending_after_optional(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        pending: ActiveWait,
    ) -> anyhow::Result<bool> {
        match pending {
            ActiveWait::Interrupt { keep_queue } => {
                if !keep_queue {
                    drop(self.cancel_queue("interrupted"));
                }
                drop(self.cancel_reservations("interrupted"));
                Ok(true)
            },
            ActiveWait::Shutdown(reason) => {
                drop(self.cancel_queue(reason));
                drop(self.cancel_reservations(reason));
                runtime.shutdown_success().await;
                Ok(false)
            },
            ActiveWait::Signal => {
                drop(self.cancel_queue("interrupted"));
                drop(self.cancel_reservations("interrupted"));
                runtime.shutdown_interrupted().await;
                Err(anyhow::Error::new(Interrupted))
            },
            ActiveWait::ReadError(message) => {
                drop(emit(&serve_error(
                    "input_failed",
                    format!("failed to read serve input: {message}"),
                    true,
                    Some(prompt_id.to_string()),
                    None,
                )));
                drop(self.cancel_reservations("input_failed"));
                runtime.shutdown_error().await;
                Err(anyhow::anyhow!("serve input failed: {message}"))
            },
            ActiveWait::TransportClosed
            | ActiveWait::Task(_)
            | ActiveWait::TaskWithPending { .. } => {
                runtime.shutdown_success().await;
                Ok(false)
            },
        }
    }

    fn handle_never_started(&self, prompt_id: &str, error: &anyhow::Error) -> anyhow::Result<bool> {
        if !emit(&serve_error(
            "task_setup_failed",
            format!("{error:#}"),
            false,
            Some(prompt_id.to_string()),
            None,
        ))? {
            return Ok(false);
        }
        if !emit(&ServeFrame::PromptCancelled {
            id: prompt_id.to_string(),
            reason: "setup_failed".to_string(),
        })? {
            return Ok(false);
        }
        emit_idle(self.last_task_id.as_deref(), "error")
    }

    async fn handle_interrupt(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        keep_queue: bool,
    ) -> anyhow::Result<bool> {
        let state = runtime.finish_interrupted().await;
        if !self
            .finish_cancelled(runtime, prompt_id, state, "interrupted")
            .await?
        {
            runtime.shutdown_success().await;
            return Ok(false);
        }
        if !keep_queue {
            drop(self.cancel_queue("interrupted"));
        }
        if !self.cancel_reservations("interrupted")? {
            runtime.shutdown_success().await;
            return Ok(false);
        }
        if !emit_idle(self.last_task_id.as_deref(), "interrupted")? {
            runtime.shutdown_success().await;
            return Ok(false);
        }
        Ok(true)
    }

    async fn handle_shutdown(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        let state = runtime.finish_interrupted().await;
        if self
            .finish_cancelled(runtime, prompt_id, state, reason)
            .await?
        {
            drop(self.cancel_queue(reason));
            drop(self.cancel_reservations(reason));
            drop(emit_idle(self.last_task_id.as_deref(), "interrupted"));
        }
        runtime.shutdown_success().await;
        Ok(())
    }

    async fn handle_signal(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
    ) -> anyhow::Result<bool> {
        let state = runtime.finish_interrupted().await;
        drop(
            self.finish_cancelled(runtime, prompt_id, state, "interrupted")
                .await,
        );
        drop(self.cancel_queue("interrupted"));
        drop(self.cancel_reservations("interrupted"));
        drop(emit_idle(self.last_task_id.as_deref(), "interrupted"));
        runtime.shutdown_interrupted().await;
        Err(anyhow::Error::new(Interrupted))
    }

    async fn handle_read_error(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        message: &str,
    ) -> anyhow::Result<bool> {
        drop(emit(&serve_error(
            "input_failed",
            format!("failed to read serve input: {message}"),
            true,
            Some(prompt_id.to_string()),
            None,
        )));
        let state = runtime.finish_interrupted().await;
        drop(
            self.finish_cancelled(runtime, prompt_id, state, "input_failed")
                .await,
        );
        drop(self.cancel_reservations("input_failed"));
        runtime.shutdown_error().await;
        Err(anyhow::anyhow!("serve input failed: {message}"))
    }

    async fn handle_transport_closed(&self, runtime: &mut SessionRuntime) -> anyhow::Result<bool> {
        drop(runtime.finish_interrupted().await);
        runtime.shutdown_success().await;
        Ok(false)
    }

    async fn handle_idle_event(
        &mut self,
        runtime: &mut SessionRuntime,
        event: AdmissionEvent,
    ) -> anyhow::Result<IdleAction> {
        match event {
            AdmissionEvent::Input(InputEvent::Parsed(parsed)) => {
                let ParsedInput { outcome, charge } = parsed;
                let action = self.handle_idle_frame(runtime, outcome).await?;
                drop(charge);
                Ok(action)
            },
            AdmissionEvent::Input(InputEvent::Eof) => {
                drop(self.cancel_reservations("eof"));
                drop(self.cancel_queue("eof"));
                runtime.shutdown_success().await;
                Ok(IdleAction::Exit)
            },
            AdmissionEvent::Input(InputEvent::ReadError(message)) => {
                self.handle_idle_read_error(runtime, &message).await
            },
            AdmissionEvent::Prepared(outcome) => {
                let queued_bytes = self.queue.bytes;
                let rejected =
                    self.admission
                        .apply_prepared(outcome, queued_bytes, &mut self.outstanding);
                if !emit_queue_full(rejected)? {
                    return Ok(IdleAction::TransportClosed);
                }
                self.commit_idle(runtime)
            },
        }
    }

    async fn handle_idle_frame(
        &mut self,
        runtime: &mut SessionRuntime,
        outcome: Result<ClientFrame, FrameError>,
    ) -> anyhow::Result<IdleAction> {
        match outcome {
            Ok(ClientFrame::Prompt(prompt)) => self.handle_idle_prompt(runtime, prompt),
            Ok(ClientFrame::Interrupt { .. }) => self.cancel_reservations_action("interrupted"),
            Ok(ClientFrame::Shutdown) => {
                drop(self.cancel_reservations("shutdown"));
                drop(self.cancel_queue("shutdown"));
                runtime.shutdown_success().await;
                Ok(IdleAction::Exit)
            },
            Err(error) => reject_frame_action(error),
        }
    }

    fn handle_idle_prompt(
        &mut self,
        runtime: &SessionRuntime,
        prompt: PromptInput,
    ) -> anyhow::Result<IdleAction> {
        let admitted = admit_prompt_frame(
            prompt,
            &mut self.admission,
            &self.queue,
            &mut self.outstanding,
        )?;
        if admitted {
            self.commit_idle(runtime)
        } else {
            Ok(IdleAction::TransportClosed)
        }
    }

    fn cancel_reservations_action(&mut self, reason: &str) -> anyhow::Result<IdleAction> {
        if self.cancel_reservations(reason)? {
            Ok(IdleAction::Continue)
        } else {
            Ok(IdleAction::TransportClosed)
        }
    }

    fn commit_idle(&mut self, runtime: &SessionRuntime) -> anyhow::Result<IdleAction> {
        loop {
            let prior_parts = if self.admission.head_needs_budget() {
                runtime.request_image_parts()
            } else {
                Vec::new()
            };
            let prior: Vec<&ImagePart> = prior_parts.iter().collect();
            match self.admission.resolve_head(&prior, &mut self.outstanding) {
                ResolvedHead::Wait => return Ok(IdleAction::Continue),
                ResolvedHead::Rejected { id, message } => {
                    if !emit(&serve_error(
                        "invalid_image",
                        message,
                        false,
                        Some(id),
                        None,
                    ))? {
                        return Ok(IdleAction::TransportClosed);
                    }
                },
                ResolvedHead::Accepted {
                    id,
                    content,
                    images,
                } => {
                    if !emit(&ServeFrame::PromptAccepted { id: id.clone() })? {
                        return Ok(IdleAction::TransportClosed);
                    }
                    self.pending_start = Some(QueuedPrompt::new(id, content, images));
                    return Ok(IdleAction::StartTask);
                },
            }
        }
    }

    fn cancel_reservations(&mut self, reason: &str) -> anyhow::Result<bool> {
        let ids = self.admission.cancel_all(&mut self.outstanding);
        for id in ids {
            if !emit(&ServeFrame::PromptCancelled {
                id,
                reason: reason.to_string(),
            })? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn handle_idle_read_error(
        &mut self,
        runtime: &mut SessionRuntime,
        message: &str,
    ) -> anyhow::Result<IdleAction> {
        drop(emit(&serve_error(
            "input_failed",
            format!("failed to read serve input: {message}"),
            true,
            None,
            None,
        )));
        drop(self.cancel_reservations("input_failed"));
        runtime.shutdown_error().await;
        Err(anyhow::anyhow!("serve input failed: {message}"))
    }

    fn cancel_queue(&mut self, reason: &str) -> anyhow::Result<()> {
        for prompt in self.queue.drain() {
            self.outstanding.remove(&prompt.id);
            write_frame(&ServeFrame::PromptCancelled {
                id: prompt.id,
                reason: reason.to_string(),
            })?;
        }
        Ok(())
    }

    async fn finish_cancelled(
        &mut self,
        runtime: &mut SessionRuntime,
        prompt_id: &str,
        state: TaskRunState,
        reason: &str,
    ) -> anyhow::Result<bool> {
        match state {
            TaskRunState::Completed(_) => {
                self.last_task_id = Some(runtime.task_id.to_string());
                Ok(true)
            },
            TaskRunState::NeverStarted(_) => {
                if !emit(&ServeFrame::PromptCancelled {
                    id: prompt_id.to_string(),
                    reason: reason.to_string(),
                })? {
                    return Ok(false);
                }
                Ok(true)
            },
            TaskRunState::Fatal(error) => {
                drop(emit(&fatal_error(prompt_id, &error)));
                runtime.shutdown_error().await;
                Err(error)
            },
            TaskRunState::TransportClosed => Ok(false),
        }
    }
}

/// Run the serve control loop for a prepared runtime.
pub async fn run(runtime: &mut SessionRuntime, resumed: bool) -> anyhow::Result<()> {
    let images = Arc::new(runtime.prompt_image_validator());
    let mut state = match ServeLoop::new(images) {
        Ok(state) => state,
        Err(error) => {
            drop(emit_startup_error(&error));
            return Err(error);
        },
    };
    let mut features = vec!["prompt_queue", "keep_queue", "prompt_cancelled"];
    if state.admission.validator().supports_images() {
        features.push("image_attachments");
    }
    let ready = ServeFrame::Ready {
        protocol: PROTOCOL,
        version: VERSION,
        session_id: runtime.session.id.to_string(),
        resumed,
        cwd: runtime.prepared.current_dir.clone(),
        features,
    };
    if !emit(&ready)? {
        return Ok(());
    }

    loop {
        match state.step(runtime).await {
            Ok(true) => {},
            Ok(false) => return Ok(()),
            Err(error) => {
                runtime.shutdown_error().await;
                return Err(error);
            },
        }
    }
}

/// Emit a startup failure when stdout still accepts frames.
pub fn emit_startup_error(error: &anyhow::Error) -> anyhow::Result<()> {
    write_frame(&ServeFrame::ServeError {
        code: "startup_failed",
        message: format!("{error:#}"),
        fatal: true,
        prompt_id: None,
        request_type: None,
    })
}

struct ActiveInputs<'a> {
    inbound: &'a InputReceiver,
    signals: &'a mut InterruptListeners,
    queue: &'a mut PromptQueue,
    outstanding: &'a mut HashSet<String>,
    admission: &'a mut Admission,
    input_events: &'a mut UnboundedReceiver<InputEvent>,
    prepared_events: &'a mut Receiver<PrepareOutcome>,
    base_images: &'a [ImagePart],
}

async fn wait_active(
    runtime: &mut SessionRuntime,
    prompt_id: &str,
    content: String,
    images: Vec<ImagePart>,
    inputs: ActiveInputs<'_>,
) -> anyhow::Result<ActiveWait> {
    let ActiveInputs {
        inbound,
        signals,
        queue,
        outstanding,
        admission,
        input_events,
        prepared_events,
        base_images,
    } = inputs;
    let control = Arc::new(ActiveTaskControl::new());
    let task = runtime.run_task(prompt_id, content, images, Arc::clone(&control));
    tokio::pin!(task);
    let mut pending: Option<ActiveWait> = None;
    loop {
        tokio::select! {
            biased;
            state = &mut task => {
                return Ok(match pending {
                    Some(pending) => ActiveWait::TaskWithPending {
                        state,
                        pending: Box::new(pending),
                    },
                    None => ActiveWait::Task(state),
                });
            }
            event = next_event(input_events, prepared_events), if pending.is_none() => {
                if let Some(event) = handle_active_event(
                    event,
                    admission,
                    queue,
                    outstanding,
                    base_images,
                )? {
                    admission.advance_epoch();
                    if control.in_optional() {
                        control.cancel();
                        pending = Some(event);
                    } else {
                        return Ok(event);
                    }
                }
            }
            frame = inbound.recv(), if pending.is_none() => {
                route_inbound(frame, admission);
            }
            () = signals.wait(), if pending.is_none() => {
                let event = ActiveWait::Signal;
                admission.advance_epoch();
                if control.in_optional() {
                    control.cancel();
                    pending = Some(event);
                } else {
                    return Ok(event);
                }
            }
        }
    }
}

async fn wait_idle(
    inbound: &InputReceiver,
    input_events: &mut UnboundedReceiver<InputEvent>,
    prepared_events: &mut Receiver<PrepareOutcome>,
    signals: &mut InterruptListeners,
) -> IdleWait {
    tokio::select! {
        biased;
        event = next_event(input_events, prepared_events) => IdleWait::Admission(event),
        frame = inbound.recv() => IdleWait::Input(frame),
        () = signals.wait() => IdleWait::Signal,
    }
}

fn route_inbound(inbound: Inbound, admission: &Admission) {
    let job = match inbound {
        Inbound::Line(line) => ParserJob::Line(line),
        Inbound::Eof => ParserJob::Eof,
        Inbound::ReadError(message) => ParserJob::ReadError(message),
    };
    if let Err(message) = admission.submit(job) {
        admission.input_error(message);
    }
}

fn handle_active_event(
    event: AdmissionEvent,
    admission: &mut Admission,
    queue: &mut PromptQueue,
    outstanding: &mut HashSet<String>,
    base_images: &[ImagePart],
) -> anyhow::Result<Option<ActiveWait>> {
    match event {
        AdmissionEvent::Input(InputEvent::Parsed(parsed)) => {
            let ParsedInput { outcome, charge } = parsed;
            let wait = handle_active_frame(outcome, admission, queue, outstanding, base_images)?;
            drop(charge);
            Ok(wait)
        },
        AdmissionEvent::Input(InputEvent::Eof) => Ok(Some(ActiveWait::Shutdown("eof"))),
        AdmissionEvent::Input(InputEvent::ReadError(message)) => {
            Ok(Some(ActiveWait::ReadError(message)))
        },
        AdmissionEvent::Prepared(outcome) => {
            let queued_bytes = queue.bytes;
            let rejected = admission.apply_prepared(outcome, queued_bytes, outstanding);
            if !emit_queue_full(rejected)? {
                return Ok(Some(ActiveWait::TransportClosed));
            }
            if !commit_active_admissions(admission, queue, outstanding, base_images)? {
                return Ok(Some(ActiveWait::TransportClosed));
            }
            Ok(None)
        },
    }
}

fn handle_active_frame(
    outcome: Result<ClientFrame, FrameError>,
    admission: &mut Admission,
    queue: &mut PromptQueue,
    outstanding: &mut HashSet<String>,
    base_images: &[ImagePart],
) -> anyhow::Result<Option<ActiveWait>> {
    match outcome {
        Ok(ClientFrame::Prompt(prompt)) => {
            admit_active_prompt(prompt, admission, queue, outstanding, base_images)
        },
        Ok(ClientFrame::Interrupt { keep_queue }) => Ok(Some(ActiveWait::Interrupt { keep_queue })),
        Ok(ClientFrame::Shutdown) => Ok(Some(ActiveWait::Shutdown("shutdown"))),
        Err(error) => reject_active_frame(error),
    }
}

fn admit_active_prompt(
    prompt: PromptInput,
    admission: &mut Admission,
    queue: &mut PromptQueue,
    outstanding: &mut HashSet<String>,
    base_images: &[ImagePart],
) -> anyhow::Result<Option<ActiveWait>> {
    if !admit_prompt_frame(prompt, admission, queue, outstanding)? {
        return Ok(Some(ActiveWait::TransportClosed));
    }
    if !commit_active_admissions(admission, queue, outstanding, base_images)? {
        return Ok(Some(ActiveWait::TransportClosed));
    }
    Ok(None)
}

fn reject_active_frame(error: FrameError) -> anyhow::Result<Option<ActiveWait>> {
    if reject_frame(error)? {
        Ok(None)
    } else {
        Ok(Some(ActiveWait::TransportClosed))
    }
}

fn reject_frame_action(error: FrameError) -> anyhow::Result<IdleAction> {
    if reject_frame(error)? {
        Ok(IdleAction::Continue)
    } else {
        Ok(IdleAction::TransportClosed)
    }
}

fn admit_prompt_frame(
    prompt: PromptInput,
    admission: &mut Admission,
    queue: &PromptQueue,
    outstanding: &mut HashSet<String>,
) -> anyhow::Result<bool> {
    if outstanding.contains(&prompt.id) {
        return reject_duplicate(prompt.id);
    }
    if let Err(message) = admission.validator().check_request(&prompt.images) {
        return reject_image(prompt.id, message);
    }
    let initial_bytes = prompt_payload_bytes(&prompt.content, &prompt.images);
    let id = prompt.id.clone();
    match admission.reserve(
        prompt,
        initial_bytes,
        queue.prompts.len(),
        queue.bytes,
        outstanding,
    ) {
        ReserveOutcome::Reserved => Ok(true),
        ReserveOutcome::QueueFull => emit(&serve_error(
            "queue_full",
            "the prompt queue is full".to_string(),
            false,
            Some(id),
            None,
        )),
    }
}

fn prompt_payload_bytes(content: &str, sources: &[PromptImageSource]) -> usize {
    let image_bytes = sources.iter().fold(0usize, |total, source| match source {
        PromptImageSource::Base64 { data_base64, .. } => total.saturating_add(data_base64.len()),
        PromptImageSource::Path { .. } | PromptImageSource::Blob { .. } => total,
    });
    content.len().saturating_add(image_bytes)
}

fn build_prior<'a>(base_images: &'a [ImagePart], queue: &'a PromptQueue) -> Vec<&'a ImagePart> {
    let mut prior: Vec<&ImagePart> = base_images.iter().collect();
    for prompt in &queue.prompts {
        prior.extend(prompt.images.iter());
    }
    prior
}

fn commit_active_admissions(
    admission: &mut Admission,
    queue: &mut PromptQueue,
    outstanding: &mut HashSet<String>,
    base_images: &[ImagePart],
) -> anyhow::Result<bool> {
    loop {
        let prior = build_prior(base_images, queue);
        match admission.resolve_head(&prior, outstanding) {
            ResolvedHead::Wait => return Ok(true),
            ResolvedHead::Rejected { id, message } => {
                drop(prior);
                if !reject_image(id, message)? {
                    return Ok(false);
                }
            },
            ResolvedHead::Accepted {
                id,
                content,
                images,
            } => {
                drop(prior);
                if !enqueue_accepted_prompt(queue, outstanding, id, content, images)? {
                    return Ok(false);
                }
            },
        }
    }
}

fn enqueue_accepted_prompt(
    queue: &mut PromptQueue,
    outstanding: &mut HashSet<String>,
    id: String,
    content: String,
    images: Vec<ImagePart>,
) -> anyhow::Result<bool> {
    let prompt = QueuedPrompt::new(id, content, images);
    let id = prompt.id.clone();
    match queue.push(prompt) {
        Ok(position) => {
            if !emit(&ServeFrame::PromptAccepted { id: id.clone() })? {
                return Ok(false);
            }
            emit(&ServeFrame::Queued {
                id,
                position,
                queue_depth: queue.prompts.len(),
            })
        },
        Err(prompt) => {
            outstanding.remove(&prompt.id);
            emit(&serve_error(
                "queue_full",
                "the prompt queue is full".to_string(),
                false,
                Some(prompt.id),
                None,
            ))
        },
    }
}

fn reject_duplicate(id: String) -> anyhow::Result<bool> {
    emit(&serve_error(
        "duplicate_prompt_id",
        format!("prompt id '{id}' is already outstanding"),
        false,
        Some(id),
        None,
    ))
}

fn reject_image(id: String, message: String) -> anyhow::Result<bool> {
    emit(&serve_error(
        "invalid_image",
        message,
        false,
        Some(id),
        None,
    ))
}

fn reject_frame(error: FrameError) -> anyhow::Result<bool> {
    let FrameError {
        code,
        message,
        prompt_id,
        request_type,
    } = error;
    emit(&serve_error(code, message, false, prompt_id, request_type))
}

fn emit_queue_full(ids: Vec<String>) -> anyhow::Result<bool> {
    for id in ids {
        if !emit(&serve_error(
            "queue_full",
            "the prompt queue is full".to_string(),
            false,
            Some(id),
            None,
        ))? {
            return Ok(false);
        }
    }
    Ok(true)
}

const fn outcome_label(outcome: ServeTaskOutcome) -> &'static str {
    match outcome {
        ServeTaskOutcome::Success => "success",
        ServeTaskOutcome::Error => "error",
        ServeTaskOutcome::Interrupted => "interrupted",
    }
}

fn fatal_error(prompt_id: &str, error: &anyhow::Error) -> ServeFrame {
    serve_error(
        "fatal",
        format!("{error:#}"),
        true,
        Some(prompt_id.to_string()),
        None,
    )
}

fn parse_frame(line: &str) -> Result<ClientFrame, FrameError> {
    let value: Value = serde_json::from_str(line).map_err(|error| FrameError {
        code: "invalid_json",
        message: error.to_string(),
        prompt_id: None,
        request_type: None,
    })?;
    let Some(object) = value.as_object() else {
        return Err(FrameError {
            code: "invalid_frame",
            message: "frame must be a JSON object".to_string(),
            prompt_id: None,
            request_type: None,
        });
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Err(FrameError {
            code: "invalid_frame",
            message: "frame is missing a string 'type' field".to_string(),
            prompt_id: None,
            request_type: None,
        });
    };
    match kind {
        "prompt" => parse_prompt(object),
        "interrupt" => {
            let keep_queue = match object.get("keep_queue") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => {
                    return Err(FrameError {
                        code: "invalid_frame",
                        message: "interrupt.keep_queue must be a boolean".to_string(),
                        prompt_id: None,
                        request_type: Some("interrupt".to_string()),
                    });
                },
            };
            Ok(ClientFrame::Interrupt { keep_queue })
        },
        "shutdown" => Ok(ClientFrame::Shutdown),
        other => Err(FrameError {
            code: "unsupported_frame",
            message: format!("unsupported frame type '{other}'"),
            prompt_id: None,
            request_type: Some(other.to_string()),
        }),
    }
}

fn parse_prompt(object: &serde_json::Map<String, Value>) -> Result<ClientFrame, FrameError> {
    let Some(id) = object.get("id").and_then(Value::as_str) else {
        return Err(prompt_error(
            "prompt frame is missing a string 'id' field".to_string(),
            None,
        ));
    };
    if id.is_empty() || id.len() > MAX_PROMPT_ID_BYTES {
        return Err(prompt_error(
            format!("prompt id must be 1..={MAX_PROMPT_ID_BYTES} bytes"),
            None,
        ));
    }
    let prompt_id = id.to_string();
    let Some(content) = object.get("content").and_then(Value::as_str) else {
        return Err(prompt_error(
            "prompt frame is missing a string 'content' field".to_string(),
            Some(prompt_id),
        ));
    };
    if content.trim().is_empty() {
        return Err(prompt_error(
            "prompt content must not be empty".to_string(),
            Some(prompt_id),
        ));
    }
    if content.len() > MAX_PROMPT_BYTES {
        return Err(prompt_error(
            format!("prompt content exceeds {MAX_PROMPT_BYTES} bytes"),
            Some(prompt_id),
        ));
    }
    let images = parse_prompt_images(object.get("images")).map_err(|mut error| {
        error.prompt_id = Some(prompt_id);
        error
    })?;
    Ok(ClientFrame::Prompt(PromptInput {
        id: id.to_string(),
        content: content.to_string(),
        images,
    }))
}

fn parse_prompt_images(value: Option<&Value>) -> Result<Vec<PromptImageSource>, FrameError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(array) = value.as_array() else {
        return Err(image_error("prompt images must be an array".to_string()));
    };
    if array.len() > MAX_PROMPT_IMAGES {
        return Err(image_error(format!(
            "prompt contains more than {MAX_PROMPT_IMAGES} images"
        )));
    }
    array
        .iter()
        .enumerate()
        .map(|(index, value)| parse_prompt_image(index, value))
        .collect()
}

fn parse_prompt_image(index: usize, value: &Value) -> Result<PromptImageSource, FrameError> {
    let number = index + 1;
    let Some(object) = value.as_object() else {
        return Err(image_error(format!(
            "prompt image {number} must be an object"
        )));
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Err(image_error(format!(
            "prompt image {number} is missing a string 'type' field"
        )));
    };
    let media_type = parse_image_media_type(object, number)?;
    match kind {
        "path" => parse_path_image(object, number, media_type),
        "base64" => parse_base64_image(object, number, media_type),
        "blob" => parse_blob_image(object, number, media_type),
        other => Err(image_error(format!(
            "prompt image {number} has unsupported type '{other}'; expected path, base64, or blob"
        ))),
    }
}

fn parse_path_image(
    object: &serde_json::Map<String, Value>,
    number: usize,
    media_type: Option<String>,
) -> Result<PromptImageSource, FrameError> {
    let Some(path) = object.get("path").and_then(Value::as_str) else {
        return Err(image_error(format!(
            "prompt image {number} is missing a string 'path' field"
        )));
    };
    if path.is_empty() || path.len() > MAX_IMAGE_PATH_BYTES {
        return Err(image_error(format!(
            "prompt image {number} path must be 1..={MAX_IMAGE_PATH_BYTES} bytes"
        )));
    }
    if !Path::new(path).is_absolute() {
        return Err(image_error(format!(
            "prompt image {number} path must be absolute: '{path}'"
        )));
    }
    Ok(PromptImageSource::Path {
        path: path.to_string(),
        media_type,
    })
}

fn parse_base64_image(
    object: &serde_json::Map<String, Value>,
    number: usize,
    media_type: Option<String>,
) -> Result<PromptImageSource, FrameError> {
    let Some(data_base64) = object.get("data_base64").and_then(Value::as_str) else {
        return Err(image_error(format!(
            "prompt image {number} is missing a string 'data_base64' field"
        )));
    };
    if data_base64.is_empty() {
        return Err(image_error(format!(
            "prompt image {number} has empty base64 data"
        )));
    }
    Ok(PromptImageSource::Base64 {
        data_base64: data_base64.to_string(),
        media_type,
    })
}

fn parse_blob_image(
    object: &serde_json::Map<String, Value>,
    number: usize,
    media_type: Option<String>,
) -> Result<PromptImageSource, FrameError> {
    let Some(content_id) = object.get("content_id").and_then(Value::as_str) else {
        return Err(image_error(format!(
            "prompt image {number} is missing a string 'content_id' field"
        )));
    };
    if content_id.len() != 64 {
        return Err(image_error(format!(
            "prompt image {number} content_id must be a 64-character lowercase SHA-256 digest"
        )));
    }
    Ok(PromptImageSource::Blob {
        content_id: content_id.to_string(),
        media_type,
    })
}

fn parse_image_media_type(
    object: &serde_json::Map<String, Value>,
    number: usize,
) -> Result<Option<String>, FrameError> {
    match object.get("media_type") {
        None => Ok(None),
        Some(Value::String(value)) if !value.is_empty() && value.len() <= MAX_MEDIA_TYPE_BYTES => {
            Ok(Some(value.clone()))
        },
        Some(Value::String(_)) => Err(image_error(format!(
            "prompt image {number} media_type must be 1..={MAX_MEDIA_TYPE_BYTES} bytes"
        ))),
        Some(_) => Err(image_error(format!(
            "prompt image {number} media_type must be a string"
        ))),
    }
}

fn prompt_error(message: String, prompt_id: Option<String>) -> FrameError {
    FrameError {
        code: "invalid_prompt",
        message,
        prompt_id,
        request_type: Some("prompt".to_string()),
    }
}

fn image_error(message: String) -> FrameError {
    FrameError {
        code: "invalid_image",
        message,
        prompt_id: None,
        request_type: Some("prompt".to_string()),
    }
}

const fn serve_error(
    code: &'static str,
    message: String,
    fatal: bool,
    prompt_id: Option<String>,
    request_type: Option<String>,
) -> ServeFrame {
    ServeFrame::ServeError {
        code,
        message,
        fatal,
        prompt_id,
        request_type,
    }
}

fn emit(frame: &ServeFrame) -> anyhow::Result<bool> {
    match write_frame(frame) {
        Ok(()) => Ok(true),
        Err(error) if CliOutputSink::is_closed_output(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn emit_idle(last_task_id: Option<&str>, outcome: &'static str) -> anyhow::Result<bool> {
    emit(&ServeFrame::Idle {
        last_task_id: last_task_id.map(ToOwned::to_owned),
        outcome,
    })
}

fn write_frame(frame: &ServeFrame) -> anyhow::Result<()> {
    let json = serde_json::to_string(frame).context("failed to serialize serve frame")?;
    CliOutputSink::write_stream_record(&json)
}
