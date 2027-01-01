//! Shared persistence codec for session JSONL files.
//!
//! A session file is append-only JSONL: a leading header line followed by one
//! `SessionRecord` per line in the current format. Full load, replay, discovery,
//! and listing share this module for framing, header decoding, body decoding,
//! append framing, and the backward scan used by tail repair.
//!
//! [`SessionFramer`] reads a `BufRead` as raw bytes, splits on the newline
//! byte, decodes each line as UTF-8, trims it, skips empty and whitespace-only
//! lines, and yields a positioned [`FramedSessionLine`]. [`SessionHeader`]
//! decodes the first record for format versions 2, 3, and 4 and normalizes
//! legacy headers to the current metadata record. [`SessionRecordDecoder`]
//! decodes body lines for every supported format, including format-3 duplicate
//! `init` lines and result task boundaries. [`append_json_record`] owns the
//! serialize-newline-flush sequence. [`FileTail`] owns the backward scan and
//! classifies the final unterminated bytes; each writer keeps its own repair
//! policy because session and telemetry crash edges differ deliberately.
//!
//! Framing is byte-oriented so an interrupted writer that stops inside a
//! multibyte character cannot be mistaken for a corrupt session. A
//! newline-terminated line that is not valid UTF-8 remains a read error: only
//! the unterminated final fragment is handed to consumers undecoded, and only
//! those consumers that already tolerate a partial tail may ignore it.

use std::fs::File;
use std::io::{BufRead, Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::types::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::session::LEGACY_RESULT_TASK_ID;
use crate::types::{
    ContextIdentity, GitState, ProviderIdentity, SessionLineage, SessionRecord, SessionRunConfig,
    TaskCompleteData, TaskOutcome, TaskStartData, Usage,
};

/// Current on-disk session format version.
pub const CURRENT_FORMAT_VERSION: u32 = 4;

/// Source on-disk format of a session JSONL file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFormat {
    /// Legacy format 2 with a `session_start` header.
    V2,
    /// Legacy format 3 with an `init` header.
    V3,
    /// Current format 4 with a `session_meta` header.
    V4,
}

impl SessionFormat {
    /// Format version written in the header line.
    pub const fn version(self) -> u32 {
        match self {
            Self::V2 => 2,
            Self::V3 => 3,
            Self::V4 => CURRENT_FORMAT_VERSION,
        }
    }

    /// Whether this format is legacy and read-only.
    pub const fn is_legacy(self) -> bool {
        !matches!(self, Self::V4)
    }

    /// The format identified by a header record type alone.
    pub(crate) fn for_header_type(record_type: &str) -> Option<Self> {
        match record_type {
            "session_start" => Some(Self::V2),
            "init" => Some(Self::V3),
            "session_meta" => Some(Self::V4),
            _ => None,
        }
    }

    /// Exact supported header record type and format-version pair.
    pub(crate) fn for_header(record_type: &str, version: u32) -> Option<Self> {
        Self::for_header_type(record_type).filter(|format| format.version() == version)
    }

    /// Legacy format identified by a declared version alone.
    pub(crate) const fn from_legacy_version(version: u32) -> Option<Self> {
        match version {
            2 => Some(Self::V2),
            3 => Some(Self::V3),
            _ => None,
        }
    }
}

/// One framed (non-empty, trimmed) record line of a session file.
#[derive(Debug, Clone)]
pub struct FramedSessionLine {
    /// 1-based physical line number of this record in the file, counting
    /// blank lines too, so consumers can report accurate file positions.
    pub line_number: usize,
    /// The trimmed record text, or `None` when the final physical line is an
    /// unterminated fragment that is not valid UTF-8. That is the shape an
    /// interrupted writer leaves when it stops inside a multibyte character.
    /// A newline-terminated line that is not valid UTF-8 is a read error
    /// rather than a framed line, so `None` always implies
    /// [`Self::partial_tail`]. Only a consumer that tolerates a partial tail
    /// may ignore it.
    pub text: Option<String>,
    /// True when this is the final physical line of the stream and it was not
    /// terminated by a newline, i.e. a partial tail left by an interrupted
    /// writer. Only meaningful when the consumer fails to parse the record;
    /// the consumer decides whether to tolerate it.
    pub partial_tail: bool,
}

