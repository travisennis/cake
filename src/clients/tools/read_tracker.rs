use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Maximum number of paths whose last Read is retained for a run.
///
/// The tracker lives for one CLI invocation. A hard cap keeps a long run
/// that reads many files from retaining every observation until exit; the
/// oldest observation is dropped first.
const MAX_TRACKED_PATHS: usize = 128;

/// What one successful Read delivered, plus the truncation signals Edit uses
/// to explain a `no_match` failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadObservation {
    /// 1-indexed first line requested.
    pub start_line: usize,
    /// 1-indexed last line delivered. `None` when no line was delivered.
    pub end_line: Option<usize>,
    /// Number of lines counted. A lower bound when `total_exact` is false.
    pub total_lines: usize,
    /// Whether `total_lines` is the exact file length rather than a lower bound.
    pub total_exact: bool,
    /// Whether the output byte cap stopped delivery before the requested
    /// range was satisfied.
    pub output_truncated: bool,
    /// 1-indexed delivered lines cut at the per-line byte cap.
    pub truncated_lines: Vec<usize>,
}

impl ReadObservation {
    /// Whether the Read covered the whole file. A partial read is the only
    /// case where "`old_text` may be outside the range you read" is plausible.
    pub const fn is_partial(&self) -> bool {
        if self.total_lines == 0 && self.total_exact {
            return false;
        }
        self.start_line > 1
            || self.output_truncated
            || !matches!(
                self.end_line,
                Some(end) if self.total_exact && end >= self.total_lines
            )
    }
}

/// The last Read for one path and whether a later successful Edit invalidated
/// it.
#[derive(Debug, Clone)]
pub struct ReadStatus {
    pub observation: ReadObservation,
    /// True when no Read has happened since the last successful Edit of this
    /// path in the current run.
    pub stale_after_edit: bool,
}

#[derive(Debug)]
struct TrackedRead {
    observation: ReadObservation,
    freshness: ReadFreshness,
    /// Monotonic access counter used to evict the least recently used path.
    last_used: u64,
}

impl TrackedRead {
    fn new(observation: ReadObservation, last_used: u64) -> Self {
        Self {
            observation,
            freshness: ReadFreshness::default(),
            last_used,
        }
    }

    fn observe(&mut self, observation: ReadObservation, now: u64) {
        self.observation = observation;
        self.freshness.observe();
        self.last_used = now;
    }

    const fn record_edit(&mut self, now: u64) {
        self.freshness.record_edit();
        self.last_used = now;
    }

    const fn touch(&mut self, now: u64) {
        self.last_used = now;
    }

    fn status(&self) -> ReadStatus {
        ReadStatus {
            observation: self.observation.clone(),
            stale_after_edit: self.freshness.is_stale(),
        }
    }
}

/// Per-path freshness of the last Read relative to later successful Edits.
///
/// A Read observes the current mutation generation. Each successful Edit
/// advances the mutation generation, so the observation stays stale until a
/// later Read copies the new generation into `read_generation`.
#[derive(Debug, Default)]
struct ReadFreshness {
    /// Per-path count of successful Edits observed after the first Read.
    mutation_generation: u64,
    /// The mutation generation at which the last observation was recorded.
    read_generation: u64,
}

impl ReadFreshness {
    /// Mark the current mutation generation as observed.
    const fn observe(&mut self) {
        self.read_generation = self.mutation_generation;
    }

    /// Advance the mutation generation after a successful Edit.
    const fn record_edit(&mut self) {
        self.mutation_generation = self.mutation_generation.saturating_add(1);
    }

    /// Whether an Edit has happened since the last Read.
    const fn is_stale(&self) -> bool {
        self.read_generation < self.mutation_generation
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    entries: HashMap<PathBuf, TrackedRead>,
    clock: u64,
}

impl TrackerState {
    const fn tick(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1);
        self.clock
    }

    fn record_read(&mut self, path: &Path, observation: ReadObservation) {
        let now = self.tick();

        if let Some(entry) = self.entries.get_mut(path) {
            entry.observe(observation, now);
            return;
        }

        self.evict_oldest();
        self.entries
            .insert(path.to_path_buf(), TrackedRead::new(observation, now));
    }

    fn record_edit(&mut self, path: &Path) {
        let now = self.tick();

        if let Some(entry) = self.entries.get_mut(path) {
            entry.record_edit(now);
        }
    }

    fn status(&mut self, path: &Path) -> Option<ReadStatus> {
        let now = self.tick();
        let entry = self.entries.get_mut(path)?;
        entry.touch(now);
        Some(entry.status())
    }

    fn evict_oldest(&mut self) {
        if self.entries.len() < MAX_TRACKED_PATHS {
            return;
        }

        if let Some(oldest) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(path, _)| path.clone())
        {
            self.entries.remove(&oldest);
        }
    }
}

/// Per-run file-read history shared by the Read and Edit tools.
#[derive(Debug, Default)]
pub struct ReadTracker {
    state: Mutex<TrackerState>,
}

impl ReadTracker {
    fn lock(&self) -> MutexGuard<'_, TrackerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record the latest successful Read for `path`, replacing any earlier
    /// observation and marking it fresh relative to prior Edits.
    pub fn record_read(&self, path: &Path, observation: ReadObservation) {
        self.lock().record_read(path, observation);
    }

    /// Record a successful Edit so the next Edit can warn when no Read has
    /// happened since it.
    pub fn record_edit(&self, path: &Path) {
        self.lock().record_edit(path);
    }

    /// Return the latest observation for `path` and whether an Edit has
    /// invalidated it. Returns `None` when this run has not Read the path.
    pub fn status(&self, path: &Path) -> Option<ReadStatus> {
        self.lock().status(path)
    }
}
