//! `cake init` subcommand: create explicit, reviewable project scaffolding or
//! the global settings file.
//!
//! Project mode creates `.cake/` and a commented, behavior-preserving
//! `.cake/settings.toml`. `--hooks` also creates an inert
//! `.cake/hooks.json.example` trusted-hook reference. Global mode creates
//! `<config>/cake/settings.toml` from interactive prompts or explicit flags;
//! `--template` writes a commented reference instead. Version 1 has no force or
//! merge mode: if any planned target already exists, nothing is written and the
//! command fails, so re-running after a successful initialization is a safe
//! no-op refusal.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Parser;
use thiserror::Error;

use crate::cli::{CliUsageError, CmdRunner, CommandRunOptions};
use crate::config::DataDir;
use crate::config::ModelDefinition;
use crate::config::model::canonicalize_base_url;

/// Create `.cake/` project scaffolding or the global settings file.
#[derive(Clone, Debug, Parser)]
pub struct InitCommand {
    /// Also create an inert `.cake/hooks.json.example` trusted-hook reference
    #[arg(long, conflicts_with = "global")]
    hooks: bool,
    /// Create the global `<config>/cake/settings.toml` instead of project scaffolding
    #[arg(long, conflicts_with = "hooks")]
    global: bool,
    /// With `--global`, write a commented reference instead of creating a model
    #[arg(
        long,
        requires = "global",
        conflicts_with_all = ["name", "model_id", "base_url", "api_key_env", "api_type"]
    )]
    template: bool,
    /// With `--global`, the model entry name
    #[arg(long, requires = "global", value_name = "NAME")]
    name: Option<String>,
    /// With `--global`, the provider model identifier
    #[arg(long = "model-id", requires = "global", value_name = "ID")]
    model_id: Option<String>,
    /// With `--global`, the OpenAI-compatible base URL
    #[arg(long, requires = "global", value_name = "URL")]
    base_url: Option<String>,
    /// With `--global`, the environment variable that holds the API key
    #[arg(long, requires = "global", value_name = "VAR")]
    api_key_env: Option<String>,
    /// With `--global`, `chat_completions` or `responses`
    #[arg(long, requires = "global", value_name = "TYPE")]
    api_type: Option<String>,
}

impl CmdRunner for InitCommand {
    async fn run(
        &self,
        _data_dir: &DataDir,
        _options: &CommandRunOptions<'_>,
    ) -> anyhow::Result<()> {
        std::future::ready(()).await;
        if self.global {
            let outcome = if self.template {
                initialize_global(None)?
            } else {
                let spec = self.global_model_spec()?;
                initialize_global(Some(&spec))?
            };
            print!("{outcome}");
            return Ok(());
        }
        let current_dir = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {e}"))?;
        let outcome = initialize(&current_dir, self.hooks)?;
        print!("{outcome}");
        Ok(())
    }
}

impl InitCommand {
    /// Resolve the global model entry from flags or interactive prompts.
    fn global_model_spec(&self) -> anyhow::Result<GlobalModelSpec> {
        let interactive = io::stdin().is_terminal();
        let spec = GlobalModelSpec {
            name: resolve_global_field(
                self.name.as_deref(),
                "--name",
                "Model entry name",
                Some("openrouter"),
                interactive,
            )?,
            model: resolve_global_field(
                self.model_id.as_deref(),
                "--model-id",
                "Provider model identifier",
                None,
                interactive,
            )?,
            base_url: resolve_global_field(
                self.base_url.as_deref(),
                "--base-url",
                "Base URL",
                Some("https://openrouter.ai/api/v1/"),
                interactive,
            )?,
            api_key_env: resolve_global_field(
                self.api_key_env.as_deref(),
                "--api-key-env",
                "API key environment variable",
                Some("OPENROUTER_API_KEY"),
                interactive,
            )?,
            api_type: resolve_global_field(
                self.api_type.as_deref(),
                "--api-type",
                "API type (chat_completions or responses)",
                Some("chat_completions"),
                interactive,
            )?,
        };
        spec.validate()?;
        Ok(spec)
    }
}

