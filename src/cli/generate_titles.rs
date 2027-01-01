//! Bulk title generation for persisted sessions.

use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use futures::{StreamExt, stream};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::cli::session_discovery::{DiscoveryWarnings, for_each_session_file};
use crate::cli::sessions::{find_first_user_prompt, open_session};
use crate::cli::settings::load_settings;
use crate::cli::usage::{UsageTokens, format_tokens};
use crate::cli::{
    CHECK_CONFIG_MODEL, CHECK_SESSIONS_DIRECTORY, CHECK_SESSIONS_TITLE_FAILED, CliUsageError,
    CommandRunOptions, DiagnosticCheck, DiagnosticDocument, NoGateFlag, report_failure,
    settings_warnings,
};
use crate::clients::session_title;
use crate::config::session_metadata::{self, TitleSource, TitleState};
use crate::config::settings::LoadedSettings;
use crate::config::{DataDir, ResolvedModelConfig};
use crate::types::{Timestamp, Usage};

/// Maximum number of provider title requests in flight at once.
const MAX_CONCURRENT_TITLE_REQUESTS: usize = 4;

/// Generate titles for existing sessions in bulk.
#[derive(Clone, Debug, Parser)]
#[command(after_help = "\
Examples:
  cake sessions generate-titles
  cake sessions generate-titles --dry-run --limit 20
  cake sessions generate-titles --model fast
  cake sessions generate-titles --all --json")]
pub(super) struct GenerateTitlesCommand {
    /// Show which sessions would be processed without calling the provider
    #[arg(long, default_value_t = false)]
    pub(super) dry_run: bool,
    /// Process at most this many sessions, newest first
    #[arg(long, value_name = "N")]
    pub(super) limit: Option<NonZeroUsize>,
    /// Title model name from settings.toml
    #[arg(long, value_name = "NAME")]
    pub(super) model: Option<String>,
    /// Include sessions from every working directory
    #[arg(long, default_value_t = false)]
    pub(super) all: bool,
    /// Output the report as one diagnostic JSON document
    #[arg(long, default_value_t = false)]
    pub(super) json: bool,
    /// Explicitly bypass command-policy gates for this invocation
    #[command(flatten)]
    pub(super) no_gate: NoGateFlag,
}

/// The session working-directory scope a bulk run covers.
#[derive(Debug)]
enum TitleScope {
    Cwd(PathBuf),
    All,
}

impl TitleScope {
    const fn mode(&self) -> &'static str {
        match self {
            Self::Cwd(_) => "cwd",
            Self::All => "all",
        }
    }

    fn includes(&self, working_dir: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Cwd(cwd) => cwd.as_path() == working_dir,
        }
    }

    fn report(&self) -> ScopeReport {
        ScopeReport {
            mode: self.mode(),
            working_directory: match self {
                Self::Cwd(cwd) => Some(cwd.display().to_string()),
                Self::All => None,
            },
        }
    }

    const fn empty_message(&self) -> &'static str {
        match self {
            Self::Cwd(_) => "No sessions found for this directory.\n",
            Self::All => "No sessions found.\n",
        }
    }
}

/// The serialized scope object carried in `data.scope`.
#[derive(Debug, Serialize)]
struct ScopeReport {
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
}

/// Why bulk generation skipped a session.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TitleSkipReason {
    Manual,
    Generated,
    Generating,
    NoPrompt,
    Subagent,
}

/// Counts of skipped sessions by reason.
#[derive(Debug, Default, Serialize)]
struct SkipCounts {
    manual: usize,
    generated: usize,
    generating: usize,
    no_prompt: usize,
    subagent: usize,
}

impl SkipCounts {
    fn from_rows(rows: &[SkippedSessionRow]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            counts.record(row.reason);
        }
        counts
    }

    const fn record(&mut self, reason: TitleSkipReason) {
        match reason {
            TitleSkipReason::Manual => self.manual = self.manual.saturating_add(1),
            TitleSkipReason::Generated => self.generated = self.generated.saturating_add(1),
            TitleSkipReason::Generating => self.generating = self.generating.saturating_add(1),
            TitleSkipReason::NoPrompt => self.no_prompt = self.no_prompt.saturating_add(1),
            TitleSkipReason::Subagent => self.subagent = self.subagent.saturating_add(1),
        }
    }

    const fn total(&self) -> usize {
        self.manual
            .saturating_add(self.generated)
            .saturating_add(self.generating)
            .saturating_add(self.no_prompt)
            .saturating_add(self.subagent)
    }
}

