//! Published protocol schemas and the stream-json/1 conformance check.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::Value;

use crate::cli::{CmdRunner, CommandRunOptions};
use crate::config::DataDir;

/// The published stream-json/1 JSON Schema bytes, identical to
/// `docs/schemas/stream-json-1.schema.json`.
pub const STREAM_JSON_SCHEMA: &str = include_str!("../../docs/schemas/stream-json-1.schema.json");

/// Print published protocol schemas and validate newline-delimited records.
#[derive(Clone, Debug, Parser)]
#[command(after_help = "\
Examples:
  cake schema stream-json
  cake schema stream-json --validate docs/schemas/stream-json-1.fixtures/replay.jsonl --defs replay_record")]
pub struct SchemaCommand {
    #[command(subcommand)]
    command: SchemaSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
enum SchemaSubcommand {
    /// Print the published stream-json/1 JSON Schema
    StreamJson {
        /// Validate newline-delimited JSON records from PATH against the schema
        #[arg(long, value_name = "PATH")]
        validate: Option<PathBuf>,
        /// Record definition the validation check applies
        #[arg(long, value_enum, default_value_t = StreamJsonDefs::Record, requires = "validate")]
        defs: StreamJsonDefs,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StreamJsonDefs {
    /// All stream records in the full union
    #[value(name = "record")]
    Record,
    /// Live one-shot and serve stream records
    #[value(name = "live_record")]
    LiveRecord,
    /// Replay records
    #[value(name = "replay_record")]
    ReplayRecord,
}

impl StreamJsonDefs {
    const fn pointer(self) -> &'static str {
        match self {
            Self::Record => "#/$defs/record",
            Self::LiveRecord => "#/$defs/live_record",
            Self::ReplayRecord => "#/$defs/replay_record",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Record => "record",
            Self::LiveRecord => "live_record",
            Self::ReplayRecord => "replay_record",
        }
    }
}

impl SchemaCommand {
    /// Print the schema or validate one newline-delimited fixture file.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded schema is invalid, the record file
    /// cannot be read, a line is not JSON, or a record fails validation.
    pub(crate) fn run_embedded(&self) -> anyhow::Result<()> {
        match &self.command {
            SchemaSubcommand::StreamJson { validate, defs } => validate
                .as_deref()
                .map_or_else(print_stream_json_schema, |path| {
                    validate_stream_json_records(path, *defs)
                }),
        }
    }
}

impl CmdRunner for SchemaCommand {
    async fn run(
        &self,
        _data_dir: &DataDir,
        _options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        std::future::ready(()).await;
        self.run_embedded()
    }
}

fn print_stream_json_schema() -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(STREAM_JSON_SCHEMA.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(anyhow::anyhow!(
            "failed to write stream-json/1 schema: {error}"
        )),
    }
}

fn validate_stream_json_records(path: &Path, defs: StreamJsonDefs) -> anyhow::Result<()> {
    let validator = stream_json_validator(defs)?;
    let contents = std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("failed to read '{}': {error}", path.display()))?;
    let mut validated = 0usize;
    for (index, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line).map_err(|error| {
            anyhow::anyhow!("{}:{}: invalid JSON: {error}", path.display(), index + 1)
        })?;
        if let Some(error) = validator.iter_errors(&record).next() {
            let location = error.instance_path();
            let detail = if location.as_str().is_empty() {
                error.to_string()
            } else {
                format!("at {location}: {error}")
            };
            anyhow::bail!(
                "{}:{}: record does not validate against stream-json-1 #/$defs/{}: {detail}",
                path.display(),
                index + 1,
                defs.label()
            );
        }
        validated += 1;
    }
    println!(
        "validated {validated} record(s) against stream-json-1 #/$defs/{}",
        defs.label()
    );
    Ok(())
}

fn stream_json_validator(defs: StreamJsonDefs) -> anyhow::Result<jsonschema::Validator> {
    let mut schema: Value = serde_json::from_str(STREAM_JSON_SCHEMA).map_err(|error| {
        anyhow::anyhow!("embedded stream-json/1 schema is not valid JSON: {error}")
    })?;
    let object = schema
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("embedded stream-json/1 schema is not a JSON object"))?;
    object.remove("oneOf");
    object.insert(
        "$ref".to_string(),
        Value::String(defs.pointer().to_string()),
    );
    jsonschema::draft202012::new(&schema).map_err(|error| {
        anyhow::anyhow!("embedded stream-json/1 schema is not valid draft 2020-12: {error}")
    })
}