fn resolve_global_field(
    provided: Option<&str>,
    flag: &str,
    label: &str,
    default: Option<&str>,
    interactive: bool,
) -> anyhow::Result<String> {
    if let Some(value) = provided {
        return Ok(value.trim().to_string());
    }
    if !interactive {
        return Err(CliUsageError::new(format!(
            "--global needs {flag} when stdin is not a terminal; pass --template for a commented \
             reference or run the command in a terminal"
        ))
        .into());
    }
    prompt_value(label, default)
}

fn prompt_value(label: &str, default: Option<&str>) -> anyhow::Result<String> {
    loop {
        eprint!("{label}");
        if let Some(default) = default {
            eprint!(" [{default}]");
        }
        eprint!(": ");
        io::stderr().flush()?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line)? == 0 {
            return Err(CliUsageError::new(
                "input ended before the model configuration was complete",
            )
            .into());
        }
        let value = line.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
        if let Some(default) = default {
            return Ok(default.to_string());
        }
        eprintln!("A value is required.");
    }
}

struct GlobalModelSpec {
    name: String,
    model: String,
    base_url: String,
    api_key_env: String,
    api_type: String,
}

impl GlobalModelSpec {
    fn validate(&self) -> anyhow::Result<()> {
        ModelDefinition::validate_name(&self.name)?;
        if self.model.is_empty() {
            return Err(CliUsageError::new("the provider model identifier is required").into());
        }
        canonicalize_base_url(&self.base_url)
            .map_err(|reason| CliUsageError::new(format!("invalid base URL: {reason}")))?;
        if crate::config::model::is_retired_codex_backend(&self.base_url) {
            return Err(
                crate::config::settings::SettingsError::RetiredModelBackend {
                    name: self.name.clone(),
                }
                .into(),
            );
        }
        if !crate::config::settings::is_valid_api_key_env(&self.api_key_env) {
            return Err(CliUsageError::new(
                "the API key environment variable must be ASCII letters, digits, and underscores, \
                 not starting with a digit",
            )
            .into());
        }
        if !matches!(self.api_type.as_str(), "chat_completions" | "responses") {
            return Err(
                CliUsageError::new("api_type must be chat_completions or responses").into(),
            );
        }
        Ok(())
    }
}

/// Result of creating the global settings file.
struct GlobalInitOutcome {
    path: String,
    model: Option<String>,
    api_key_env: Option<String>,
}

impl std::fmt::Display for GlobalInitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Created {}", self.path)?;
        match (&self.model, &self.api_key_env) {
            (Some(model), Some(env_name)) => {
                writeln!(f, "Default model: {model}")?;
                writeln!(
                    f,
                    "Next: export {env_name}=... and run 'cake \"Describe this repository\"'."
                )?;
            },
            _ => writeln!(
                f,
                "Next: add a [[models]] entry and default_model, then run 'cake doctor'."
            )?,
        }
        Ok(())
    }
}