/// One in-scope session that is eligible for title generation.
struct TitleCandidate {
    id: Uuid,
    session_id: String,
    timestamp: Timestamp,
    prompt: String,
}

/// One in-scope session that bulk generation skipped.
#[derive(Debug, Serialize)]
struct SkippedSessionRow {
    session_id: String,
    timestamp: Timestamp,
    reason: TitleSkipReason,
}

/// The classification of one discovered in-scope session.
enum FoundSession {
    Candidate(TitleCandidate),
    Skipped(SkippedSessionRow),
}

/// Outcome reported for one selected session.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TitleResultOutcome {
    Generated,
    WouldGenerate,
    Failed,
}

/// One selected session's reported outcome.
#[derive(Debug, Serialize)]
struct TitleResultRow {
    session_id: String,
    timestamp: Timestamp,
    outcome: TitleResultOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<UsageTokens>,
}

impl TitleResultRow {
    fn would_generate(candidate: TitleCandidate) -> Self {
        Self {
            session_id: candidate.session_id,
            timestamp: candidate.timestamp,
            outcome: TitleResultOutcome::WouldGenerate,
            title: None,
            error: None,
            usage: None,
        }
    }
}

/// Outcome of one concurrent title-generation task.
enum TaskOutcome {
    Generated {
        title: String,
        usage: Option<UsageTokens>,
    },
    Skipped(TitleSkipReason),
    Failed(String),
}

/// The serialized payload carried in `data`.
#[derive(Debug, Serialize)]
struct GenerateData<'a> {
    scope: ScopeReport,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    tokens: UsageTokens,
    skip_counts: &'a SkipCounts,
    sessions: &'a [TitleResultRow],
    skipped: &'a [SkippedSessionRow],
}

/// All state needed to render one bulk generation report.
struct GenerationReport {
    scope: TitleScope,
    dry_run: bool,
    model: Option<String>,
    session_count: usize,
    selected_count: usize,
    remaining: usize,
    tokens: UsageTokens,
    skip_counts: SkipCounts,
    results: Vec<TitleResultRow>,
    skipped: Vec<SkippedSessionRow>,
    warnings: DiscoveryWarnings,
    settings_warnings: Vec<String>,
}

impl GenerationReport {
    fn succeeded(&self) -> usize {
        self.results
            .iter()
            .filter(|row| row.outcome == TitleResultOutcome::Generated)
            .count()
    }

    fn failed(&self) -> usize {
        self.results
            .iter()
            .filter(|row| row.outcome == TitleResultOutcome::Failed)
            .count()
    }
}

/// Run `cake sessions generate-titles`.
pub(super) async fn run(
    data_dir: &DataDir,
    command: &GenerateTitlesCommand,
    options: &CommandRunOptions<'_>,
) -> anyhow::Result<()> {
    let current_dir = std::env::current_dir()
        .map_err(|error| anyhow::anyhow!("Failed to get current directory: {error}"))?;
    let scope = if command.all {
        TitleScope::All
    } else {
        TitleScope::Cwd(current_dir)
    };
    let (candidates, skipped, warnings) = discover_sessions(data_dir, &scope).map_err(|error| {
        report_failure(
            command.json,
            "sessions generate-titles",
            CHECK_SESSIONS_DIRECTORY,
            error,
        )
    })?;
    let session_count = candidates.len().saturating_add(skipped.len());
    let (selected, remaining) = select_candidates(candidates, command.limit);
    let selected_count = selected.len();
    let skip_counts = SkipCounts::from_rows(&skipped);
    let mut report = GenerationReport {
        scope,
        dry_run: command.dry_run,
        model: None,
        session_count,
        selected_count,
        remaining,
        tokens: UsageTokens::default(),
        skip_counts,
        results: Vec::new(),
        skipped,
        warnings,
        settings_warnings: Vec::new(),
    };

    if command.dry_run || selected.is_empty() {
        return emit_planned(&mut report, selected, command.json);
    }
    execute_generation(&mut report, data_dir, selected, command, options).await?;
    emit_final(&report, command.json)
}

fn emit_planned(
    report: &mut GenerationReport,
    selected: Vec<TitleCandidate>,
    json: bool,
) -> anyhow::Result<()> {
    report.results = selected
        .into_iter()
        .map(TitleResultRow::would_generate)
        .collect();
    emit_report(report, json)
}