/// Streaming framer that splits a session file into positioned record lines.
///
/// Construction is cheap; the underlying reader is not read until the first
/// call to [`next_record`](Self::next_record). The first framed line is the
/// header; the codec does not interpret or validate it.
pub struct SessionFramer<R: BufRead> {
    inner: R,
    next_line_number: usize,
    buffer: Vec<u8>,
}

impl<R: BufRead> SessionFramer<R> {
    /// Begin framing over a byte stream.
    pub const fn new(inner: R) -> Self {
        Self {
            inner,
            next_line_number: 1,
            buffer: Vec::new(),
        }
    }

    /// Read the next non-empty, trimmed record line.
    ///
    /// Returns `Ok(None)` at end of stream, and `Ok(None)` is also returned
    /// when the input is empty. I/O errors from the underlying reader are
    /// returned as-is. A newline-terminated line that is not valid UTF-8 is
    /// returned as an [`ErrorKind::InvalidData`] error naming its line.
    pub fn next_record(&mut self) -> Result<Option<FramedSessionLine>> {
        loop {
            let line_number = self.next_line_number;
            self.next_line_number += 1;

            self.buffer.clear();
            if self.inner.read_until(b'\n', &mut self.buffer)? == 0 {
                return Ok(None);
            }
            let partial_tail = !self.buffer.ends_with(b"\n");

            match std::str::from_utf8(&self.buffer) {
                Ok(decoded) => {
                    let text = decoded.trim();
                    if text.is_empty() {
                        continue;
                    }
                    return Ok(Some(FramedSessionLine {
                        line_number,
                        text: Some(text.to_owned()),
                        partial_tail,
                    }));
                },
                Err(_) if partial_tail => {
                    return Ok(Some(FramedSessionLine {
                        line_number,
                        text: None,
                        partial_tail,
                    }));
                },
                Err(_) => {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        format!("session record on line {line_number} is not valid UTF-8"),
                    ));
                },
            }
        }
    }
}

/// A decoded session header plus the fields needed to continue a load.
///
/// Every session reader decodes the first line through this type, so the
/// supported `type` and format-version pairs and header fields have one owner.
/// Legacy formats 2 and 3 are normalized to a current `session_meta` record;
/// [`Self::format`] retains the source format. Callers that need a specific
/// session UUID validate [`Self::parsed_session_id`] themselves to preserve
/// their own error vocabulary.
#[derive(Debug)]
pub struct SessionHeader {
    /// The normalized `session_meta` record, retained as the first loaded record.
    pub meta: SessionRecord,
    /// Source on-disk format of the header line.
    pub format: SessionFormat,
    /// Session UUID exactly as written in the header.
    pub session_id: String,
    /// Session creation timestamp from the header.
    pub timestamp: Timestamp,
    /// Directory the session is bound to.
    pub working_directory: PathBuf,
    /// Provider model ID used by the session.
    pub model: Option<String>,
    /// Configured `[[models]]` entry name used by the session.
    pub model_config: Option<String>,
    /// Sanitized provider destination pinned when the session was created.
    pub provider_identity: Option<ProviderIdentity>,
    /// Full system prompt captured at creation.
    pub system_prompt: Option<String>,
    /// Run choices restored on resume.
    pub run_config: Option<SessionRunConfig>,
    /// Context identity captured at creation.
    pub context_identity: Option<ContextIdentity>,
    /// Additive subagent lineage; fields absent on older sessions are `None`.
    pub lineage: SessionLineage,
    /// Git state captured at creation.
    pub git: GitState,
}

impl SessionHeader {
    /// Read and decode the header from a session stream.
    ///
    /// The reader is left positioned immediately after the header line, so a
    /// discovery caller can continue scanning the same stream for a prompt.
    pub fn read(reader: &mut impl BufRead) -> std::result::Result<Self, HeaderError> {
        let mut framer = SessionFramer::new(reader);
        Self::read_framed(&mut framer)
    }

