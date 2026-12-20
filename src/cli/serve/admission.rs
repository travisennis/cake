//! Off-loop parsing and image preparation for `cake serve` prompt admission.
//!
//! Frames are parsed on one dedicated thread in arrival order. Prompt image
//! preparation runs on a small fixed pool of detached worker threads, and the
//! serve loop applies budget planning and queue commits in FIFO admission
//! order. Reserved admissions share the accepted queue's prompt and payload
//! bounds until they are accepted, rejected, or cancelled.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver as StdReceiver, Sender as StdSender};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Context;
use tokio::sync::mpsc::{
    Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, unbounded_channel,
};

use crate::cli::serve::ingress::{InputCharge, RawLine};
use crate::cli::serve::{
    ClientFrame, FrameError, MAX_QUEUED_BYTES, MAX_QUEUED_PROMPTS, PromptInput, parse_frame,
};
use crate::clients::{PromptImageSource, PromptImageValidator};
use crate::types::ImagePart;

const IMAGE_WORKERS: usize = 2;

/// One ordered item handed to the parser thread.
pub(super) enum ParserJob {
    /// A raw stdin line plus its raw-ingress charge.
    Line(RawLine),
    /// End of stdin, ordered after every line already read.
    Eof,
    /// A fatal stdin read failure, ordered after every line already read.
    ReadError(String),
}

/// One ordered input event produced by the parser thread.
pub(super) enum InputEvent {
    /// A parsed line; its raw-ingress charge lives until the loop consumes it.
    Parsed(ParsedInput),
    /// End of stdin reached in stream order.
    Eof,
    /// A fatal stdin read failure reached in stream order.
    ReadError(String),
}

/// A parsed line paired with the raw-ingress charge it still holds.
pub(super) struct ParsedInput {
    /// The parsed client frame or its rejection.
    pub(super) outcome: Result<ClientFrame, FrameError>,
    /// The raw-ingress charge for the line, released when this value drops.
    pub(super) charge: InputCharge,
}

/// The outcome of one preparation job, tagged with its reservation.
pub(super) struct PrepareOutcome {
    /// The reservation token that requested the work.
    token: u64,
    /// The cancellation epoch the job was started in.
    epoch: u64,
    /// Prepared inline images or a human-readable rejection reason.
    result: Result<Vec<ImagePart>, String>,
}

/// One event the serve loop may process without polling a client frame.
pub(super) enum AdmissionEvent {
    /// An ordered input event from the parser stage.
    Input(InputEvent),
    /// A completed image preparation result from a worker.
    Prepared(PrepareOutcome),
}

struct PrepareJob {
    token: u64,
    epoch: u64,
    sources: Vec<PromptImageSource>,
    validator: Arc<PromptImageValidator>,
}

/// One reserved prompt waiting for preparation and FIFO admission.
struct Reservation {
    /// Internal identity that survives prompt ID reuse.
    token: u64,
    /// The client-provided prompt ID.
    id: String,
    /// The prompt text, carried until acceptance.
    content: String,
    /// Current admission state.
    state: ReservationState,
    /// Payload bytes currently charged against the shared bound.
    bytes: usize,
}

/// The preparation state of one reserved prompt.
enum ReservationState {
    /// Image preparation is still running on a worker.
    Preparing,
    /// Images are prepared and the prompt awaits FIFO planning and commit.
    Prepared(Vec<ImagePart>),
    /// Preparation failed with a human-readable rejection reason.
    Failed(String),
}

/// The result of resolving the head reservation for acceptance.
pub(super) enum ResolvedHead {
    /// The head is empty or still preparing; no later prompt may commit.
    Wait,
    /// The head was rejected before acceptance and removed.
    Rejected {
        /// The rejected prompt ID.
        id: String,
        /// The rejection message.
        message: String,
    },
    /// The head passed ordered planning and was accepted and removed.
    Accepted {
        /// The accepted prompt ID.
        id: String,
        /// The accepted prompt text.
        content: String,
        /// The accepted inline images.
        images: Vec<ImagePart>,
    },
}

/// Whether a prompt reservation fit the shared pending budget.
pub(super) enum ReserveOutcome {
    /// The prompt received a reservation and its FIFO admission ticket.
    Reserved,
    /// The shared prompt or payload bound is already full.
    QueueFull,
}

