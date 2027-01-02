//! Byte-bounded stdin ingress for `cake serve`.

use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_RAW_BYTES: usize = MAX_FRAME_BYTES;
const MAX_RAW_FRAMES: usize = 64;
const MIN_LINE_CAPACITY: usize = 8 * 1024;

pub(super) enum Inbound {
    Line(RawLine),
    Eof,
    ReadError(String),
}

pub(super) struct RawLine {
    text: String,
    charge: InputCharge,
}

impl RawLine {
    pub(super) fn into_parts(self) -> (String, InputCharge) {
        (self.text, self.charge)
    }
}

pub(super) struct InputReceiver {
    shared: Arc<InputShared>,
}

impl InputReceiver {
    pub(super) fn spawn() -> Self {
        let shared = Arc::new(InputShared::new());
        let receiver = Self {
            shared: Arc::clone(&shared),
        };
        let producer = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("cake-serve-stdin".to_string())
            .spawn(move || read_input(&producer));
        if let Err(error) = spawned {
            let _ = shared.push(Inbound::ReadError(format!(
                "failed to start the stdin reader: {error}"
            )));
            shared.mark_done();
        }
        receiver
    }

    #[cfg(test)]
    pub(super) fn detached() -> Self {
        Self {
            shared: Arc::new(InputShared::new()),
        }
    }

    pub(super) async fn recv(&self) -> Inbound {
        loop {
            let notified = self.shared.ready.notified();
            match self.shared.pop() {
                Pop::Frame(frame) => return frame,
                Pop::Done => return Inbound::Eof,
                Pop::Empty => {},
            }
            notified.await;
        }
    }
}

impl Drop for InputReceiver {
    fn drop(&mut self) {
        let frames = self.shared.abandon();
        drop(frames);
        self.shared.space.notify_all();
    }
}

pub(super) struct InputCharge {
    shared: Arc<InputShared>,
    bytes: usize,
    frames: usize,
}

