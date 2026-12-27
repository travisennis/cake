//! Shared read-only session discovery for list and usage commands.
//!
//! Both commands scan the sessions directory through the same `.jsonl` filter,
//! header decoding, and bounded warning vocabulary, and neither repairs or
//! writes any session file.

use std::path::Path;

use crate::cli::CHECK_SESSIONS_DISCOVERY;
use crate::cli::DiagnosticCheck;
use crate::config::session_jsonl::HeaderError;

/// Maximum number of discovery failures reported by one listing. The last
/// retained warning names any that were omitted.
const MAX_DISCOVERY_WARNINGS: usize = 8;

/// One diagnostic warning gathered while inspecting session files.
#[derive(Debug, Clone)]
struct DiscoveryWarning {
    check_id: &'static str,
    message: String,
}

/// Sorted, bounded warnings collected while inspecting session files.
#[derive(Debug, Default)]
pub struct DiscoveryWarnings {
    warnings: Vec<DiscoveryWarning>,
}

impl DiscoveryWarnings {
    /// Record one warning tied to a diagnostic check id.
    pub(crate) fn warn(&mut self, check_id: &'static str, message: impl Into<String>) {
        self.warnings.push(DiscoveryWarning {
            check_id,
            message: message.into(),
        });
    }

    /// Record a session file that could not be inspected.
    pub(crate) fn warn_file(&mut self, path: &Path, error: &anyhow::Error) {
        self.warn(
            CHECK_SESSIONS_DISCOVERY,
            format!(
                "could not inspect session file {}: {error:#}",
                path.display()
            ),
        );
    }

    /// Record a sessions directory entry that could not be inspected.
    pub(crate) fn warn_entry(&mut self, directory: &Path, error: &std::io::Error) {
        self.warn(
            CHECK_SESSIONS_DISCOVERY,
            format!(
                "could not inspect sessions directory entry from {}: {error}",
                directory.display()
            ),
        );
    }

    fn bounded(&self) -> Vec<DiscoveryWarning> {
        let mut warnings = self.warnings.clone();
        warnings.sort_by(|left, right| {
            left.message
                .cmp(&right.message)
                .then_with(|| left.check_id.cmp(right.check_id))
        });
        if warnings.len() > MAX_DISCOVERY_WARNINGS {
            let omitted = warnings.len() - MAX_DISCOVERY_WARNINGS;
            warnings.truncate(MAX_DISCOVERY_WARNINGS);
            let omitted_note = format!("; {omitted} more discovery failures not shown");
            if let Some(last) = warnings.last_mut() {
                last.message.push_str(&omitted_note);
            }
        }
        warnings
    }

    /// Sorted, bounded warning messages for text output.
    pub(crate) fn warning_messages(&self) -> Vec<String> {
        self.bounded()
            .into_iter()
            .map(|warning| warning.message)
            .collect()
    }

    /// Sorted, bounded warnings as diagnostic checks.
    pub(crate) fn warning_checks(&self) -> Vec<DiagnosticCheck> {
        self.bounded()
            .into_iter()
            .map(|warning| DiagnosticCheck::warning(warning.check_id, warning.message))
            .collect()
    }
}

/// Visit each `.jsonl` entry in the sessions directory, recording directory
/// entry failures as warnings. A missing sessions directory is an empty
/// success.
pub fn for_each_session_file(
    sessions_dir: &Path,
    warnings: &mut DiscoveryWarnings,
    mut visit: impl FnMut(&Path, &mut DiscoveryWarnings),
) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "Failed to read sessions directory: {error}"
            ));
        },
    };

    for entry in entries {
        match entry {
            Ok(entry) => {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    visit(&path, warnings);
                }
            },
            Err(error) => warnings.warn_entry(sessions_dir, &error),
        }
    }

    Ok(())
}

/// Map a shared header failure onto a human-readable discovery error.
pub fn header_error(error: HeaderError) -> anyhow::Error {
    match error {
        HeaderError::Empty => anyhow::anyhow!("session file is empty"),
        HeaderError::NotUtf8 => anyhow::anyhow!("session file header is not valid UTF-8"),
        HeaderError::Read(source) => {
            anyhow::anyhow!("failed to read session header: {source}")
        },
        HeaderError::NotSessionMeta => anyhow::anyhow!(
            "unsupported session file format: expected session_meta, session_start, or init as first record"
        ),
        HeaderError::UnsupportedVersion { found, expected } => {
            anyhow::anyhow!("Unsupported session format_version: {found} (expected {expected})")
        },
        HeaderError::Parse(source) => {
            anyhow::anyhow!("failed to parse session header: {source}")
        },
        HeaderError::InvalidSnapshot(message) => {
            anyhow::anyhow!("invalid session_meta snapshot: {message}")
        },
    }
}
