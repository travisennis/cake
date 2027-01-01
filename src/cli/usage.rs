//! `cake usage` — read-only cached token aggregates over persisted sessions.
//!
//! The command scans session files through the shared discovery and framing
//! plumbing without locking, repairing, or writing them. It sums only the
//! `usage` carried by valid `task_complete` records, once per completion, and
//! never sums `turn_usage`, compaction summaries, or telemetry records.

use std::fmt::Write;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use clap::Parser;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cli::session_discovery::{DiscoveryWarnings, for_each_session_file, header_error};
use crate::cli::{
    CHECK_SESSION_INPUT, CHECK_SESSION_PARTIAL_TAIL, CHECK_SESSIONS_DIRECTORY,
    CHECK_USAGE_NO_READABLE_SESSIONS, CmdRunner, CommandRunOptions, DiagnosticCheck,
    DiagnosticDocument, report_failure,
};
use crate::config::DataDir;
use crate::config::session_jsonl::{
    FramedSessionLine, SessionFramer, SessionHeader, SessionRecordDecoder,
};
use crate::types::compaction::CompactionRecordTracker;
use crate::types::session::{SessionRecord, SessionSequence};
use crate::types::{SessionLineage, Timestamp, Usage};

/// Report cached session token usage.
#[derive(Clone, Debug, Parser)]
#[command(after_help = "\
Examples:
  cake usage
  cake usage --json | jq '.data.totals'
  cake usage --all --json
  cake usage --session 550e8400-e29b-41d4-a716-446655440000 --json")]
pub struct UsageCommand {
    /// Include sessions from every working directory
    #[arg(long, default_value_t = false, conflicts_with = "session")]
    all: bool,
    /// Report one session UUID
    #[arg(long, value_name = "UUID", conflicts_with = "all")]
    session: Option<String>,
    /// Output usage as one diagnostic JSON document
    #[arg(long, default_value_t = false)]
    json: bool,
}

/// Failures `cake usage` reports before it can produce a usage document.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    /// The invocation's session input or named session is invalid or missing.
    #[error("{0}")]
    Input(String),
    /// No matching session could be read.
    #[error("{0}")]
    Read(String),
}

impl UsageError {
    /// The process exit code that accompanies this failure.
    pub const fn exit_code(&self) -> u8 {
        use crate::exit_code::code;
        match self {
            Self::Input(_) => code::INPUT_ERROR,
            Self::Read(_) => code::AGENT_ERROR,
        }
    }
}

impl CmdRunner for UsageCommand {
    async fn run(
        &self,
        data_dir: &DataDir,
        _options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        std::future::ready(()).await;
        usage_command(data_dir, self)
    }
}

/// The scope a usage invocation reports over.
#[derive(Debug, Clone)]
enum UsageScope {
    Cwd(PathBuf),
    All,
    Session(Uuid),
}

impl UsageScope {
    const fn mode(&self) -> &'static str {
        match self {
            Self::Cwd(_) => "cwd",
            Self::All => "all",
            Self::Session(_) => "session",
        }
    }

    fn data(&self) -> ScopeData {
        let (working_directory, session_id) = match self {
            Self::Cwd(path) => (Some(path.display().to_string()), None),
            Self::All => (None, None),
            Self::Session(uuid) => (None, Some(uuid.to_string())),
        };
        ScopeData {
            mode: self.mode(),
            working_directory,
            session_id,
        }
    }
}

/// The serialized scope object carried in `data.scope`.
#[derive(Debug, Clone, Serialize)]
struct ScopeData {
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
}

/// Token totals in the same flattened shape `debug session` reports.
#[expect(
    clippy::struct_field_names,
    reason = "the fields mirror the provider usage vocabulary"
)]
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub(super) struct UsageTokens {
    input_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
}

impl UsageTokens {
    pub(super) fn from_usage(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_tokens: usage.input_tokens_details.cached_tokens.unwrap_or(0),
            cache_write_tokens: usage.input_tokens_details.cache_write_tokens.unwrap_or(0),
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.output_tokens_details.reasoning_tokens.unwrap_or(0),
            total_tokens: usage.total_tokens,
        }
    }

    pub(super) const fn add(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

/// One readable session's task counts and reported usage.
#[derive(Debug, Clone, Serialize)]
struct SessionUsageRow {
    session_id: String,
    timestamp: Timestamp,
    task_count: u64,
    reported_task_count: u64,
    unreported_task_count: u64,
    usage: Option<UsageTokens>,
    #[serde(flatten)]
    lineage: SessionLineage,
}

/// The `data` payload of a usage diagnostic document.
#[derive(Debug, Serialize)]
struct UsageData<'a> {
    scope: ScopeData,
    totals: Option<UsageTokens>,
    sessions: &'a [SessionUsageRow],
}