fn initialize_global(spec: Option<&GlobalModelSpec>) -> anyhow::Result<GlobalInitOutcome> {
    let path: PathBuf = crate::config::config_dir()
        .join("cake")
        .join("settings.toml");
    let display = path.display().to_string();
    if path_occupied(&path) {
        return Err(InitError::Conflict(format!("{display} already exists")).into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("settings path has no parent: {display}"))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let content = spec.map_or_else(|| GLOBAL_TEMPLATE.to_string(), render_global_settings);
    write_new(&path, &display, &content)?;
    let (model, api_key_env) = spec.map_or((None, None), |spec| {
        (Some(spec.name.clone()), Some(spec.api_key_env.clone()))
    });
    Ok(GlobalInitOutcome {
        path: display,
        model,
        api_key_env,
    })
}

fn render_global_settings(spec: &GlobalModelSpec) -> String {
    format!(
        "# Cake global settings, created by `cake init --global`.

# Model definitions and credentials live here. Project settings may select one
# of these entries by name but may not define a model.

default_model = {name}

[[models]]
name = {name}
model = {model}
base_url = {base_url}
api_key_env = {api_key_env}
api_type = {api_type}

# Every base model generates the full reasoning-effort set as selectable
# <name>-<level> variants. Set reasoning_efforts = [] on a model that should
# not expose variants, or list a subset such as [\"low\", \"high\"].

# Automatic adaptive compaction is enabled by default for supported persisted
# sessions when the model declares context_window. Set enabled = false to opt
# out; existing checkpoints still restore when disabled.
[compaction]

# External command-safety gates are opt-in. When cake-safety-judge is on PATH,
# Cake uses it automatically; otherwise Bash runs under the OS sandbox without
# a command gate. To require a gate, uncomment:
# [tools.bash]
# gates = [\"safety\"]
#
# [gates.safety]
# command = \"cake-safety-judge\"
# transport = \"stdio\"
# mode = \"enforce\"
# fail = \"closed\"
",
        name = toml_quote(&spec.name),
        model = toml_quote(&spec.model),
        base_url = toml_quote(&spec.base_url),
        api_key_env = toml_quote(&spec.api_key_env),
        api_type = toml_quote(&spec.api_type),
    )
}

fn toml_quote(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

const GLOBAL_TEMPLATE: &str = r#"# Cake global settings, created by `cake init --global --template`.
#
# Model definitions and credentials live here. Project settings may select one
# of these entries by name but may not define a model. Uncomment and edit the
# example below, then run `cake doctor` to validate the file.
#
# default_model = "openrouter"
#
# [[models]]
# name = "openrouter"
# model = "openai/gpt-5"
# base_url = "https://openrouter.ai/api/v1/"
# api_key_env = "OPENROUTER_API_KEY"
# api_type = "chat_completions"

# Every base model generates the full reasoning-effort set as selectable
# <name>-<level> variants. Set reasoning_efforts = [] on a model that should
# not expose variants, or list a subset such as ["low", "high"].

# Automatic adaptive compaction is enabled by default for supported persisted
# sessions when the model declares context_window. Set enabled = false to opt
# out; existing checkpoints still restore when disabled.
# [compaction]
# enabled = true           # default; explicit true requires context_window

# External command-safety gates are opt-in. When cake-safety-judge is on PATH,
# Cake uses it automatically; otherwise Bash runs under the OS sandbox without
# a command gate. To require a gate, uncomment:
# [tools.bash]
# gates = ["safety"]
#
# [gates.safety]
# command = "cake-safety-judge"
# transport = "stdio"
# mode = "enforce"
# fail = "closed"
"#;

/// Files `cake init` planned to create for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOutcome {
    /// Display path of the created settings file (for example `.cake/settings.toml`).
    pub settings: String,
    /// Display path of the created hooks example, when `--hooks` was requested.
    pub hooks_example: Option<String>,
}

impl std::fmt::Display for InitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Created {}", self.settings)?;
        if let Some(hooks) = &self.hooks_example {
            writeln!(f, "Created {hooks}")?;
        }
        Ok(())
    }
}

/// Failure modes for [`initialize`].
#[derive(Debug, Error)]
pub enum InitError {
    /// One or more planned targets already exist; nothing was written.
    #[error("refusing to initialize: {0}")]
    Conflict(String),
    /// Writing a planned target failed.
    #[error("failed to write {path}: {source}")]
    Io {
        /// Display path of the target that could not be written.
        path: String,
        /// Underlying filesystem error.
        source: std::io::Error,
    },
}

/// Render the conflict message with singular or plural verb agreement.
fn conflict_message(targets: &[String]) -> String {
    let listed = targets.join(", ");
    if targets.len() == 1 {
        format!("{listed} already exists")
    } else {
        format!("{listed} already exist")
    }
}