impl InputCharge {
    fn acquire(shared: &Arc<InputShared>) -> Option<Self> {
        let mut state = shared.lock();
        loop {
            if state.abandoned {
                return None;
            }
            if state.live_frames < MAX_RAW_FRAMES && state.charged_bytes < MAX_RAW_BYTES {
                state.live_frames += 1;
                drop(state);
                return Some(Self {
                    shared: Arc::clone(shared),
                    bytes: 0,
                    frames: 1,
                });
            }
            state = shared
                .space
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn reserve(&mut self, bytes: usize) -> bool {
        let mut state = self.shared.lock();
        loop {
            if state.abandoned {
                return false;
            }
            if state.charged_bytes.saturating_add(bytes) <= MAX_RAW_BYTES {
                state.charged_bytes = state.charged_bytes.saturating_add(bytes);
                drop(state);
                self.bytes = self.bytes.saturating_add(bytes);
                return true;
            }
            state = self
                .shared
                .space
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn into_line(mut self, text: String) -> RawLine {
        let charge = Self {
            shared: Arc::clone(&self.shared),
            bytes: self.bytes,
            frames: self.frames,
        };
        self.bytes = 0;
        self.frames = 0;
        RawLine { text, charge }
    }
}

impl Drop for InputCharge {
    fn drop(&mut self) {
        if self.bytes == 0 && self.frames == 0 {
            return;
        }
        let mut state = self.shared.lock();
        state.charged_bytes = state.charged_bytes.saturating_sub(self.bytes);
        state.live_frames = state.live_frames.saturating_sub(self.frames);
        drop(state);
        self.shared.space.notify_all();
    }
}

struct LineBuffer {
    bytes: Vec<u8>,
    charge: InputCharge,
}

impl LineBuffer {
    const fn new(charge: InputCharge) -> Self {
        Self {
            bytes: Vec::new(),
            charge,
        }
    }

    fn push_chunk(&mut self, chunk: &[u8]) -> bool {
        let needed = self.bytes.len().saturating_add(chunk.len());
        if needed > self.bytes.capacity() {
            let current = self.bytes.capacity();
            let grown = current.saturating_mul(2).max(needed).max(MIN_LINE_CAPACITY);
            let target = grown.min(MAX_FRAME_BYTES);
            if !self.charge.reserve(target.saturating_sub(current)) {
                return false;
            }
            self.bytes
                .reserve_exact(target.saturating_sub(self.bytes.len()));
        }
        self.bytes.extend_from_slice(chunk);
        true
    }

    fn trim_cr(&mut self) {
        if self.bytes.last() == Some(&b'\r') {
            self.bytes.pop();
        }
    }

    fn finish(self) -> Result<RawLine, String> {
        let Self { bytes, charge } = self;
        String::from_utf8(bytes).map_or_else(
            |_| Err("control frame is not valid UTF-8".to_string()),
            |text| Ok(charge.into_line(text)),
        )
    }
}

enum ReadFrame {
    Line(RawLine),
    Eof,
    Error(String),
    Abandoned,
}

fn read_input(shared: &Arc<InputShared>) {
    let mut reader = io::stdin().lock();
    loop {
        match read_frame(&mut reader, shared) {
            ReadFrame::Line(line) => {
                if !shared.push(Inbound::Line(line)) {
                    break;
                }
            },
            ReadFrame::Eof => {
                let _ = shared.push(Inbound::Eof);
                break;
            },
            ReadFrame::Error(message) => {
                let _ = shared.push(Inbound::ReadError(message));
                break;
            },
            ReadFrame::Abandoned => break,
        }
    }
    shared.mark_done();
}

fn read_frame(reader: &mut impl BufRead, shared: &Arc<InputShared>) -> ReadFrame {
    let Some(charge) = InputCharge::acquire(shared) else {
        return ReadFrame::Abandoned;
    };
    let mut line = LineBuffer::new(charge);
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) => return ReadFrame::Error(error.to_string()),
        };
        if available.is_empty() {
            return finish_at_eof(line);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.unwrap_or(available.len());
        if line.bytes.len().saturating_add(take) > MAX_FRAME_BYTES {
            return ReadFrame::Error(format!("control frame exceeds {MAX_FRAME_BYTES} bytes"));
        }
        if take > 0 && !line.push_chunk(&available[..take]) {
            return ReadFrame::Abandoned;
        }
        reader.consume(take);
        if newline.is_some() {
            reader.consume(1);
            line.trim_cr();
            return finish_line(line);
        }
    }
}

fn finish_at_eof(line: LineBuffer) -> ReadFrame {
    if line.bytes.is_empty() {
        return ReadFrame::Eof;
    }
    finish_line(line)
}

fn finish_line(line: LineBuffer) -> ReadFrame {
    match line.finish() {
        Ok(line) => ReadFrame::Line(line),
        Err(message) => ReadFrame::Error(message),
    }
}

struct InputState {
    frames: VecDeque<Inbound>,
    charged_bytes: usize,
    live_frames: usize,
    abandoned: bool,
    producer_done: bool,
}

struct InputShared {
    state: Mutex<InputState>,
    space: Condvar,
    ready: Notify,
}

enum Pop {
    Frame(Inbound),
    Empty,
    Done,
}

impl InputShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(InputState {
                frames: VecDeque::new(),
                charged_bytes: 0,
                live_frames: 0,
                abandoned: false,
                producer_done: false,
            }),
            space: Condvar::new(),
            ready: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, InputState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, frame: Inbound) -> bool {
        let mut state = self.lock();
        if state.abandoned {
            drop(state);
            drop(frame);
            return false;
        }
        state.frames.push_back(frame);
        drop(state);
        self.ready.notify_one();
        true
    }

    fn pop(&self) -> Pop {
        let mut state = self.lock();
        state.frames.pop_front().map_or_else(
            || {
                if state.producer_done {
                    Pop::Done
                } else {
                    Pop::Empty
                }
            },
            Pop::Frame,
        )
    }

    fn mark_done(&self) {
        let mut state = self.lock();
        let already_done = state.producer_done;
        state.producer_done = true;
        drop(state);
        if !already_done {
            self.ready.notify_one();
        }
    }

    fn abandon(&self) -> VecDeque<Inbound> {
        let mut state = self.lock();
        state.abandoned = true;
        std::mem::take(&mut state.frames)
    }
}
