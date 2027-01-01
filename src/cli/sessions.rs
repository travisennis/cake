use std::fmt::Write;
use std::io::BufRead;
use std::path::Path;

use crate::clients::session_title;
use crate::config::{
    session_metadata::{self, TitleSource, TitleState},
    settings::SettingsLoader,
};
use crate::types::{SessionLineage, Timestamp};
use anyhow::{Context, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;
use uuid::Uuid;

use crate::cli::generate_titles::GenerateTitlesCommand;
use crate::cli::session_discovery::{DiscoveryWarnings, for_each_session_file, header_error};
use crate::cli::{
    CHECK_SESSION_INPUT, CHECK_SESSIONS_DIRECTORY, CmdRunner, CommandRunOptions,
    DiagnosticDocument, NoGateFlag, ProjectFlags, report_failure,
};
use crate::config::DataDir;
use crate::config::session_jsonl::SessionHeader;

/// Session browsing commands.
#[derive(Clone, Debug, Parser)]
#[command(after_help = "\
Examples:
  cake sessions list --json | jq -r '.data.sessions[].session_id'
  cake --resume \"$(cake sessions list --json | jq -r '.data.sessions[0].session_id')\" \"continue\"")]
pub struct SessionsCommand {
    #[command(subcommand)]
    command: SessionsSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum SessionsSubcommand {
    /// Set a manual session title.
    Rename {
        /// Session UUID
        session_id: Uuid,
        /// One-line title of at most 72 characters
        title: String,
    },
    /// Generate a title from the first prompt using the configured provider.
    Title {
        /// Session UUID
        session_id: Uuid,
        /// Replace an existing generated title
        #[arg(long)]
        regenerate: bool,
        /// Explicitly bypass command-policy gates for this invocation
        #[command(flatten)]
        no_gate: NoGateFlag,
    },
    /// Generate titles for existing sessions in bulk
    GenerateTitles(GenerateTitlesCommand),
    /// List sessions for the current working directory or a session UUID
    #[command(after_help = "\
Examples:
  cake sessions list
  cake sessions list --json | jq -r '.data.sessions[].session_id'
  cake sessions list --session 550e8400-e29b-41d4-a716-446655440000 --json")]
    List {
        /// Read one session UUID instead of scanning the current working directory
        #[arg(long, value_name = "UUID")]
        session: Option<String>,
        /// Output the session list as one diagnostic JSON document
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

/// Failure `cake sessions list` reports before it can produce a listing.
#[derive(Debug, thiserror::Error)]
pub enum SessionListError {
    /// The `--session` value is not a valid UUID.
    #[error("invalid session UUID '{0}'")]
    InvalidUuid(String),
}

impl SessionListError {
    /// The process exit code that accompanies this failure.
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::InvalidUuid(_) => crate::exit_code::code::INPUT_ERROR,
        }
    }
}

impl SessionsCommand {
    /// Whether the selected command loads settings and accepts `--no-gate`.
    pub(crate) const fn accepts_no_gate(&self) -> bool {
        matches!(
            &self.command,
            SessionsSubcommand::Title { .. } | SessionsSubcommand::GenerateTitles(_)
        )
    }