/// The serve loop's admission state plus its detached worker threads.
pub(super) struct Admission {
    validator: Arc<PromptImageValidator>,
    pending: VecDeque<Reservation>,
    pending_bytes: usize,
    epoch: u64,
    next_token: u64,
    shared_epoch: Arc<AtomicU64>,
    parse_tx: StdSender<ParserJob>,
    prepare_tx: StdSender<PrepareJob>,
    input_tx: UnboundedSender<InputEvent>,
}

impl Admission {
    /// Start the parser and image worker threads for one serve owner.
    ///
    /// # Errors
    ///
    /// Returns an error when a parser or image worker thread cannot spawn.
    pub(super) fn new(
        validator: Arc<PromptImageValidator>,
    ) -> anyhow::Result<(
        Self,
        UnboundedReceiver<InputEvent>,
        Receiver<PrepareOutcome>,
    )> {
        let (parse_tx, parse_rx) = mpsc::channel();
        let (prepare_tx, prepare_rx) = mpsc::channel::<PrepareJob>();
        let (input_tx, input_rx) = unbounded_channel();
        let (prepared_tx, prepared_rx) = channel(1);
        let shared_epoch = Arc::new(AtomicU64::new(0));

        let parser_events = input_tx.clone();
        let parser = std::thread::Builder::new()
            .name("cake-serve-parse".to_string())
            .spawn(move || parse_loop(parse_rx, &parser_events))
            .context("failed to start the serve parser worker")?;
        drop(parser);

        let prepare_rx = Arc::new(Mutex::new(prepare_rx));
        for index in 0..IMAGE_WORKERS {
            let receiver = Arc::clone(&prepare_rx);
            let events = prepared_tx.clone();
            let epoch = Arc::clone(&shared_epoch);
            let worker = std::thread::Builder::new()
                .name(format!("cake-serve-image-{index}"))
                .spawn(move || prepare_loop(&receiver, &events, &epoch))
                .context("failed to start the serve image worker")?;
            drop(worker);
        }
        drop(prepared_tx);

        Ok((
            Self {
                validator,
                pending: VecDeque::new(),
                pending_bytes: 0,
                epoch: 0,
                next_token: 0,
                shared_epoch,
                parse_tx,
                prepare_tx,
                input_tx,
            },
            input_rx,
            prepared_rx,
        ))
    }

    /// Queue one ordered parser job; fails only if the parser worker is gone.
    pub(super) fn submit(&self, job: ParserJob) -> Result<(), String> {
        self.parse_tx
            .send(job)
            .map_err(|error| format!("the serve input parser is unavailable: {error}"))
    }

    /// Report an input failure through the ordered input event stream.
    pub(super) fn input_error(&self, message: String) {
        drop(self.input_tx.send(InputEvent::ReadError(message)));
    }

    /// The owner's fixed image validator.
    pub(super) fn validator(&self) -> &PromptImageValidator {
        self.validator.as_ref()
    }

    /// Whether the head reservation needs a projected-request budget plan.
    pub(super) fn head_needs_budget(&self) -> bool {
        matches!(
            self.pending.front().map(|reservation| &reservation.state),
            Some(ReservationState::Prepared(images)) if !images.is_empty()
        )
    }

    /// Advance the cancellation epoch so older worker results are discarded.
    pub(super) fn advance_epoch(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.shared_epoch.store(self.epoch, Ordering::Release);
    }

    /// Reserve a prompt ID and FIFO admission ticket against the shared bound.
    pub(super) fn reserve(
        &mut self,
        prompt: PromptInput,
        initial_bytes: usize,
        queued_count: usize,
        queued_bytes: usize,
        outstanding: &mut HashSet<String>,
    ) -> ReserveOutcome {
        let prompt_count = self.pending.len().saturating_add(queued_count);
        let payload_bytes = queued_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(initial_bytes);
        if prompt_count >= MAX_QUEUED_PROMPTS || payload_bytes > MAX_QUEUED_BYTES {
            return ReserveOutcome::QueueFull;
        }

        let token = self.next_token;
        self.next_token = self.next_token.saturating_add(1);
        self.pending_bytes = self.pending_bytes.saturating_add(initial_bytes);
        let PromptInput {
            id,
            content,
            images,
        } = prompt;
        outstanding.insert(id.clone());
        let state = if images.is_empty() {
            ReservationState::Prepared(Vec::new())
        } else {
            match self.dispatch_prepare(token, images) {
                Ok(()) => ReservationState::Preparing,
                Err(message) => ReservationState::Failed(message),
            }
        };
        self.pending.push_back(Reservation {
            token,
            id,
            content,
            state,
            bytes: initial_bytes,
        });
        ReserveOutcome::Reserved
    }

