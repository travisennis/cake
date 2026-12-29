use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;

use anyhow::ensure;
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
    !title.trim().is_empty()
        && title.chars().count() <= 72
        && !title
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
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

pub fn save(
    path: &Path,
    id: Uuid,
    title: &str,
    source: TitleSource,
    usage: Vec<Usage>,
) -> anyhow::Result<()> {
    ensure!(
        valid(title),
        "Expected a single nonempty title of at most 72 characters without controls"
    );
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
        title: title.trim().to_owned(),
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