async fn execute_generation(
    report: &mut GenerationReport,
    data_dir: &DataDir,
    selected: Vec<TitleCandidate>,
    command: &GenerateTitlesCommand,
    options: &CommandRunOptions<'_>,
) -> anyhow::Result<()> {
    let loaded = load_settings("sessions generate-titles", command.json, options)?;
    let settings = loaded.settings;
    let (model_name, config) = select_model(&settings, command, options).map_err(|error| {
        report_failure(
            command.json,
            "sessions generate-titles",
            CHECK_CONFIG_MODEL,
            error,
        )
    })?;
    report.model = Some(model_name);
    report.settings_warnings.clone_from(&settings.warnings);
    let outcomes = generate_selected(data_dir, config, selected).await;
    finish_report(report, outcomes);
    Ok(())
}

fn emit_final(report: &GenerationReport, json: bool) -> anyhow::Result<()> {
    emit_report(report, json)?;
    let failed = report.failed();
    if failed > 0 {
        anyhow::bail!("Failed to generate titles for {failed} session(s)");
    }
    Ok(())
}

/// Discover in-scope sessions newest first.
fn discover_sessions(
    data: &DataDir,
    scope: &TitleScope,
) -> anyhow::Result<(
    Vec<TitleCandidate>,
    Vec<SkippedSessionRow>,
    DiscoveryWarnings,
)> {
    let sessions_dir = data.sessions_dir();
    let mut warnings = DiscoveryWarnings::default();
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    for_each_session_file(
        &sessions_dir,
        &mut warnings,
        |path, warnings| match inspect_session(scope, path) {
            Ok(Some(FoundSession::Candidate(candidate))) => candidates.push(candidate),
            Ok(Some(FoundSession::Skipped(row))) => skipped.push(row),
            Ok(None) => {},
            Err(error) => warnings.warn_file(path, &error),
        },
    )?;
    sort_candidates(&mut candidates);
    sort_skipped(&mut skipped);
    Ok((candidates, skipped, warnings))
}

/// Inspect one session file and classify it for bulk title generation.
fn inspect_session(scope: &TitleScope, path: &Path) -> anyhow::Result<Option<FoundSession>> {
    let (header, mut reader) = open_session(path)?;
    let id = Uuid::parse_str(&header.session_id).with_context(|| {
        format!(
            "invalid session UUID '{}' in session header",
            header.session_id
        )
    })?;
    ensure_session_file_name(path, id)?;
    if !scope.includes(&header.working_directory) {
        return Ok(None);
    }
    let session_id = id.to_string();
    if header.lineage.is_child() {
        return Ok(Some(FoundSession::Skipped(SkippedSessionRow {
            session_id,
            timestamp: header.timestamp,
            reason: TitleSkipReason::Subagent,
        })));
    }
    if let Some(reason) = existing_skip_reason(path, id) {
        return Ok(Some(FoundSession::Skipped(SkippedSessionRow {
            session_id,
            timestamp: header.timestamp,
            reason,
        })));
    }
    let prompt = find_first_user_prompt(&mut reader, false).unwrap_or_default();
    if prompt.trim().is_empty() {
        return Ok(Some(FoundSession::Skipped(SkippedSessionRow {
            session_id,
            timestamp: header.timestamp,
            reason: TitleSkipReason::NoPrompt,
        })));
    }
    Ok(Some(FoundSession::Candidate(TitleCandidate {
        id,
        session_id,
        timestamp: header.timestamp,
        prompt: prompt.chars().take(2000).collect(),
    })))
}

/// Require a session file's name to carry the UUID in its header.
fn ensure_session_file_name(path: &Path, id: Uuid) -> anyhow::Result<()> {
    let file_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| Uuid::parse_str(stem).ok());
    anyhow::ensure!(
        file_id == Some(id),
        "session file name does not match session_meta session_id '{id}'"
    );
    Ok(())
}

/// Classify a session that is not eligible before any provider request.
fn existing_skip_reason(path: &Path, id: Uuid) -> Option<TitleSkipReason> {
    if let Some(metadata) = session_metadata::read(path, id) {
        match metadata.title_source {
            TitleSource::Manual => return Some(TitleSkipReason::Manual),
            TitleSource::Generated => return Some(TitleSkipReason::Generated),
            TitleSource::Fallback => {},
        }
    }
    (session_metadata::probe_title_state(path) == TitleState::Generating)
        .then_some(TitleSkipReason::Generating)
}