    /// The one-run gate flag this command accepts; trust flags are rejected.
    pub(crate) const fn project_flags(&self) -> ProjectFlags {
        let no_gate = match &self.command {
            SessionsSubcommand::Title { no_gate, .. } => no_gate.no_gate,
            SessionsSubcommand::GenerateTitles(command) => command.no_gate.no_gate,
            SessionsSubcommand::Rename { .. } | SessionsSubcommand::List { .. } => false,
        };
        ProjectFlags {
            no_gate,
            ..ProjectFlags::NONE
        }
    }
}

impl CmdRunner for SessionsCommand {
    async fn run(&self, data_dir: &DataDir, options: &CommandRunOptions<'_>) -> anyhow::Result<()> {
        match &self.command {
            SessionsSubcommand::Rename { session_id, title } => {
                let path = data_dir.session_path(*session_id);
                drop(session_reader(&path, *session_id)?);
                session_metadata::save(&path, *session_id, title, TitleSource::Manual, Vec::new())
            },
            SessionsSubcommand::Title {
                session_id,
                regenerate,
                ..
            } => regenerate_title(data_dir, *session_id, *regenerate, options).await,
            SessionsSubcommand::GenerateTitles(command) => {
                crate::cli::generate_titles::run(data_dir, command, options).await
            },
            SessionsSubcommand::List { session, json } => {
                list_sessions_command(data_dir, session.as_deref(), *json)
            },
        }
    }
}

fn session_reader(
    path: &Path,
    id: Uuid,
) -> anyhow::Result<(SessionHeader, std::io::BufReader<std::fs::File>)> {
    let mut reader = std::io::BufReader::new(session_metadata::open_regular(path)?);
    let header = SessionHeader::read(&mut reader).map_err(header_error)?;
    ensure!(
        Uuid::parse_str(&header.session_id)? == id,
        "Session UUID mismatch"
    );
    Ok((header, reader))
}

async fn regenerate_title(
    data: &DataDir,
    id: Uuid,
    regenerate: bool,
    options: &CommandRunOptions<'_>,
) -> anyhow::Result<()> {
    let (header, mut reader) = session_reader(&data.session_path(id), id)?;
    reject_child_auto_title(&header, id)?;
    let prompt = find_first_user_prompt(&mut reader, false).context("No user prompt found")?;
    let settings = SettingsLoader::load_with_project_config(
        &std::env::current_dir()?,
        options.profile,
        options.no_gate,
        options.project_config_mode,
    )?
    .settings;
    let name = options
        .model
        .or(settings.sessions.title_model.as_deref())
        .or(settings.default_model.as_deref())
        .context("Select a title model with --model")?;
    let prompt: String = prompt.chars().take(2000).collect();
    let job = session_title::Job::new(session_title::resolve(&settings, name)?, data, id);
    let _title = if regenerate {
        job.generate(prompt).await
    } else {
        job.generate_if_untitled(prompt).await
    }?;
    Ok(())
}

fn reject_child_auto_title(header: &SessionHeader, id: Uuid) -> anyhow::Result<()> {
    ensure!(
        !header.lineage.is_child(),
        "session {id} is a subagent child session; automatic titles are disabled for child sessions. Use `cake sessions rename` to set a manual title."
    );
    Ok(())
}

/// List the sessions for the current working directory, or one session named
/// by UUID, as a table or as one diagnostic document when the machine flag is
/// set.
fn list_sessions_command(
    data_dir: &DataDir,
    session: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let (listing, empty_message) = if let Some(input) = session {
        let id = parse_session_list_uuid(input, json)?;
        (
            lookup_session(data_dir, id),
            format!("No session found for {id}."),
        )
    } else {
        let current_dir = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {e}"))?;
        let listing = list_sessions(data_dir, &current_dir).map_err(|error| {
            report_failure(json, "sessions list", CHECK_SESSIONS_DIRECTORY, error)
        })?;
        (listing, "No sessions found for this directory.".to_string())
    };
    if !json {
        for warning in listing.warnings.warning_messages() {
            eprintln!("warning: {warning}");
        }
    }
    print!("{}", render_sessions(&listing, &empty_message, json)?);
    Ok(())
}

/// Parse the named session UUID, reporting bad input with the shared
/// diagnostic-and-exit-code contract.
fn parse_session_list_uuid(input: &str, json: bool) -> anyhow::Result<Uuid> {
    Uuid::parse_str(input).map_err(|_parse_error| {
        report_failure(
            json,
            "sessions list",
            CHECK_SESSION_INPUT,
            SessionListError::InvalidUuid(input.to_string()).into(),
        )
    })
}

/// Lightweight session info extracted from a session file without loading
/// the full conversation history.
#[derive(Debug, Serialize)]
struct SessionInfo {
    /// Session UUID
    session_id: String,
    /// Timestamp from `session_meta`
    timestamp: Timestamp,
    /// The first user message content (truncated to a single line)
    first_prompt: String,
    title: String,
    title_source: TitleSource,
    title_state: TitleState,
    #[serde(flatten)]
    lineage: SessionLineage,
}

/// The sessions found for one working directory, plus discovery warnings.
#[derive(Debug, Default)]
struct SessionListing {
    sessions: Vec<SessionInfo>,
    warnings: DiscoveryWarnings,
}

/// Scan session files, filter by working directory, and return sorted session
/// info plus warnings for files that could not be inspected. Working-directory
/// filtering is intentional and stays quiet.
fn list_sessions(data_dir: &DataDir, working_dir: &Path) -> anyhow::Result<SessionListing> {
    let sessions_dir = data_dir.sessions_dir();
    let mut sessions = Vec::new();
    let mut warnings = DiscoveryWarnings::default();

    for_each_session_file(&sessions_dir, &mut warnings, |path, warnings| {
        collect_session(&mut sessions, warnings, path, working_dir);
    })?;

    sessions.sort_by(|left, right| {
        right
            .timestamp
            .cmp(&left.timestamp)
            .then_with(|| left.session_id.cmp(&right.session_id))
    });

    Ok(SessionListing { sessions, warnings })
}

/// Inspect one session file, recording a session or a discovery warning.
fn collect_session(
    sessions: &mut Vec<SessionInfo>,
    warnings: &mut DiscoveryWarnings,
    path: &Path,
    working_dir: &Path,
) {
    match read_session_info(path, working_dir) {
        Ok(Some(info)) => sessions.push(info),
        Ok(None) => {},
        Err(error) => warnings.warn_file(path, &error),
    }
}

/// Open a session file and decode its header, leaving the reader positioned
/// immediately after the header for body inspection.
pub(super) fn open_session(
    path: &Path,
) -> anyhow::Result<(SessionHeader, std::io::BufReader<std::fs::File>)> {
    let file = session_metadata::open_regular(path)
        .map_err(|error| anyhow::anyhow!("failed to open session file: {error}"))?;
    let mut reader = std::io::BufReader::new(file);
    let header = SessionHeader::read(&mut reader).map_err(header_error)?;
    Ok((header, reader))
}

/// Read a session file's metadata and first user prompt. `Ok(None)` means the
/// file is valid but belongs to another working directory; every other
/// discovery failure is returned with its cause.
fn read_session_info(path: &Path, working_dir: &Path) -> anyhow::Result<Option<SessionInfo>> {
    let (header, mut reader) = open_session(path)?;
    if header.working_directory != working_dir {
        return Ok(None);
    }
    Ok(Some(build_session_info(path, header, &mut reader)))
}

/// Read one named session without scanning the sessions directory. A missing
/// file is an empty listing; an unreadable or mismatched file is recorded as
/// a discovery warning.
fn lookup_session(data_dir: &DataDir, id: Uuid) -> SessionListing {
    let path = data_dir.session_path(id);
    let mut listing = SessionListing::default();
    match read_named_session(&path, id) {
        Ok(Some(info)) => listing.sessions.push(info),
        Ok(None) => {},
        Err(error) => listing.warnings.warn_file(&path, &error),
    }
    listing
}

/// Read one session file and require its header to name the requested UUID.
/// `Ok(None)` means the file does not exist.
fn read_named_session(path: &Path, id: Uuid) -> anyhow::Result<Option<SessionInfo>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {},
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let (header, mut reader) = open_session(path)?;
    let header_id = Uuid::parse_str(&header.session_id)?;
    ensure!(
        header_id == id,
        "session_meta session_id '{}' does not match requested session {id}",
        header.session_id
    );
    Ok(Some(build_session_info(path, header, &mut reader)))
}

