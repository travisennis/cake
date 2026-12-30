use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, ensure};
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::owner_only::apply_session_options;
use crate::config::session_paths::{validate_session_parent, validate_session_target};
use crate::types::{Timestamp, Usage};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TitleSource {
    Manual,
    Generated,
    Fallback,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TitleState {
    Generating,
    Final,
}

#[derive(Serialize, Deserialize)]
pub struct Metadata {
    version: u8,
    session_id: String,
    pub title: String,
    pub title_source: TitleSource,
    updated_at: Timestamp,
    #[serde(default)]
    title_usage: Vec<Usage>,
}

pub fn open_regular(path: &Path) -> anyhow::Result<File> {
    validate_session_parent(path, false, "read")?;
    validate_session_target(path, "read")?;
    let mut options = OpenOptions::new();
    apply_session_options(&mut options);
    let file = options.read(true).open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "Expected a regular session file"
    );
    Ok(file)
}

fn valid(title: &str) -> bool {
    !title.trim().is_empty() && title.chars().count() <= 72 && title.chars().all(title_char_allowed)
}

/// Whether `character` may appear in a session title.
pub const fn title_char_allowed(character: char) -> bool {
    !character.is_control()
        && !matches!(character, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn read(path: &Path, id: Uuid) -> Option<Metadata> {
    let file = open_regular(&path.with_extension("meta.json")).ok()?;
    let meta: Metadata = serde_json::from_reader(file.take(16_384)).ok()?;
    (meta.version == 1
        && meta.session_id == id.to_string()
        && valid(&meta.title)
        && meta.title_source != TitleSource::Fallback)
        .then_some(meta)
}

/// A session title that does not meet the one-line title contract.
#[derive(Debug, thiserror::Error)]
#[error("Expected a single nonempty title of at most 72 characters without controls")]
pub struct InvalidSessionTitle;

const TITLE_LOCK_RETRIES: usize = 2;
const TITLE_LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Exclusive advisory lease held while a title-generation job runs.
#[derive(Debug)]
pub struct TitleLease {
    _file: File,
}

/// Hold the session's exclusive title-job lease for the guard's lifetime.
///
/// A short retry lets a concurrent read-only shared probe release the lock
/// before treating contention as another running job.
///
/// # Errors
///
/// Returns an error when the sessions directory or lease file cannot be
/// validated or opened, the lock fails, or another title job holds the lease.
pub fn lock_title_job(path: &Path) -> anyhow::Result<TitleLease> {
    let lock_path = path.with_extension("title.lock");
    validate_session_parent(&lock_path, false, "lock")?;
    validate_session_target(&lock_path, "lock")?;
    let mut options = OpenOptions::new();
    apply_session_options(&mut options);
    let file = options
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    for _ in 0..TITLE_LOCK_RETRIES {
        if try_lock_title_file(&file, &lock_path)? {
            return Ok(TitleLease { _file: file });
        }
        thread::sleep(TITLE_LOCK_RETRY_DELAY);
    }
    ensure!(
        try_lock_title_file(&file, &lock_path)?,
        "Another title generation job is already running for this session"
    );
    Ok(TitleLease { _file: file })
}

fn try_lock_title_file(file: &File, path: &Path) -> anyhow::Result<bool> {
    match FileExt::try_lock(file) {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("Failed to lock title job for {}", path.display()))
        },
    }
}

/// Report whether a title-generation job currently holds the session lease.
///
/// The probe is read-only: a missing, unreadable, or unsupported lease file
/// reports `Final`, so a consumer is never left waiting on a stale signal.
pub fn probe_title_state(path: &Path) -> TitleState {
    let Ok(file) = open_regular(&path.with_extension("title.lock")) else {
        return TitleState::Final;
    };
    match FileExt::try_lock_shared(&file) {
        Err(TryLockError::WouldBlock) => TitleState::Generating,
        Ok(()) | Err(TryLockError::Error(_)) => TitleState::Final,
    }
}

pub fn save(
    path: &Path,
    id: Uuid,
    title: &str,
    source: TitleSource,
    usage: Vec<Usage>,
) -> anyhow::Result<()> {
    let title = title.trim();
    if !valid(title) {
        return Err(InvalidSessionTitle.into());
    }
    let target = path.with_extension("meta.json");
    validate_session_parent(&target, false, "write")?;
    let _lock = lock_titles(path, source)?;
    validate_session_target(&target, "write")?;
    let previous = read(path, id);
    ensure!(
        source == TitleSource::Manual
            || !previous
                .as_ref()
                .is_some_and(|m| m.title_source == TitleSource::Manual),
        "Session has a manual title"
    );
    let meta = Metadata {
        version: 1,
        session_id: id.to_string(),
        title: title.to_owned(),
        title_source: source,
        updated_at: Timestamp::now(),
        title_usage: previous
            .filter(|_| source == TitleSource::Manual)
            .map_or(usage, |m| m.title_usage),
    };
    crate::config::owner_only::write_atomic_owner_only(&target, &serde_json::to_vec(&meta)?)?;
    Ok(())
}

fn lock_titles(path: &Path, source: TitleSource) -> anyhow::Result<File> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Missing sessions directory"))?;
    let lock_path = dir.join(".titles.lock");
    validate_session_target(&lock_path, "lock")?;
    let mut options = OpenOptions::new();
    apply_session_options(&mut options);
    let lock = options
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    if source == TitleSource::Manual {
        lock.lock()?;
    } else {
        lock.try_lock()?;
    }
    Ok(lock)
}