/// One completed usage scan plus the warnings it collected.
#[derive(Debug)]
struct UsageReport {
    scope: UsageScope,
    totals: Option<UsageTokens>,
    sessions: Vec<SessionUsageRow>,
    warnings: DiscoveryWarnings,
}

/// Why a usage scan could not produce a report.
#[derive(Debug)]
enum UsageFailure {
    Input(UsageError),
    Directory(anyhow::Error),
    NoReadable {
        message: String,
        scope: UsageScope,
        warnings: DiscoveryWarnings,
    },
}

/// Task counts accumulated while scanning one session body.
#[derive(Debug, Default, Clone, Copy)]
struct BodyTotals {
    task_count: u64,
    reported_task_count: u64,
    usage: Option<UsageTokens>,
}

impl BodyTotals {
    fn observe(&mut self, record: &SessionRecord) {
        match record {
            SessionRecord::TaskStart(_) => self.task_count += 1,
            SessionRecord::TaskComplete(data) => {
                self.reported_task_count += 1;
                let tokens = UsageTokens::from_usage(&data.usage);
                match &mut self.usage {
                    Some(total) => total.add(tokens),
                    None => self.usage = Some(tokens),
                }
            },
            _ => {},
        }
    }
}

/// Aggregated counts for the summary and text header.
#[derive(Debug, Default)]
struct UsageCounts {
    tasks: u64,
    reported: u64,
    unreported: u64,
}

impl UsageCounts {
    fn from_sessions(sessions: &[SessionUsageRow]) -> Self {
        let mut counts = Self::default();
        for session in sessions {
            counts.tasks += session.task_count;
            counts.reported += session.reported_task_count;
            counts.unreported += session.unreported_task_count;
        }
        counts
    }
}

/// Result of scanning one session body.
struct BodyScan {
    totals: BodyTotals,
    partial_tail: Option<String>,
}

/// One scanned session row plus any ignored partial-tail warning.
struct ScannedSession {
    row: SessionUsageRow,
    partial_tail: Option<String>,
}

/// Whether a session file matched the requested scope.
enum ScanStatus {
    Skipped,
    Matched(Box<ScannedSession>),
}

/// A session scan failure plus whether the file was known to match the scope.
struct ScanError {
    matched: bool,
    error: anyhow::Error,
}

impl ScanError {
    const fn new(matched: bool, error: anyhow::Error) -> Self {
        Self { matched, error }
    }
}

/// Run `cake usage` for the resolved scope and emit the result.
fn usage_command(data_dir: &DataDir, command: &UsageCommand) -> anyhow::Result<()> {
    let json = command.json;
    let scope = resolve_scope(command)?;
    match collect_usage(data_dir, &scope) {
        Ok(report) => emit_usage(&report, json),
        Err(UsageFailure::Input(error)) => Err(report_failure(
            json,
            "usage",
            CHECK_SESSION_INPUT,
            error.into(),
        )),
        Err(UsageFailure::Directory(error)) => Err(report_failure(
            json,
            "usage",
            CHECK_SESSIONS_DIRECTORY,
            error,
        )),
        Err(UsageFailure::NoReadable {
            message,
            scope,
            warnings,
        }) => Err(report_no_readable(json, &scope, &warnings, &message)),
    }
}

/// Resolve the scope from the command flags, reporting invalid session input.
fn resolve_scope(command: &UsageCommand) -> anyhow::Result<UsageScope> {
    if command.all {
        return Ok(UsageScope::All);
    }
    if let Some(input) = command.session.as_deref() {
        let uuid = Uuid::parse_str(input).map_err(|_parse_error| {
            let error = UsageError::Input(format!("invalid session UUID '{input}'"));
            report_failure(command.json, "usage", CHECK_SESSION_INPUT, error.into())
        })?;
        return Ok(UsageScope::Session(uuid));
    }
    let cwd = std::env::current_dir()
        .map_err(|error| anyhow::anyhow!("Failed to get current directory: {error}"))?;
    Ok(UsageScope::Cwd(cwd))
}

fn collect_usage(data_dir: &DataDir, scope: &UsageScope) -> Result<UsageReport, UsageFailure> {
    match scope {
        UsageScope::Session(uuid) => collect_named_usage(data_dir, scope, *uuid),
        UsageScope::Cwd(_) | UsageScope::All => collect_directory_usage(data_dir, scope),
    }
}