    /// Read and decode the header from an existing framer.
    pub fn read_framed(
        framer: &mut SessionFramer<impl BufRead>,
    ) -> std::result::Result<Self, HeaderError> {
        let Some(line) = framer.next_record().map_err(HeaderError::Read)? else {
            return Err(HeaderError::Empty);
        };
        let Some(text) = line.text.as_deref() else {
            return Err(HeaderError::NotUtf8);
        };
        let value: serde_json::Value = serde_json::from_str(text).map_err(HeaderError::Parse)?;
        let (format, meta) = decode_header_meta(value)?;
        validate_header_snapshots(&meta)?;
        let SessionRecord::SessionMeta {
            session_id,
            timestamp,
            working_directory,
            model,
            model_config,
            provider_identity,
            system_prompt,
            run_config,
            context_identity,
            parent_session_id,
            parent_task_id,
            parent_tool_call_id,
            subagent,
            depth,
            git,
            ..
        } = &meta
        else {
            return Err(HeaderError::NotSessionMeta);
        };
        let session_id_value = session_id.clone();
        let timestamp_value = *timestamp;
        let working_directory_value = working_directory.clone();
        let model_value = model.clone();
        let model_config_value = model_config.clone();
        let provider_identity_value = provider_identity.as_deref().cloned();
        let system_prompt_value = system_prompt.clone();
        let run_config_value = run_config.clone();
        let context_identity_value = context_identity.as_deref().cloned();
        let lineage = SessionLineage {
            parent_session_id: parent_session_id.clone(),
            parent_task_id: parent_task_id.clone(),
            parent_tool_call_id: parent_tool_call_id.clone(),
            subagent: subagent.clone(),
            depth: *depth,
        };
        let git_value = git.clone();
        Ok(Self {
            meta,
            format,
            session_id: session_id_value,
            timestamp: timestamp_value,
            working_directory: working_directory_value,
            model: model_value,
            model_config: model_config_value,
            provider_identity: provider_identity_value,
            system_prompt: system_prompt_value,
            run_config: run_config_value,
            context_identity: context_identity_value,
            lineage,
            git: git_value,
        })
    }

    /// Parse the header's session UUID for callers whose identity contract
    /// requires a valid UUID.
    pub fn parsed_session_id(&self) -> std::result::Result<Uuid, uuid::Error> {
        Uuid::parse_str(&self.session_id)
    }
}

fn decode_header_meta(
    value: serde_json::Value,
) -> std::result::Result<(SessionFormat, SessionRecord), HeaderError> {
    let record_type = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or(HeaderError::NotSessionMeta)?;
    let format = SessionFormat::for_header_type(record_type).ok_or(HeaderError::NotSessionMeta)?;
    match format {
        SessionFormat::V4 => {
            let meta: SessionRecord = serde_json::from_value(value).map_err(HeaderError::Parse)?;
            let SessionRecord::SessionMeta { format_version, .. } = &meta else {
                return Err(HeaderError::NotSessionMeta);
            };
            validate_header_version(format, *format_version)?;
            Ok((format, meta))
        },
        SessionFormat::V2 | SessionFormat::V3 => {
            let legacy: LegacySessionHeader =
                serde_json::from_value(value).map_err(HeaderError::Parse)?;
            validate_header_version(format, legacy.format_version)?;
            Ok((
                format,
                SessionRecord::SessionMeta {
                    format_version: CURRENT_FORMAT_VERSION,
                    session_id: legacy.session_id,
                    timestamp: legacy.timestamp.unwrap_or(Timestamp::UNIX_EPOCH),
                    working_directory: legacy.working_directory,
                    model: legacy.model,
                    model_config: None,
                    provider_identity: None,
                    tools: legacy.tools,
                    cake_version: None,
                    build_commit: None,
                    build_dirty: None,
                    system_prompt: None,
                    run_config: None,
                    context_identity: None,
                    parent_session_id: None,
                    parent_task_id: None,
                    parent_tool_call_id: None,
                    subagent: None,
                    depth: None,
                    git: GitState::default(),
                },
            ))
        },
    }
}

const fn validate_header_version(
    format: SessionFormat,
    found: u32,
) -> std::result::Result<(), HeaderError> {
    if found == format.version() {
        Ok(())
    } else {
        Err(HeaderError::UnsupportedVersion {
            found,
            expected: format.version(),
        })
    }
}