/// Create `.cake/` scaffolding in `project_dir`.
///
/// With `with_hooks`, also create the inert hooks example. Every planned target
/// is checked before anything is written: if any target already exists, or is
/// occupied by a symlink, the call returns [`InitError::Conflict`] and leaves
/// every existing and planned target unchanged. Targets are created
/// exclusively (never truncating a file that appeared after the check) and
/// `.cake` itself must be a real directory, not a file or a symlink that would
/// redirect writes outside the project.
pub fn initialize(project_dir: &Path, with_hooks: bool) -> anyhow::Result<InitOutcome> {
    const SETTINGS_TARGET: &str = ".cake/settings.toml";
    const HOOKS_TARGET: &str = ".cake/hooks.json.example";

    let dot_cake = project_dir.join(".cake");
    let settings_path = project_dir.join(SETTINGS_TARGET);
    let hooks_path = with_hooks.then(|| project_dir.join(HOOKS_TARGET));

    let mut conflicts = Vec::new();
    if !dot_cake_is_plain_directory(&dot_cake) {
        conflicts.push(".cake".to_string());
    }
    if path_occupied(&settings_path) {
        conflicts.push(SETTINGS_TARGET.to_string());
    }
    if let Some(path) = &hooks_path
        && path_occupied(path)
    {
        conflicts.push(HOOKS_TARGET.to_string());
    }
    if !conflicts.is_empty() {
        return Err(InitError::Conflict(conflict_message(&conflicts)).into());
    }

    fs::create_dir_all(&dot_cake)
        .with_context(|| format!("failed to create {}", dot_cake.display()))?;
    write_new(&settings_path, SETTINGS_TARGET, DEFAULT_SETTINGS)?;
    if let Some(path) = &hooks_path {
        write_new(path, HOOKS_TARGET, HOOKS_EXAMPLE)?;
    }

    Ok(InitOutcome {
        settings: SETTINGS_TARGET.to_string(),
        hooks_example: with_hooks.then(|| HOOKS_TARGET.to_string()),
    })
}