fn collect_directory_usage(
    data_dir: &DataDir,
    scope: &UsageScope,
) -> Result<UsageReport, UsageFailure> {
    let sessions_dir = data_dir.sessions_dir();
    let mut warnings = DiscoveryWarnings::default();
    let mut sessions = Vec::new();
    let mut matched_failures = 0_usize;

    for_each_session_file(&sessions_dir, &mut warnings, |path, warnings| {
        collect_directory_session(path, scope, warnings, &mut sessions, &mut matched_failures);
    })
    .map_err(UsageFailure::Directory)?;

    sessions.sort_by(|left, right| {
        right
            .timestamp
            .cmp(&left.timestamp)
            .then_with(|| left.session_id.cmp(&right.session_id))
    });

    if sessions.is_empty() && matched_failures > 0 {
        return Err(UsageFailure::NoReadable {
            message: format!(
                "no readable sessions matched the requested scope ({matched_failures} matching candidates failed)"
            ),
            scope: scope.clone(),
            warnings,
        });
    }

    let totals = aggregate_usage(&sessions);
    Ok(UsageReport {
        scope: scope.clone(),
        totals,
        sessions,
        warnings,
    })
}

fn collect_directory_session(
    path: &Path,
    scope: &UsageScope,
    warnings: &mut DiscoveryWarnings,
    sessions: &mut Vec<SessionUsageRow>,
    matched_failures: &mut usize,
) {
    match scan_session_path(path, scope) {
        Ok(ScanStatus::Matched(scanned)) => {
            let ScannedSession { row, partial_tail } = *scanned;
            if let Some(message) = partial_tail {
                warnings.warn(CHECK_SESSION_PARTIAL_TAIL, message);
            }
            sessions.push(row);
        },
        Ok(ScanStatus::Skipped) => {},
        Err(failure) => {
            warnings.warn_file(path, &failure.error);
            if failure.matched {
                *matched_failures += 1;
            }
        },
    }
}

fn collect_named_usage(
    data_dir: &DataDir,
    scope: &UsageScope,
    uuid: Uuid,
) -> Result<UsageReport, UsageFailure> {
    let path = data_dir.session_path(uuid);
    let file = match crate::config::session_metadata::open_regular(&path) {
        Ok(file) => file,
        Err(error) if io_error_kind(&error) == Some(std::io::ErrorKind::NotFound) => {
            return Err(UsageFailure::Input(UsageError::Input(format!(
                "session not found: {uuid}"
            ))));
        },
        Err(error) => {
            return Err(named_no_readable(
                scope,
                uuid,
                &format!("cannot open session file {}: {error:#}", path.display()),
            ));
        },
    };

    let status = scan_open_session(&path, file, scope)
        .map_err(|failure| named_no_readable(scope, uuid, &format!("{:#}", failure.error)))?;
    let ScanStatus::Matched(scanned) = status else {
        return Err(named_no_readable(
            scope,
            uuid,
            "session file did not match the requested session",
        ));
    };

    let ScannedSession { row, partial_tail } = *scanned;
    let mut warnings = DiscoveryWarnings::default();
    if let Some(message) = partial_tail {
        warnings.warn(CHECK_SESSION_PARTIAL_TAIL, message);
    }
    let sessions = vec![row];
    let totals = aggregate_usage(&sessions);
    Ok(UsageReport {
        scope: scope.clone(),
        totals,
        sessions,
        warnings,
    })
}

fn named_no_readable(scope: &UsageScope, uuid: Uuid, message: &str) -> UsageFailure {
    UsageFailure::NoReadable {
        message: format!("cannot read session {uuid}: {message}"),
        scope: scope.clone(),
        warnings: DiscoveryWarnings::default(),
    }
}

fn scan_session_path(path: &Path, scope: &UsageScope) -> Result<ScanStatus, ScanError> {
    let matched = !matches!(scope, UsageScope::Cwd(_));
    let file = crate::config::session_metadata::open_regular(path).map_err(|error| {
        ScanError::new(
            matched,
            anyhow::anyhow!("failed to open session file: {error:#}"),
        )
    })?;
    scan_open_session(path, file, scope)
}

fn io_error_kind(error: &anyhow::Error) -> Option<std::io::ErrorKind> {
    error
        .downcast_ref::<std::io::Error>()
        .map(std::io::Error::kind)
}