/// Build a listing row from a decoded header and its positioned reader.
fn build_session_info(
    path: &Path,
    header: SessionHeader,
    reader: &mut std::io::BufReader<std::fs::File>,
) -> SessionInfo {
    let prompt = find_first_user_prompt(reader, true).unwrap_or_default();
    let first_prompt = prompt.lines().next().unwrap_or_default().to_owned();
    let (title, title_source) = Uuid::parse_str(&header.session_id)
        .ok()
        .and_then(|id| session_metadata::read(path, id))
        .map_or_else(
            || (fallback_title(&prompt), TitleSource::Fallback),
            |meta| (meta.title, meta.title_source),
        );
    let title_state = session_metadata::probe_title_state(path);
    let SessionHeader {
        session_id,
        timestamp,
        lineage,
        ..
    } = header;

    SessionInfo {
        session_id,
        timestamp,
        first_prompt,
        title,
        title_source,
        title_state,
        lineage,
    }
}

/// Read lines after the `session_meta` to find the first `message` with `role: "user"`.
/// Return the full text so title generation can use multiline requests.
pub(super) fn find_first_user_prompt(
    reader: &mut std::io::BufReader<std::fs::File>,
    include_undelivered: bool,
) -> Option<String> {
    let mut line = String::new();
    while reader.read_line(&mut line).ok()? > 0 {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            line.clear();
            continue;
        }

        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
            && value.get("type").and_then(|v| v.as_str()) == Some("message")
            && value.get("role").and_then(|v| v.as_str()) == Some("user")
            && (include_undelivered
                || value
                    .get("undelivered")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true))
            && let Some(content) = value.get("content").and_then(|v| v.as_str())
        {
            return Some(content.to_owned());
        }

        line.clear();
    }
    None
}