fn validate_header_snapshots(meta: &SessionRecord) -> std::result::Result<(), HeaderError> {
    let SessionRecord::SessionMeta {
        working_directory,
        model,
        model_config,
        provider_identity,
        build_commit,
        build_dirty,
        context_identity,
        ..
    } = meta
    else {
        return Err(HeaderError::NotSessionMeta);
    };
    if let Some(identity) = provider_identity.as_deref() {
        validate_provider_snapshot(model.as_deref(), model_config.as_deref(), identity)?;
    }
    if let Some(identity) = context_identity.as_deref()
        && working_directory != &identity.working_directory
    {
        return Err(HeaderError::InvalidSnapshot(format!(
            "session_meta working_directory '{}' does not match context_identity working_directory '{}'",
            working_directory.display(),
            identity.working_directory.display()
        )));
    }
    if build_dirty.is_some() && build_commit.is_none() {
        return Err(HeaderError::InvalidSnapshot(
            "session_meta build_dirty is present without build_commit".to_string(),
        ));
    }
    Ok(())
}

fn validate_provider_snapshot(
    model: Option<&str>,
    model_config: Option<&str>,
    identity: &ProviderIdentity,
) -> std::result::Result<(), HeaderError> {
    if let Some(model) = model
        && model != identity.model
    {
        return Err(HeaderError::InvalidSnapshot(format!(
            "session_meta model '{model}' does not match provider_identity model '{}'",
            identity.model
        )));
    }
    if let Some(model_config) = model_config
        && model_config != identity.model_config
    {
        return Err(HeaderError::InvalidSnapshot(format!(
            "session_meta model_config '{model_config}' does not match provider_identity model_config '{}'",
            identity.model_config
        )));
    }
    Ok(())
}

/// Header fields used to identify unsupported formats before full decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderFormatProbe {
    /// Format implied by the declared header record type.
    pub format: Option<SessionFormat>,
    /// Declared format version, when it is an unsigned 32-bit integer.
    pub format_version: Option<u32>,
}

/// Read only the header record type and format version from a session stream.
pub fn probe_header_format(
    reader: &mut impl BufRead,
) -> std::result::Result<HeaderFormatProbe, HeaderError> {
    let mut framer = SessionFramer::new(reader);
    let Some(line) = framer.next_record().map_err(HeaderError::Read)? else {
        return Err(HeaderError::Empty);
    };
    let Some(text) = line.text.as_deref() else {
        return Err(HeaderError::NotUtf8);
    };
    let value: serde_json::Value = serde_json::from_str(text).map_err(HeaderError::Parse)?;
    let format = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .and_then(SessionFormat::for_header_type);
    let format_version = value
        .get("format_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok());
    Ok(HeaderFormatProbe {
        format,
        format_version,
    })
}

/// A session header that cannot be decoded.
#[derive(Debug, thiserror::Error)]
pub enum HeaderError {
    /// The stream ended before a header record.
    #[error("Session file is empty")]
    Empty,
    /// The header fragment was not valid UTF-8.
    #[error("Session file begins with a record that is not valid UTF-8")]
    NotUtf8,
    /// The underlying stream could not be read.
    #[error("Failed to read session header")]
    Read(#[source] std::io::Error),
    /// The first record was not a supported session header.
    #[error(
        "Unsupported session file format: expected session_meta, session_start, or init as first record"
    )]
    NotSessionMeta,
    /// The header declared an unsupported format version.
    #[error("Unsupported session format_version: {found} (expected {expected})")]
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version this build supports.
        expected: u32,
    },
    /// The header record was not valid JSON for `session_meta`.
    #[error("Failed to parse session_meta record")]
    Parse(#[source] serde_json::Error),
    /// Two `session_meta` snapshot fields contradicted each other.
    #[error("Invalid session_meta snapshot: {0}")]
    InvalidSnapshot(String),
}

/// Stateful decoder for session body lines across supported format versions.
///
/// Current bodies are ordinary [`SessionRecord`] values. Format-2 bodies decode
/// through a JSON value so historical lines with duplicate `timestamp` fields
/// normalize to the item timestamp. Format-3 `init` lines are duplicate
/// metadata and yield no record; a format-3 `result` yields a synthetic
/// `task_start` and `task_complete` pair carrying the resolved task outcome and
/// usage.
pub struct SessionRecordDecoder {
    format: SessionFormat,
    session_id: String,
    header_timestamp: Timestamp,
    model: Option<String>,
    latest_v3_init_timestamp: Option<Timestamp>,
}

