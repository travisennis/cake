//! Execute session persistence plans while retaining one locked file handle.
//!
//! A create plan is one transaction over an absent session path and an optional
//! fork blob directory. Failures remove only the paths this call created, and
//! cleanup failures remain attached to the original error.

use std::{fs, fs::File, path::Path, path::PathBuf};

use anyhow::Context;
use uuid::Uuid;

use crate::cli::SessionPersistencePlan;
use crate::config::blob_store::{RecoveryReport, referenced_content_ids};
use crate::config::{DataDir, Session};
use crate::types::SessionRecord;
use crate::types::session::SessionSequence;

/// Execute one persistence plan and return its locked append handle with the
/// sequence state of the records already in the file.
///
/// `None` is the complete no-file plan for an ephemeral run. A create plan
/// writes metadata and every seed record before returning the same locked
/// handle for live session writes.
pub fn execute_persistence_plan(
    plan: Option<SessionPersistencePlan>,
    data_dir: &DataDir,
    session: &Session,
    tools: Vec<String>,
) -> anyhow::Result<Option<(File, SessionSequence)>> {
    let Some(plan) = plan else {
        return Ok(None);
    };

    let handle = match plan {
        SessionPersistencePlan::Create {
            seed_records,
            blob_source,
        } => create_seeded_session_file(
            data_dir,
            session,
            SeedRequest {
                tools,
                seed_records: &seed_records,
                blob_source,
            },
        )?,
        SessionPersistencePlan::Append => {
            let file = data_dir.open_session_for_append(session.id)?;
            let session_path = data_dir.session_path(session.id);
            let existing = Session::load_from_append_handle(&file, &session_path)
                .with_context(|| format!("Failed to read session {} before append", session.id))?;
            recover_append_blobs(data_dir, &existing.records, session.id);
            let sequence =
                SessionSequence::from_records(existing.records.iter()).with_context(|| {
                    format!(
                        "Failed to validate session record sequence for {}",
                        session.id
                    )
                })?;
            (file, sequence)
        },
    };

    Ok(Some(handle))
}

/// Remove unreferenced payload blobs after an append lock and tail repair.
///
/// Recovery is best-effort: a missing blob directory skips the scan, and a
/// read, parse, or removal error is reported without failing the resume.
fn recover_append_blobs(data_dir: &DataDir, records: &[SessionRecord], session_id: Uuid) {
    match try_recover_append_blobs(data_dir, records, session_id) {
        Ok(Some(report)) => log_recovery_report(&report, session_id),
        Ok(None) => {},
        Err(error) => tracing::warn!(
            target: "cake",
            "Skipped payload blob recovery for session {}: {error:#}",
            session_id
        ),
    }
}

fn try_recover_append_blobs(
    data_dir: &DataDir,
    records: &[SessionRecord],
    session_id: Uuid,
) -> anyhow::Result<Option<RecoveryReport>> {
    let blob_dir = data_dir.session_blob_dir(session_id);
    match fs::symlink_metadata(&blob_dir) {
        Ok(_) => {},
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).context(format!(
                "failed to inspect blob directory {}",
                blob_dir.display()
            ));
        },
    }

    let referenced =
        referenced_content_ids(records).context("failed to collect session payload references")?;
    data_dir
        .session_blob_store(session_id)
        .recover_unreferenced(&session_id.to_string(), &referenced)
        .map(Some)
}

fn log_recovery_report(report: &RecoveryReport, session_id: Uuid) {
    for error in &report.errors {
        tracing::warn!(target: "cake", "{error}");
    }
    if !report.removed_blobs.is_empty() || !report.removed_temporary_files.is_empty() {
        tracing::info!(
            target: "cake",
            "Recovered {} unreferenced blob(s) and {} temporary file(s) for session {}",
            report.removed_blobs.len(),
            report.removed_temporary_files.len(),
            session_id
        );
    }
}

struct SeedRequest<'a> {
    tools: Vec<String>,
    seed_records: &'a [SessionRecord],
    blob_source: Option<Uuid>,
}

/// One session-create transaction over an absent JSONL path and optional fork
/// blob links.
///
/// `created_blob_dir` records the fork directory only when it was absent before
/// preparation, while `session_file_owned` records the JSONL path from the
/// create attempt onward. `fork_source` records that this call linked parent
/// blobs into the child store. Rollback removes only these owned paths, and a
/// pending transaction uses the same cleanup from `Drop` as a safety net for an
/// early return.
struct SessionCreateTransaction {
    session_id: Uuid,
    session_path: PathBuf,
    fork_source: Option<Uuid>,
    created_blob_dir: Option<PathBuf>,
    session_file_owned: bool,
    state: SessionCreateState,
}

/// Whether a create transaction still owns its filesystem effects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionCreateState {
    Pending,
    Finished,
}