fn scan_open_session(
    path: &Path,
    file: fs::File,
    scope: &UsageScope,
) -> Result<ScanStatus, ScanError> {
    let mut framer = SessionFramer::new(BufReader::new(file));
    let header = SessionHeader::read_framed(&mut framer).map_err(|error| {
        let matched = !matches!(scope, UsageScope::Cwd(_));
        ScanError::new(matched, header_error(error))
    })?;
    let header_id = header.parsed_session_id().map_err(|error| {
        let matched = !matches!(scope, UsageScope::Cwd(_));
        ScanError::new(
            matched,
            anyhow::anyhow!(
                "invalid session UUID '{}' in session header: {error}",
                header.session_id
            ),
        )
    })?;

    match scope {
        UsageScope::Cwd(working_dir)
            if header.working_directory.as_path() != working_dir.as_path() =>
        {
            return Ok(ScanStatus::Skipped);
        },
        UsageScope::Session(uuid) if header_id != *uuid => {
            return Err(ScanError::new(
                true,
                anyhow::anyhow!(
                    "session_meta session_id '{}' does not match requested session {uuid}",
                    header.session_id
                ),
            ));
        },
        _ => {},
    }

    let session_id = header_id.to_string();
    let body = scan_body(path, &mut framer, &header, &session_id)
        .map_err(|error| ScanError::new(true, error))?;
    Ok(ScanStatus::Matched(Box::new(ScannedSession {
        row: session_row(&header, &body.totals),
        partial_tail: body.partial_tail,
    })))
}

fn scan_body(
    path: &Path,
    framer: &mut SessionFramer<BufReader<fs::File>>,
    header: &SessionHeader,
    session_id: &str,
) -> anyhow::Result<BodyScan> {
    let mut sequence = SessionSequence::new();
    sequence
        .observe(header.meta.sequence_event())
        .map_err(|error| anyhow::anyhow!("invalid session record sequence: {error}"))?;
    let mut decoder = SessionRecordDecoder::new(header);
    let mut compaction = CompactionRecordTracker::default();
    let mut totals = BodyTotals::default();
    let mut partial_tail = None;

    while let Some(line) = framer
        .next_record()
        .map_err(|error| anyhow::anyhow!("failed to read session file: {error}"))?
    {
        if let Some(warning) = scan_line(
            path,
            &line,
            &mut sequence,
            &mut totals,
            &mut decoder,
            session_id,
            &mut compaction,
        )? {
            partial_tail = Some(warning);
            break;
        }
    }

    Ok(BodyScan {
        totals,
        partial_tail,
    })
}

fn scan_line(
    path: &Path,
    line: &FramedSessionLine,
    sequence: &mut SessionSequence,
    totals: &mut BodyTotals,
    decoder: &mut SessionRecordDecoder,
    session_id: &str,
    compaction: &mut CompactionRecordTracker,
) -> anyhow::Result<Option<String>> {
    let Some(text) = line.text.as_deref() else {
        return Ok(Some(format!(
            "ignored partial final session record in {}: line {} ends inside a multibyte character",
            path.display(),
            line.line_number
        )));
    };
    let parsed = match decoder.decode(text) {
        Ok(parsed) => parsed,
        Err(error) if line.partial_tail => {
            return Ok(Some(format!(
                "ignored partial final session record in {}: {error}",
                path.display()
            )));
        },
        Err(error) => {
            return Err(anyhow::anyhow!(
                "invalid session record on line {}: {error}",
                line.line_number
            ));
        },
    };
    for record in parsed {
        if let Some(found) = record.session_id()
            && found != session_id
        {
            return Err(anyhow::anyhow!(
                "invalid session record on line {}: session_id '{}' does not match session {session_id}",
                line.line_number,
                found
            ));
        }
        compaction.observe_record(&record).map_err(|error| {
            anyhow::anyhow!(
                "invalid compaction record on line {}: {error:#}",
                line.line_number
            )
        })?;
        sequence.observe(record.sequence_event()).map_err(|error| {
            anyhow::anyhow!(
                "invalid session record sequence on line {}: {error}",
                line.line_number
            )
        })?;
        totals.observe(&record);
    }
    Ok(None)
}

fn session_row(header: &SessionHeader, totals: &BodyTotals) -> SessionUsageRow {
    let unreported_task_count = totals.task_count.saturating_sub(totals.reported_task_count);
    SessionUsageRow {
        session_id: header.session_id.clone(),
        timestamp: header.timestamp,
        task_count: totals.task_count,
        reported_task_count: totals.reported_task_count,
        unreported_task_count,
        usage: totals.usage,
        lineage: header.lineage.clone(),
    }
}

fn aggregate_usage(sessions: &[SessionUsageRow]) -> Option<UsageTokens> {
    sessions
        .iter()
        .filter_map(|session| session.usage)
        .reduce(|mut total, usage| {
            total.add(usage);
            total
        })
}