    /// Apply one completed image preparation result to its reservation.
    ///
    /// Returns prompt IDs rejected with `queue_full` after ordered charge
    /// enforcement; they are already removed from the pending set.
    pub(super) fn apply_prepared(
        &mut self,
        outcome: PrepareOutcome,
        queued_bytes: usize,
        outstanding: &mut HashSet<String>,
    ) -> Vec<String> {
        let PrepareOutcome {
            token,
            epoch,
            result,
        } = outcome;
        if epoch != self.epoch {
            return Vec::new();
        }
        let Some(index) = self
            .pending
            .iter()
            .position(|reservation| reservation.token == token)
        else {
            return Vec::new();
        };
        match result {
            Err(message) => {
                if let Some(reservation) = self.pending.get_mut(index) {
                    reservation.state = ReservationState::Failed(message);
                }
                Vec::new()
            },
            Ok(images) => self.apply_prepared_images(index, images, queued_bytes, outstanding),
        }
    }

    /// Resolve the FIFO head reservation when it is ready.
    ///
    /// A later reservation is never resolved while an earlier reservation is
    /// still preparing, and a prepared head is planned against `prior` before
    /// acceptance.
    pub(super) fn resolve_head(
        &mut self,
        prior: &[&ImagePart],
        outstanding: &mut HashSet<String>,
    ) -> ResolvedHead {
        let rejection = {
            let Some(head) = self.pending.front() else {
                return ResolvedHead::Wait;
            };
            match &head.state {
                ReservationState::Preparing => return ResolvedHead::Wait,
                ReservationState::Failed(message) => Some(message.clone()),
                ReservationState::Prepared(images) => {
                    self.validator.check_budget(prior, images).err()
                },
            }
        };
        if let Some(message) = rejection {
            let Some(reservation) = self.remove_reservation(0, outstanding) else {
                return ResolvedHead::Wait;
            };
            return ResolvedHead::Rejected {
                id: reservation.id,
                message,
            };
        }
        let Some(reservation) = self.take_head() else {
            return ResolvedHead::Wait;
        };
        let Reservation {
            id, content, state, ..
        } = reservation;
        match state {
            ReservationState::Prepared(images) => ResolvedHead::Accepted {
                id,
                content,
                images,
            },
            ReservationState::Failed(message) => ResolvedHead::Rejected { id, message },
            ReservationState::Preparing => ResolvedHead::Wait,
        }
    }

    /// Advance the epoch and cancel every reserved admission in FIFO order.
    pub(super) fn cancel_all(&mut self, outstanding: &mut HashSet<String>) -> Vec<String> {
        self.advance_epoch();
        self.pending_bytes = 0;
        let reservations = std::mem::take(&mut self.pending);
        reservations
            .into_iter()
            .map(|reservation| {
                outstanding.remove(&reservation.id);
                reservation.id
            })
            .collect()
    }

    fn dispatch_prepare(&self, token: u64, sources: Vec<PromptImageSource>) -> Result<(), String> {
        let job = PrepareJob {
            token,
            epoch: self.epoch,
            sources,
            validator: Arc::clone(&self.validator),
        };
        self.prepare_tx
            .send(job)
            .map_err(|error| format!("image preparation is unavailable: {error}"))
    }