impl SessionCreateTransaction {
    fn new(data_dir: &DataDir, session_id: Uuid, blob_source: Option<Uuid>) -> Self {
        let blob_dir = data_dir.session_blob_dir(session_id);
        let created_blob_dir =
            (blob_source.is_some() && path_is_absent(&blob_dir)).then_some(blob_dir);
        Self {
            session_id,
            session_path: data_dir.session_path(session_id),
            fork_source: blob_source,
            created_blob_dir,
            session_file_owned: false,
            state: SessionCreateState::Pending,
        }
    }

    /// Prepare fork blobs, create the JSONL file, append the seed records,
    /// and derive the sequence state of the written records.
    fn provision(
        &mut self,
        data_dir: &DataDir,
        session: &Session,
        tools: Vec<String>,
        seed_records: &[SessionRecord],
    ) -> anyhow::Result<(File, SessionSequence)> {
        let prepared_records = self
            .prepare_fork_records(data_dir, seed_records)
            .with_context(|| {
                format!(
                    "Failed to prepare payload blobs for new session {}",
                    self.session_id
                )
            })?;
        let seed_records = prepared_records.as_deref().unwrap_or(seed_records);

        self.session_file_owned = path_is_absent(&self.session_path);
        let (mut file, meta) = data_dir
            .create_session_file(session, tools)
            .with_context(|| format!("Failed to create new session {}", self.session_id))?;
        self.session_file_owned = true;

        Session::append_records(&mut file, seed_records)
            .with_context(|| format!("Failed to seed new session {}", self.session_id))?;
        let sequence = SessionSequence::from_records(std::iter::once(&meta).chain(seed_records))
            .with_context(|| {
                format!(
                    "Failed to derive record sequence for new session {}",
                    self.session_id
                )
            })?;
        Ok((file, sequence))
    }

    fn prepare_fork_records(
        &self,
        data_dir: &DataDir,
        seed_records: &[SessionRecord],
    ) -> anyhow::Result<Option<Vec<SessionRecord>>> {
        let Some(source_id) = self.fork_source else {
            return Ok(None);
        };
        data_dir
            .session_blob_store(self.session_id)
            .prepare_fork_seed_records(&data_dir.session_blob_store(source_id), seed_records)
            .map(Some)
    }

    /// Finish the transaction without removing the paths it created.
    fn commit(mut self) {
        self.state = SessionCreateState::Finished;
    }

    /// Finish the transaction by removing every owned path and attaching any
    /// cleanup failure to the original error.
    fn rollback(mut self, error: anyhow::Error) -> anyhow::Error {
        let cleanup_errors = self.cleanup_created();
        self.state = SessionCreateState::Finished;
        attach_cleanup_errors(error, cleanup_errors)
    }

    fn cleanup_created(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.session_file_owned {
            errors.extend(remove_created_session_file(&self.session_path));
        }
        if let Some(blob_dir) = self.created_blob_dir.as_deref() {
            errors.extend(remove_created_blob_dir(blob_dir));
        }
        errors
    }
}

impl Drop for SessionCreateTransaction {
    fn drop(&mut self) {
        if self.state == SessionCreateState::Pending {
            for error in self.cleanup_created() {
                tracing::warn!(target: "cake", "{error}");
            }
        }
    }
}

/// Create and seed a session under one lock, returning its append handle and
/// the sequence state of its written records.
///
/// A fork links the parent's referenced blobs into the child and externalizes
/// any legacy inline seed payloads before the child file exists. Any failure
/// rolls back the incomplete file and the blob directory this call created, and
/// reports cleanup failures alongside the original error.
fn create_seeded_session_file(
    data_dir: &DataDir,
    session: &Session,
    request: SeedRequest<'_>,
) -> anyhow::Result<(File, SessionSequence)> {
    let SeedRequest {
        tools,
        seed_records,
        blob_source,
    } = request;
    if seed_records
        .iter()
        .any(|record| matches!(record, SessionRecord::SessionMeta { .. }))
    {
        anyhow::bail!("Cannot seed a new session with a session_meta record");
    }

    let mut transaction = SessionCreateTransaction::new(data_dir, session.id, blob_source);
    let handle = match transaction.provision(data_dir, session, tools, seed_records) {
        Ok(handle) => handle,
        Err(error) => return Err(transaction.rollback(error)),
    };
    transaction.commit();
    Ok(handle)
}

fn path_is_absent(path: &Path) -> bool {
    matches!(
        fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn remove_created_session_file(path: &Path) -> Vec<String> {
    match fs::remove_file(path) {
        Ok(()) => Vec::new(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => vec![format!(
            "Failed to remove incomplete session file {}: {error}",
            path.display()
        )],
    }
}

fn remove_created_blob_dir(blob_dir: &Path) -> Vec<String> {
    match fs::remove_dir_all(blob_dir) {
        Ok(()) => Vec::new(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => vec![format!(
            "Failed to remove incomplete blob directory {}: {error}",
            blob_dir.display()
        )],
    }
}

fn attach_cleanup_errors(mut error: anyhow::Error, cleanup_errors: Vec<String>) -> anyhow::Error {
    for cleanup_error in cleanup_errors {
        error = error.context(cleanup_error);
    }
    error
}