fn fallback_title(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| line.chars().any(char::is_alphanumeric))
        .unwrap_or("Untitled session");
    let clean = line.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_prompt(
        &clean
            .chars()
            .filter(|c| session_metadata::title_char_allowed(*c))
            .collect::<String>(),
        72,
    )
}

/// Render the session list as a formatted table or one diagnostic document.
fn render_sessions(
    listing: &SessionListing,
    empty_message: &str,
    json: bool,
) -> anyhow::Result<String> {
    if json {
        render_sessions_json(listing)
    } else {
        Ok(format_sessions_table(&listing.sessions, empty_message))
    }
}

fn format_sessions_table(sessions: &[SessionInfo], empty_message: &str) -> String {
    if sessions.is_empty() {
        return format!("{empty_message}\n");
    }

    let mut output = String::new();
    output.push_str("Sessions\n");
    output.push_str("-------\n");
    output.push('\n');

    for session in sessions {
        let date = session.timestamp.strftime("%Y-%m-%d %H:%M:%S UTC");
        let prompt_line = &session.title;
        let _ = writeln!(output, "{date}  {prompt_line}").ok();
        let _ = writeln!(output, "        {}", session.session_id).ok();
        output.push('\n');
    }

    output
}

/// Render the session list as one diagnostic document.
///
/// The order is the listing order, so the document is stable for a given set of
/// session files.
fn render_sessions_json(listing: &SessionListing) -> anyhow::Result<String> {
    let checks = listing.warnings.warning_checks();
    DiagnosticDocument::new(
        "sessions list",
        serde_json::json!({ "count": listing.sessions.len() }),
        checks,
        serde_json::json!({ "sessions": &listing.sessions }),
    )
    .render()
}

/// Truncate a prompt string to fit within the given limit, appending an
/// ellipsis when truncated.
///
/// `max_chars` counts Unicode scalar values, not bytes, so multi-byte
/// prompts (emoji, CJK) are cut to the same number of characters as ASCII
/// ones and the result is always valid UTF-8.
fn truncate_prompt(prompt: &str, max_chars: usize) -> String {
    if prompt.chars().count() <= max_chars {
        prompt.to_string()
    } else {
        let mut truncated = prompt
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        truncated.push('…');
        truncated
    }
}