fn emit_usage(report: &UsageReport, json: bool) -> anyhow::Result<()> {
    if json {
        print!("{}", render_usage_json(report)?);
    } else {
        for warning in report.warnings.warning_messages() {
            eprintln!("warning: {warning}");
        }
        print!("{}", format_usage_text(report));
    }
    Ok(())
}

fn render_usage_json(report: &UsageReport) -> anyhow::Result<String> {
    let checks = report.warnings.warning_checks();
    let summary = usage_summary(&report.scope, &report.sessions, checks.len());
    let data = UsageData {
        scope: report.scope.data(),
        totals: report.totals,
        sessions: &report.sessions,
    };
    DiagnosticDocument::new("usage", summary, checks, data).render()
}

fn usage_summary(scope: &UsageScope, sessions: &[SessionUsageRow], warning_count: usize) -> Value {
    let counts = UsageCounts::from_sessions(sessions);
    json!({
        "scope": scope.mode(),
        "session_count": sessions.len(),
        "task_count": counts.tasks,
        "reported_task_count": counts.reported,
        "unreported_task_count": counts.unreported,
        "warning_count": warning_count,
    })
}

fn report_no_readable(
    json: bool,
    scope: &UsageScope,
    warnings: &DiscoveryWarnings,
    message: &str,
) -> anyhow::Error {
    if json {
        let mut checks = warnings.warning_checks();
        let warning_count = checks.len();
        checks.push(DiagnosticCheck::error(
            CHECK_USAGE_NO_READABLE_SESSIONS,
            message,
        ));
        let summary = usage_summary(scope, &[], warning_count);
        let data = UsageData {
            scope: scope.data(),
            totals: None,
            sessions: &[],
        };
        DiagnosticDocument::new("usage", summary, checks, data).print();
    } else {
        for warning in warnings.warning_messages() {
            eprintln!("warning: {warning}");
        }
    }
    UsageError::Read(message.to_string()).into()
}

fn format_usage_text(report: &UsageReport) -> String {
    if report.sessions.is_empty() {
        return empty_usage_message(&report.scope).to_string();
    }

    let counts = UsageCounts::from_sessions(&report.sessions);
    let mut output = String::new();
    let _ = writeln!(
        output,
        "{} ({} sessions)",
        scope_label(&report.scope),
        report.sessions.len()
    )
    .ok();
    let _ = writeln!(
        output,
        "Tasks: {} ({} reported, {} unreported)",
        counts.tasks, counts.reported, counts.unreported
    )
    .ok();
    match report.totals {
        Some(tokens) => {
            let _ = writeln!(output, "Totals: {}", format_tokens(tokens)).ok();
        },
        None => {
            let _ = writeln!(output, "Totals: no reported task usage").ok();
        },
    }
    output.push('\n');
    for session in &report.sessions {
        format_session_row(&mut output, session);
    }
    output
}

fn format_session_row(output: &mut String, session: &SessionUsageRow) {
    let date = session.timestamp.strftime("%Y-%m-%d %H:%M:%S UTC");
    let _ = writeln!(output, "{date}  {}", session.session_id).ok();
    let _ = writeln!(
        output,
        "  tasks: {} ({} reported, {} unreported)",
        session.task_count, session.reported_task_count, session.unreported_task_count
    )
    .ok();
    match session.usage {
        Some(tokens) => {
            let _ = writeln!(output, "  usage: {}", format_tokens(tokens)).ok();
        },
        None => {
            let _ = writeln!(output, "  usage: no reported task usage").ok();
        },
    }
    output.push('\n');
}

pub(super) fn format_tokens(tokens: UsageTokens) -> String {
    format!(
        "input {}, cached {}, cache write {}, output {}, reasoning {}, total {}",
        tokens.input_tokens,
        tokens.cached_tokens,
        tokens.cache_write_tokens,
        tokens.output_tokens,
        tokens.reasoning_tokens,
        tokens.total_tokens
    )
}

fn scope_label(scope: &UsageScope) -> String {
    match scope {
        UsageScope::Cwd(path) => format!("Usage for {}", path.display()),
        UsageScope::All => "Usage for all sessions".to_string(),
        UsageScope::Session(uuid) => format!("Usage for session {uuid}"),
    }
}

const fn empty_usage_message(scope: &UsageScope) -> &'static str {
    match scope {
        UsageScope::Cwd(_) => "No sessions found for this directory.\n",
        UsageScope::All | UsageScope::Session(_) => "No sessions found.\n",
    }
}