impl SessionRecordDecoder {
    /// Create a decoder for the body that follows `header`.
    pub fn new(header: &SessionHeader) -> Self {
        Self {
            format: header.format,
            session_id: header.session_id.clone(),
            header_timestamp: header.timestamp,
            model: header.model.clone(),
            latest_v3_init_timestamp: None,
        }
    }

    /// Decode one body line into zero, one, or two normalized records.
    pub fn decode(
        &mut self,
        text: &str,
    ) -> std::result::Result<Vec<SessionRecord>, serde_json::Error> {
        match self.format {
            SessionFormat::V4 => Ok(vec![serde_json::from_str(text)?]),
            SessionFormat::V2 => {
                let value: serde_json::Value = serde_json::from_str(text)?;
                Ok(vec![serde_json::from_value(value)?])
            },
            SessionFormat::V3 => self.decode_v3(text),
        }
    }

    fn decode_v3(
        &mut self,
        text: &str,
    ) -> std::result::Result<Vec<SessionRecord>, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(text)?;
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("init") => {
                if let Some(timestamp) = value
                    .get("timestamp")
                    .and_then(|raw| serde_json::from_value::<Timestamp>(raw.clone()).ok())
                {
                    self.latest_v3_init_timestamp = Some(timestamp);
                }
                Ok(Vec::new())
            },
            Some("result") => self.decode_v3_result(value),
            _ => Ok(vec![serde_json::from_value(value)?]),
        }
    }

    fn decode_v3_result(
        &self,
        value: serde_json::Value,
    ) -> std::result::Result<Vec<SessionRecord>, serde_json::Error> {
        let result: LegacyV3Result = serde_json::from_value(value.clone())?;
        if result.session_id != self.session_id {
            return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                "format-3 result session_id '{}' does not match session {}",
                result.session_id, self.session_id
            )));
        }
        let outcome = decode_legacy_v3_outcome(value)?;
        let task_id = LEGACY_RESULT_TASK_ID.to_string();
        let timestamp = self
            .latest_v3_init_timestamp
            .unwrap_or(self.header_timestamp);
        let start = SessionRecord::TaskStart(TaskStartData {
            session_id: self.session_id.clone(),
            task_id: task_id.clone(),
            prompt_id: None,
            timestamp,
            model: self.model.clone(),
            model_config: None,
            prompt_prefix: None,
        });
        let complete = SessionRecord::TaskComplete(TaskCompleteData {
            outcome,
            duration_ms: result.duration_ms,
            turn_count: result.turn_count,
            tool_call_count: None,
            session_id: result.session_id,
            task_id,
            usage: result.usage,
            permission_denials: result.permission_denials,
        });
        Ok(vec![start, complete])
    }
}

fn decode_legacy_v3_outcome(
    value: serde_json::Value,
) -> std::result::Result<TaskOutcome, serde_json::Error> {
    if value.get("subtype").and_then(serde_json::Value::as_str) == Some("error_max_turns") {
        let detail = value
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("max_turns limit reached")
            .to_owned();
        let result = value
            .get("result")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        return Ok(TaskOutcome::LimitExceeded {
            limit: "max_turns".to_owned(),
            detail,
            result,
        });
    }
    serde_json::from_value(value)
}