    fn apply_prepared_images(
        &mut self,
        index: usize,
        images: Vec<ImagePart>,
        queued_bytes: usize,
        outstanding: &mut HashSet<String>,
    ) -> Vec<String> {
        let image_bytes = images.iter().fold(0usize, |total, image| {
            total.saturating_add(image.data_base64.len())
        });
        let Some(reservation) = self.pending.get(index) else {
            return Vec::new();
        };
        let new_bytes = reservation.content.len().saturating_add(image_bytes);
        let earlier_pending = self
            .pending
            .iter()
            .take(index)
            .fold(0usize, |total, entry| total.saturating_add(entry.bytes));
        if queued_bytes
            .saturating_add(earlier_pending)
            .saturating_add(new_bytes)
            > MAX_QUEUED_BYTES
        {
            let Some(rejected) = self.remove_reservation(index, outstanding) else {
                return Vec::new();
            };
            return vec![rejected.id];
        }
        let old_bytes = reservation.bytes;
        let Some(reservation) = self.pending.get_mut(index) else {
            return Vec::new();
        };
        reservation.bytes = new_bytes;
        reservation.state = ReservationState::Prepared(images);
        self.pending_bytes = self
            .pending_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.evict_over_budget(queued_bytes, outstanding)
    }

    fn evict_over_budget(
        &mut self,
        queued_bytes: usize,
        outstanding: &mut HashSet<String>,
    ) -> Vec<String> {
        let mut rejected = Vec::new();
        while queued_bytes.saturating_add(self.pending_bytes) > MAX_QUEUED_BYTES {
            let Some(reservation) = self.pending.pop_back() else {
                break;
            };
            self.pending_bytes = self.pending_bytes.saturating_sub(reservation.bytes);
            outstanding.remove(&reservation.id);
            rejected.push(reservation.id);
        }
        rejected
    }

    fn remove_reservation(
        &mut self,
        index: usize,
        outstanding: &mut HashSet<String>,
    ) -> Option<Reservation> {
        let reservation = self.pending.remove(index)?;
        self.pending_bytes = self.pending_bytes.saturating_sub(reservation.bytes);
        outstanding.remove(&reservation.id);
        Some(reservation)
    }

    fn take_head(&mut self) -> Option<Reservation> {
        let reservation = self.pending.pop_front()?;
        self.pending_bytes = self.pending_bytes.saturating_sub(reservation.bytes);
        Some(reservation)
    }
}

/// Wait for the next ordered input event or prepared image result.
pub(super) async fn next_event(
    input: &mut UnboundedReceiver<InputEvent>,
    prepared: &mut Receiver<PrepareOutcome>,
) -> AdmissionEvent {
    tokio::select! {
        biased;
        event = input.recv() => event.map_or_else(
            || AdmissionEvent::Input(InputEvent::ReadError(
                "the serve input parser stopped".to_string(),
            )),
            AdmissionEvent::Input,
        ),
        event = prepared.recv() => event.map_or_else(
            || AdmissionEvent::Input(InputEvent::ReadError(
                "the serve image workers stopped".to_string(),
            )),
            AdmissionEvent::Prepared,
        ),
    }
}

fn parse_loop(rx: StdReceiver<ParserJob>, events: &UnboundedSender<InputEvent>) {
    for job in rx {
        let event = match job {
            ParserJob::Line(line) => {
                let (text, charge) = line.into_parts();
                let outcome = parse_frame(&text);
                drop(text);
                InputEvent::Parsed(ParsedInput { outcome, charge })
            },
            ParserJob::Eof => InputEvent::Eof,
            ParserJob::ReadError(message) => InputEvent::ReadError(message),
        };
        if events.send(event).is_err() {
            break;
        }
    }
}

fn prepare_loop(
    rx: &Arc<Mutex<StdReceiver<PrepareJob>>>,
    events: &Sender<PrepareOutcome>,
    epoch: &Arc<AtomicU64>,
) {
    loop {
        let job = {
            let receiver = rx.lock().unwrap_or_else(PoisonError::into_inner);
            receiver.recv()
        };
        let Ok(PrepareJob {
            token,
            epoch: job_epoch,
            sources,
            validator,
        }) = job
        else {
            break;
        };
        if job_epoch != epoch.load(Ordering::Acquire) {
            continue;
        }
        let result = validator.prepare(&sources);
        drop(sources);
        drop(validator);
        let outcome = PrepareOutcome {
            token,
            epoch: job_epoch,
            result,
        };
        if events.blocking_send(outcome).is_err() {
            break;
        }
    }
}