fn sort_candidates(candidates: &mut [TitleCandidate]) {
    candidates.sort_by(|left, right| {
        right
            .timestamp
            .cmp(&left.timestamp)
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
}

fn sort_skipped(skipped: &mut [SkippedSessionRow]) {
    skipped.sort_by(|left, right| {
        right
            .timestamp
            .cmp(&left.timestamp)
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
}

/// Apply the optional limit after eligible sessions are ordered newest first.
fn select_candidates(
    candidates: Vec<TitleCandidate>,
    limit: Option<NonZeroUsize>,
) -> (Vec<TitleCandidate>, usize) {
    let max = limit.map_or(usize::MAX, NonZeroUsize::get);
    let total = candidates.len();
    let selected: Vec<TitleCandidate> = candidates.into_iter().take(max).collect();
    let remaining = total.saturating_sub(selected.len());
    (selected, remaining)
}

/// Resolve the title model from flags and settings.
fn select_model(
    settings: &LoadedSettings,
    command: &GenerateTitlesCommand,
    options: &CommandRunOptions<'_>,
) -> anyhow::Result<(String, ResolvedModelConfig)> {
    let name = command
        .model
        .as_deref()
        .or(options.model)
        .or(settings.sessions.title_model.as_deref())
        .or(settings.default_model.as_deref())
        .ok_or_else(|| {
            CliUsageError::new(
                "Select a title model with --model or configure [sessions].title_model or default_model",
            )
        })?;
    let config = session_title::resolve(settings, name)
        .map_err(|error| CliUsageError::new(format!("{error:#}")))?;
    Ok((name.to_owned(), config))
}

/// Run selected title jobs with bounded provider concurrency, preserving
/// newest-first result order.
async fn generate_selected(
    data_dir: &DataDir,
    config: ResolvedModelConfig,
    selected: Vec<TitleCandidate>,
) -> Vec<(String, Timestamp, TaskOutcome)> {
    let config = Arc::new(config);
    let data = data_dir.clone();
    stream::iter(selected)
        .map(|candidate| {
            let config = Arc::clone(&config);
            let data = data.clone();
            async move {
                let outcome =
                    generate_candidate(config, data, candidate.id, candidate.prompt).await;
                (candidate.session_id, candidate.timestamp, outcome)
            }
        })
        .buffered(MAX_CONCURRENT_TITLE_REQUESTS)
        .collect()
        .await
}

async fn generate_candidate(
    config: Arc<ResolvedModelConfig>,
    data: DataDir,
    id: Uuid,
    prompt: String,
) -> TaskOutcome {
    match session_title::Job::new((*config).clone(), &data, id)
        .generate_if_untitled(prompt)
        .await
    {
        Ok(generated) => TaskOutcome::Generated {
            title: generated.title,
            usage: usage_tokens(&generated.usage),
        },
        Err(error) => classify_failure(&data, id, &error),
    }
}

fn usage_tokens(usage: &[Usage]) -> Option<UsageTokens> {
    if usage.is_empty() {
        return None;
    }
    let mut total = UsageTokens::default();
    for item in usage {
        total.add(UsageTokens::from_usage(item));
    }
    Some(total)
}

/// Classify a failed job as a skip when another title or writer won the race.
fn classify_failure(data: &DataDir, id: Uuid, error: &anyhow::Error) -> TaskOutcome {
    let path = data.session_path(id);
    if let Some(metadata) = session_metadata::read(&path, id) {
        match metadata.title_source {
            TitleSource::Manual => return TaskOutcome::Skipped(TitleSkipReason::Manual),
            TitleSource::Generated => return TaskOutcome::Skipped(TitleSkipReason::Generated),
            TitleSource::Fallback => {},
        }
    }
    if session_metadata::probe_title_state(&path) == TitleState::Generating {
        return TaskOutcome::Skipped(TitleSkipReason::Generating);
    }
    TaskOutcome::Failed(format!("{error:#}"))
}

/// Fold concurrent task outcomes into the report.
fn finish_report(report: &mut GenerationReport, outcomes: Vec<(String, Timestamp, TaskOutcome)>) {
    for (session_id, timestamp, outcome) in outcomes {
        match outcome {
            TaskOutcome::Generated { title, usage } => {
                if let Some(tokens) = usage {
                    report.tokens.add(tokens);
                }
                report.results.push(TitleResultRow {
                    session_id,
                    timestamp,
                    outcome: TitleResultOutcome::Generated,
                    title: Some(title),
                    error: None,
                    usage,
                });
            },
            TaskOutcome::Skipped(reason) => report.skipped.push(SkippedSessionRow {
                session_id,
                timestamp,
                reason,
            }),
            TaskOutcome::Failed(error) => report.results.push(TitleResultRow {
                session_id,
                timestamp,
                outcome: TitleResultOutcome::Failed,
                title: None,
                error: Some(error),
                usage: None,
            }),
        }
    }
    sort_skipped(&mut report.skipped);
    report.skip_counts = SkipCounts::from_rows(&report.skipped);
}

/// Emit the report as text or one diagnostic JSON document.
fn emit_report(report: &GenerationReport, json: bool) -> anyhow::Result<()> {
    if json {
        let checks = report_checks(report);
        let warning_count = report
            .warnings
            .warning_messages()
            .len()
            .saturating_add(report.settings_warnings.len());
        let summary = json!({
            "scope": report.scope.mode(),
            "dry_run": report.dry_run,
            "model": report.model,
            "session_count": report.session_count,
            "selected_count": report.selected_count,
            "succeeded": report.succeeded(),
            "failed": report.failed(),
            "skipped": report.skip_counts.total(),
            "remaining": report.remaining,
            "warning_count": warning_count,
        });
        let data = GenerateData {
            scope: report.scope.report(),
            dry_run: report.dry_run,
            model: report.model.as_deref(),
            tokens: report.tokens,
            skip_counts: &report.skip_counts,
            sessions: &report.results,
            skipped: &report.skipped,
        };
        print!(
            "{}",
            DiagnosticDocument::new("sessions generate-titles", summary, checks, data).render()?
        );
    } else {
        for warning in report.warnings.warning_messages() {
            eprintln!("warning: {warning}");
        }
        for warning in &report.settings_warnings {
            eprintln!("warning: {warning}");
        }
        print!("{}", format_report_text(report));
    }
    Ok(())
}

fn report_checks(report: &GenerationReport) -> Vec<DiagnosticCheck> {
    let mut checks = report.warnings.warning_checks();
    checks.extend(settings_warnings(&report.settings_warnings));
    for row in &report.results {
        if row.outcome == TitleResultOutcome::Failed {
            checks.push(DiagnosticCheck::error(
                CHECK_SESSIONS_TITLE_FAILED,
                format!(
                    "failed to generate title for {}: {}",
                    row.session_id,
                    row.error.as_deref().unwrap_or("unknown error")
                ),
            ));
        }
    }
    checks
}

fn format_report_text(report: &GenerationReport) -> String {
    if report.session_count == 0 {
        return report.scope.empty_message().to_owned();
    }
    let mut output = String::new();
    format_report_header(&mut output, report);
    for row in &report.results {
        format_result_row(&mut output, row);
    }
    format_report_footer(&mut output, report);
    output
}

fn format_report_header(output: &mut String, report: &GenerationReport) {
    if report.dry_run {
        let _ = writeln!(
            output,
            "Dry run: {} session(s) would generate titles.",
            report.selected_count
        )
        .ok();
    } else if report.selected_count == 0 {
        let _ = writeln!(output, "No sessions selected for title generation.").ok();
    } else {
        let model = report.model.as_deref().unwrap_or("unknown");
        let _ = writeln!(
            output,
            "Generating titles for {} session(s) with model {model}.",
            report.selected_count
        )
        .ok();
    }
}

fn format_result_row(output: &mut String, row: &TitleResultRow) {
    match row.outcome {
        TitleResultOutcome::Generated => {
            let _ = writeln!(
                output,
                "  {}  generated: {}",
                row.session_id,
                row.title.as_deref().unwrap_or_default()
            )
            .ok();
        },
        TitleResultOutcome::WouldGenerate => {
            let _ = writeln!(output, "  {}  would generate", row.session_id).ok();
        },
        TitleResultOutcome::Failed => {
            let _ = writeln!(
                output,
                "  {}  failed: {}",
                row.session_id,
                row.error.as_deref().unwrap_or_default()
            )
            .ok();
        },
    }
}

fn format_report_footer(output: &mut String, report: &GenerationReport) {
    if report.skip_counts.total() > 0 {
        let _ = writeln!(
            output,
            "Skipped: {} (manual {}, generated {}, generating {}, no prompt {}, subagent {})",
            report.skip_counts.total(),
            report.skip_counts.manual,
            report.skip_counts.generated,
            report.skip_counts.generating,
            report.skip_counts.no_prompt,
            report.skip_counts.subagent
        )
        .ok();
    }
    if report.remaining > 0 {
        let _ = writeln!(
            output,
            "Remaining: {} eligible session(s) not processed",
            report.remaining
        )
        .ok();
    }
    let _ = writeln!(
        output,
        "Summary: {} generated, {} failed, {} skipped",
        report.succeeded(),
        report.failed(),
        report.skip_counts.total()
    )
    .ok();
    let _ = writeln!(output, "Tokens: {}", format_tokens(report.tokens)).ok();
}