/// True when `.cake` is absent (safe to create) or is a real directory.
///
/// A file or symlink at `.cake` is a conflict: `create_dir_all` would fail
/// confusingly on a file, and following a symlink would write outside the
/// project directory.
fn dot_cake_is_plain_directory(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.is_dir() && !metadata.file_type().is_symlink(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// True when `path` is occupied by any filesystem entry, including a dangling
/// symlink.
///
/// `Path::exists()` follows symlinks and returns `false` for a dangling one,
/// but the path is still occupied: exclusive creation would refuse it. The
/// preflight must see it so a conflict surfaces before anything is written.
fn path_occupied(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// Write a target file with exclusive creation.
///
/// `create_new` never truncates a file that appeared after the conflict check
/// and never follows a symlink at the target path. An `AlreadyExists` result is
/// the race window for that check and is reported as a conflict.
fn write_new(path: &Path, display: &str, content: &str) -> Result<(), InitError> {
    use std::io::Write;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|source| match source.kind() {
            io::ErrorKind::AlreadyExists => {
                InitError::Conflict(format!("{display} already exists"))
            },
            _ => InitError::Io {
                path: display.to_string(),
                source,
            },
        })?;
    file.write_all(content.as_bytes())
        .map_err(|source| InitError::Io {
            path: display.to_string(),
            source,
        })
}

/// Generated `.cake/settings.toml` content.
///
/// Everything is commented out so the file is valid TOML and changes no
/// behavior. It shows the external policy-gate vocabulary and the legacy
/// `[tools.bash.judge]` migration surface without enabling a gate, adding
/// allowlist entries, selecting a model, or adding rubric guidance.
const DEFAULT_SETTINGS: &str = r#"# Cake project settings, created by `cake init`.
#
# Cake loads project settings from `.cake/settings.toml` and overlays them on
# your global settings at `~/.config/cake/settings.toml`. Everything below is
# commented out, so this file changes no behavior: it is a reference for the
# keys Cake supports. Uncomment the keys you need.
#
# Authority-bearing settings -- `directories`, `[sandbox]`, gates, the legacy
# `[tools.bash.judge]` table, `system_prompt`, and `skills.path` -- require an
# explicit `cake trust` record. Project `[[models]]` definitions are rejected;
# model endpoints and credentials are user-owned global configuration.
#
# The full contract is in docs/configuration.md. `cake --help` is the authority
# for CLI flags.

# The model used when `--model` is not given. The value is the `name` of a
# `[[models]]` entry defined in your global settings. A project may select a
# global model by name but may not define one.
# default_model = "my-model"

# Model definitions belong in `~/.config/cake/settings.toml`, not in this file.
# Each model needs a unique `name` (lowercase letters, numbers, and hyphens), a
# provider model identifier, a base URL, and the environment variable that
# holds its API key.
# [[models]]
# name = "my-model"
# model = "provider/model-id"
# base_url = "https://api.example.com/v1"
# api_key_env = "MY_MODEL_API_KEY"
# api_type = "chat_completions"

# Optional exact-name tool allowlist. An absent key keeps all tools; [] exposes
# no tools. Built-in names are Bash, BashSession, Read, Edit, and Write.
# Selecting Bash also exposes BashSession so yielded commands can be managed.
# Toolbox names use their registered `tb__` prefix. A selected profile can
# override this list.
# [tools]
# enabled = ["Read", "Edit"]
#
# [profiles.review.tools]
# enabled = ["Read"]
#
# External policy gates evaluate Bash commands before they run. An explicit
# `gates` list needs an enforce gate covering the pre_tool/bash.exec action;
# without one, Cake removes Bash and BashSession rather than running commands
# ungated. With no explicit list Cake uses `cake-safety-judge` when it is on
# PATH and otherwise runs Bash under the OS sandbox without a command gate.
# List `safety` explicitly to require it. `CAKE_GATE=off` or `--no-gate` is the
# explicit, recorded bypass. The examples below are commented out so this file
# preserves Cake's defaults.
# [tools.bash]
# gates = ["safety"]
#
# [gates.safety]
# command = "cake-safety-judge"
# transport = "stdio"
# mode = "enforce"
# fail = "closed"
# timeout_secs = 30
# env = ["TYPESAFE_AI_API_KEY"]
#
# Legacy `[tools.bash.judge]` tables are still accepted for migration. They
# tune the auto-detected safety gate when no explicit `gates` list is present;
# `enabled = false` remains an explicit bypass and never enables a gate.
# [tools.bash.judge]
# enabled = false

# Optional limits bound the agent loop and tool resource use. The
# agent-loop keys are off by default: an uncapped loop is deliberate, and no
# limit fires unless you configure one. Tool-limit keys default to the
# compiled constants; overriding them changes tool behavior without a
# release. A limit is a positive integer or "unlimited" (no cap). See
# docs/configuration.md for the full contract. A selected profile can also set
# limits under [profiles.NAME.limits]; profile values override top-level values
# per key.
# [limits]
# max_turns = 10               # stop after 10 agent-loop turns
# max_tool_calls = 50          # stop after 50 executed tool calls
# max_turns = "unlimited"      # explicit opt-out; overrides a global cap
# bash_output_max_bytes = 2088960    # Shared producer cap (2 MiB ceiling minus 8 KiB)
# bash_read_cap = 100000           # Legacy key; no longer limits Bash sessions
# bash_session_output_max_bytes = 2088960 # Unread output kept per session (clamped)
# bash_session_max = 16                    # Concurrent running commands
# bash_session_max_seconds = 3600          # Hard wall clock per command
# bash_session_exited_ttl_seconds = 600    # Retention after exit
# read_default_end_line = 500      # Read default window (lines)
# read_max_output_bytes = 100000   # Read output cap (bytes)
# edit_max_file_bytes = 16777216   # Edit input-file cap (bytes)
# read_max_line_bytes = 10000      # Read per-line cap (bytes; "unlimited" reads a whole line into memory)
# hook_output_limit = 65536        # Hook stdout/stderr cap per hook (bytes)

# Optional per-request image budgets bound what one provider request sends.
# They are separate from [limits].read_image_max_bytes, which caps the source
# file ReadImage will read. Each key is a positive integer; there is no
# "unlimited" value. See docs/configuration.md. A selected profile can also set
# [profiles.NAME.images]; profile values override top-level values per key.
# [images]
# max_images = 8          # images per request
# max_bytes = 16777216    # encoded image bytes per request (16 MiB)
# max_pixels = 24000000   # decoded pixels per request (24 MP)

# Automatic adaptive compaction is enabled by default for supported persisted
# sessions when the selected model declares context_window. Other models and
# non-persisted runs stay restoration-only by default. Set enabled = false to
# opt out; existing checkpoints still restore when disabled. Explicitly
# enabling requires the selected model to declare context_window. soft_tokens
# or soft_percent sets the soft line used after a successful task;
# mid_task_tokens or mid_task_percent sets the best-effort line attempted
# before a request. A separate safety limit is
# derived from context_window with 10% reserved (900,000 on a 1M window) and
# cannot be configured directly. Unset, soft defaults to the lower of 25% of
# context_window and 80,000 tokens, and mid_task defaults to 80% of
# context_window below safety. When mid_task is unset and a legacy soft line
# would reach that default while room remains below safety, mid_task resolves
# to soft + 1; explicit lines are never adjusted. Ordering is
# soft < mid_task < safety.
# trigger_tokens/threshold_percent remain aliases for soft; hard_tokens,
# hard_percent, hard_limit_tokens, and hard_limit_percent are aliases for
# mid_task. The retained tail and generated summary are capped by their token
# targets. Existing checkpoints still restore when enabled = false. See
# docs/configuration.md.
# A selected profile can also set [profiles.NAME.compaction]; profile values
# override top-level values per key. strategy selects the built-in summary
# strategy: auto uses same-session continuation when compatible and falls back
# to bounded transcript summaries; continuation requires the conversation
# provider/model and a compatible live prefix; transcript always sends bounded
# separate transcript requests. Continuation preserves compatible tool
# definitions without executing tools, hooks, or schema, and streams internally
# when the model streams. A separate summarizer uses transcript mode. model
# selects a [[models]] entry for checkpoint summaries; profile contributes only
# its default_model when model is absent. Either one falls back to the
# conversation model, and reasoning_effort overrides the selected model's
# effort. Summary calls disable hooks and schema; transcript calls also carry no
# tools.
# [compaction]
# enabled = true           # default; set false to opt out (checkpoints still restore)
# strategy = "auto"        # auto, continuation, or transcript
# soft_tokens = 80000      # post-task soft threshold; 25% of window up to 80k by default
# soft_percent = 25        # alternative soft threshold as a percent of context_window
# mid_task_tokens = 160000 # best-effort mid-task threshold; 80% of window by default
# mid_task_percent = 16    # alternative mid-task threshold as a percent of context_window
# keep_recent_tokens = 20000 # retained-tail token target
# summary_tokens = 4096    # hard visible summary-text target (reasoning excluded)
# summary_timeout_secs = 180 # full summary budget; mid-task and next-task retry use half without timeout retry
# model = "cheap-model"    # [[models]] entry used for checkpoint summaries
# profile = "review"       # profile whose default_model selects the summary model
# reasoning_effort = "low" # summary-call effort override
# summary_instructions_file = "compaction-summary.md" # replaces built-in base instructions
# Relative paths anchor to the settings source (project .cake, global <config>/cake).
# Project settings require trust and the file must be covered by the project trust manifest.
"#;

/// Generated inert `.cake/hooks.json.example` content.
///
/// Cake never loads `.example` files, so this reference is inert. The
/// `_comment` field is ignored by Cake's parser; it exists so the file explains
/// the trust boundary by itself. A user who copies the file to `hooks.json` or
/// `hooks.local.json` activates trusted commands.
const HOOKS_EXAMPLE: &str = r#"{
  "_comment": "Cake hook reference, created by `cake init --hooks`. Cake never loads this .example file. To activate hooks, copy it to .cake/hooks.json (shared project hooks) or .cake/hooks.local.json (personal hooks). Hooks are trusted local commands that run outside the model tool sandbox with your full host authority: a project hook file also requires an explicit `cake trust` record before Cake will load it. Enable only hook files you trust. See docs/configuration.md and docs/security.md.",
  "version": 1,
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "echo \"hello from a cake hook\"",
            "timeout": 10,
            "fail_closed": false,
            "status_message": "Ran a session-start hook"
          }
        ]
      }
    ]
  }
}
"#;