#[derive(Deserialize)]
struct LegacySessionHeader {
    format_version: u32,
    session_id: String,
    #[serde(default)]
    timestamp: Option<Timestamp>,
    working_directory: PathBuf,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyV3Result {
    duration_ms: u64,
    turn_count: u32,
    session_id: String,
    usage: Usage,
    #[serde(default)]
    permission_denials: Option<Vec<String>>,
}

/// Append one JSON object as a newline-terminated JSONL record and flush it.
pub fn append_json_record(
    writer: &mut impl Write,
    record: &impl Serialize,
) -> std::result::Result<(), JsonlWriteError> {
    serde_json::to_writer(&mut *writer, record).map_err(JsonlWriteError::Serialize)?;
    writer.write_all(b"\n").map_err(JsonlWriteError::Newline)?;
    writer.flush().map_err(JsonlWriteError::Flush)
}

/// A failed JSONL append, split by the operation that failed.
#[derive(Debug, thiserror::Error)]
pub enum JsonlWriteError {
    /// The record could not be serialized.
    #[error("Failed to serialize JSONL record")]
    Serialize(#[source] serde_json::Error),
    /// The terminating newline could not be written.
    #[error("Failed to write JSONL newline")]
    Newline(#[source] std::io::Error),
    /// The record could not be flushed.
    #[error("Failed to flush JSONL file")]
    Flush(#[source] std::io::Error),
}

/// The final, unterminated bytes of a JSONL file.
///
/// A newline-terminated line is never a tail: even a malformed one is a framed
/// record that readers report separately. The variants describe only the bytes
/// after the last newline, including the whole file when it has no newline.
///
/// Classification does not choose a repair policy. Session append keeps an
/// unterminated [`Self::CompleteObject`] only after validating it as a
/// session record, adding its missing newline; it truncates both partial
/// variants and any complete object that does not decode as a session record.
/// The telemetry sidecar truncates every unterminated tail, including a
/// complete object, because a telemetry record is not committed until its
/// newline is written. Callers must handle every variant explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTail {
    /// The file is empty or ends immediately after a newline.
    AtBoundary,
    /// The tail is valid UTF-8 and parses as a JSON object, but its newline was
    /// not written.
    CompleteObject { len: u64 },
    /// The tail is valid UTF-8 but is not a complete JSON object.
    Partial { len: u64 },
    /// The tail ends inside a multibyte UTF-8 character.
    PartialUtf8 { len: u64 },
}

impl FileTail {
    /// Classify the bytes after the last newline of `file`.
    ///
    /// The backward boundary scan is fixed-size. Only the final fragment is
    /// allocated whole, because deciding whether it is a complete object
    /// requires its bytes; a caller that only needs the length can ignore the
    /// classification.
    pub fn read(file: &File, len: u64) -> Result<Self> {
        let Some(bytes) = read_unterminated_tail(file, len)? else {
            return Ok(Self::AtBoundary);
        };
        let tail_len = u64::try_from(bytes.len())
            .map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
        if std::str::from_utf8(&bytes).is_err() {
            return Ok(Self::PartialUtf8 { len: tail_len });
        }
        if serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|value| value.is_object())
        {
            return Ok(Self::CompleteObject { len: tail_len });
        }
        Ok(Self::Partial { len: tail_len })
    }

    /// Number of bytes after the last newline, or zero at a record boundary.
    #[must_use]
    pub const fn unterminated_len(self) -> u64 {
        match self {
            Self::AtBoundary => 0,
            Self::CompleteObject { len } | Self::Partial { len } | Self::PartialUtf8 { len } => len,
        }
    }
}

/// Bytes inspected per backward window when locating a final record boundary.
const TAIL_WINDOW_BYTES: u64 = 8 * 1024;

/// Locate the start of the bytes after the last newline of a JSONL file.
///
/// Returns `None` when the file is empty or already ends at a record boundary.
/// The scan reads backwards in fixed-size windows, so memory use is bounded
/// regardless of file size or the length of an unterminated segment.
fn unterminated_tail_offset(file: &File, len: u64) -> Result<Option<u64>> {
    if len == 0 {
        return Ok(None);
    }

    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(TAIL_WINDOW_BYTES);
        let mut buffer = vec![
            0;
            usize::try_from(end - start)
                .map_err(|error| Error::new(ErrorKind::InvalidData, error))?
        ];
        let mut handle = file;
        handle.seek(SeekFrom::Start(start))?;
        handle.read_exact(&mut buffer)?;

        if let Some(last_newline) = buffer.iter().rposition(|byte| *byte == b'\n') {
            let offset = start + last_newline as u64 + 1;
            return Ok((offset < len).then_some(offset));
        }
        end = start;
    }
    Ok(Some(0))
}

/// Read the bytes after the last newline of a JSONL file.
///
/// Returns `None` when the file is empty or already ends at a record boundary.
/// The boundary scan is fixed-size; only the returned fragment is allocated
/// whole because [`FileTail`] classifies it.
fn read_unterminated_tail(file: &File, len: u64) -> Result<Option<Vec<u8>>> {
    let Some(offset) = unterminated_tail_offset(file, len)? else {
        return Ok(None);
    };
    let tail_len =
        usize::try_from(len - offset).map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
    let mut tail = vec![0; tail_len];
    let mut handle = file;
    handle.seek(SeekFrom::Start(offset))?;
    handle.read_exact(&mut tail)?;
    Ok(Some(tail))
}
