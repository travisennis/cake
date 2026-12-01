use serde::Deserialize;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;
use tokio::time::Duration;
use tracing::debug;

use crate::clients::tool_output::TOOL_OUTPUT_PREVIEW_BYTES;
use crate::clients::tools::secure_temp_dir::secure_temp_dir;
use crate::gates::composer::{
    GateMode, GatePipelineError, GateRequest, PipelineAuthorization, StageOutcome,
};
use crate::gates::context::repo_state_digest;
use crate::gates::protocol::{BashInput, CheckSession, GateDecision};
use crate::session_telemetry::{CompensationEventTelemetry, CompensationKind};
use crate::supervisor::SupervisedChild;
use crate::time_format::format_seconds_tenths;

/// Maximum number of null bytes or control characters (excluding common whitespace)
/// allowed before considering output as binary.
const BINARY_NULL_BYTE_THRESHOLD: usize = 8;

/// Non-printable character ratio threshold (30%).
/// When more than this percentage of bytes are non-printable (excluding
/// common whitespace and high bytes), the data is considered binary.
const BINARY_RATIO_THRESHOLD_PERCENT: usize = 30;

/// Size of one read chunk captured from a Bash child pipe.
const BYTES_PER_KIB: u128 = 1024;
const TENTHS_PER_KIB: u128 = 10;
const EXIT_ZERO_STDERR_WARNING: &str = "[stderr output present despite exit 0]";
const EMPTY_SEARCH_NO_MATCH_ANNOTATION: &str = "(no matches)";

/// Default foreground yield window in seconds.
const BASH_TIMEOUT_DEFAULT_SECS: u64 = 60;

/// Floor for the model-supplied Bash timeout in seconds. A `0` timeout would
/// fail instantly, so requests below the floor are raised to it.
const BASH_TIMEOUT_MIN_SECS: u64 = 1;

/// Ceiling for the model-supplied foreground yield window in seconds. Larger
/// values yield to a controllable Bash session instead of blocking the agent.
const BASH_TIMEOUT_MAX_SECS: u64 = 60;

/// Bounded grace period granted to a Bash child after `SIGTERM` before the
/// process group is force-killed on timeout. Long enough for a well-behaved
/// child to run a cleanup handler (temp files, sockets, locks), short enough
/// that total termination time stays bounded by the configured timeout plus
/// this grace.
pub(super) const TERMINATE_GRACE_PERIOD: Duration = Duration::from_secs(3);

/// Arguments for bash execution, including the sandbox policy
struct BashExecutionArgs {
    command: String,
    timeout: u64,
    background: bool,
    policy: super::sandbox::SandboxPolicy,
    /// The model's raw working-directory request, unresolved. [`parse_bash_call`]
    /// resolves and validates it against the invocation workspace and the
    /// sandbox's grants; the resolved directory travels to the executor as an
    /// explicit argument instead of being written back into this field.
    cwd: Option<PathBuf>,
    /// The model's untrusted self-report of intent, supplied to the
    /// command-policy gate with the request.
    reason: Option<String>,
}

impl BashExecutionArgs {
    fn from_json(arguments: &str, policy: super::sandbox::SandboxPolicy) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct BashArgs {
            command: String,
            timeout: Option<u64>,
            #[serde(default)]
            background: bool,
            #[serde(default)]
            cwd: Option<String>,
            #[serde(default)]
            reason: Option<String>,
        }

        let args: BashArgs =
            serde_json::from_str(arguments).map_err(|e| format!("Invalid bash arguments: {e}"))?;

        Ok(Self {
            command: args.command,
            timeout: args
                .timeout
                .unwrap_or(BASH_TIMEOUT_DEFAULT_SECS)
                .clamp(BASH_TIMEOUT_MIN_SECS, BASH_TIMEOUT_MAX_SECS),
            background: args.background,
            policy,
            cwd: args.cwd.map(PathBuf::from),
            reason: args.reason,
        })
    }
}

/// Resolve and validate the optional per-call Bash working directory.
///
/// Relative paths are rooted at the invocation directory. A directory is
/// admitted when the sandbox grants it, when it is inside the invocation
/// workspace, or when the policy applies no sandbox at all. Canonicalization
/// happens before the check, so a symlink cannot escape every grant.
///
/// Selecting a directory grants the command nothing: the sandbox still governs
/// every access from wherever the command starts.
fn resolve_bash_cwd(
    context: &super::ToolContext,
    config: &super::sandbox::SandboxConfig,
    requested: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(requested) = requested else {
        return Ok(context.cwd.clone());
    };

    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        context.cwd.join(requested)
    };
    let workspace = context.cwd.canonicalize().map_err(|e| {
        format!(
            "Invalid Bash working directory '{}': {e}",
            context.cwd.display()
        )
    })?;
    let canonical = candidate.canonicalize().map_err(|e| {
        format!(
            "Invalid Bash working directory '{}': path not found or not accessible: {e}",
            requested.display()
        )
    })?;

    if !canonical.is_dir() {
        return Err(format!(
            "Invalid Bash working directory '{}': path is not a directory",
            requested.display()
        ));
    }
    let admitted = context.sandbox_policy() == super::sandbox::SandboxPolicy::DangerFullAccess
        || canonical.starts_with(&workspace)
        || config.is_path_selectable(&canonical);
    if !admitted {
        return Err(format!(
            "Invalid Bash working directory '{}': path is outside the invocation workspace '{}' \
             and outside every granted directory. A cwd must be the invocation workspace, a \
             directory granted with `--add-dir` or `[sandbox]` in settings, or a skill directory.",
            requested.display(),
            workspace.display()
        ));
    }

    Ok(canonical)
}

/// Resolve the directory a successful Bash call entered for scoped
/// `AGENTS.md` discovery.
///
/// The scope depends only on the optional `cwd` argument; the command text is
/// not inspected. Invalid arguments or an unresolvable directory yield `Err`,
/// which the registry treats as no scope because the tool call did not succeed
/// in that directory.
pub(super) fn scope_cwd(context: &super::ToolContext, arguments: &str) -> Result<PathBuf, String> {
    #[derive(Deserialize)]
    struct ScopeArgs {
        #[serde(default)]
        cwd: Option<String>,
    }

    let args: ScopeArgs =
        serde_json::from_str(arguments).map_err(|e| format!("Invalid bash arguments: {e}"))?;
    resolve_bash_cwd(
        context,
        context.sandbox_config(),
        args.cwd.as_deref().map(Path::new),
    )
}

/// Parse one Bash call, build the sandbox configuration once, and resolve the
/// effective working directory.
///
/// Parsing and resolution happen together, once, so the child process, the
/// gate request, the repository digest, and the sandbox-denial
/// scan all receive the same validated directory and the same grants, and no
/// caller can reach the executor with an unresolved request.
fn parse_bash_call(
    context: &super::ToolContext,
    arguments: &str,
) -> Result<(BashExecutionArgs, PathBuf), String> {
    let args = BashExecutionArgs::from_json(arguments, context.sandbox_policy())?;
    let cwd = resolve_bash_cwd(context, context.sandbox_config(), args.cwd.as_deref())?;
    Ok((args, cwd))
}

/// Returns the Bash tool definition
pub(super) fn bash_tool() -> super::Tool {
    super::Tool {
        type_: "function".to_string(),
        name: "Bash".to_string(),
        description: include_str!("bash-description.txt").to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The command to execute"
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory for this call. Relative paths resolve from it. Must be the invocation working directory or a directory the sandbox grants."
                },
                "timeout": {
                    "type": "number",
                    "description": "Seconds to wait before yielding a running session (default: 60; range 1-60)"
                },
                "background": {
                    "type": "boolean",
                    "description": "Return a session ID immediately while the command keeps running"
                },
                "reason": {
                    "type": "string",
                    "description": "Optional, untrusted self-report for the policy gate. Supply it for state-changing, destructive-looking, or remote-effect commands; it is not authorization."
                }
            },
            "required": ["command"]
        }),
    }
}

/// Confidence classification for a failed command's sandbox-permission signal.
///
/// `output` is the combined model-visible stream; `stderr` is kept separate so
/// the sandbox-initialization marker cannot be confused with command stdout.
/// Seatbelt reports EPERM, which is a confirmed signal. Landlock reports EACCES
/// for both sandbox denials and ordinary filesystem permissions, so Linux
/// treats an otherwise unexplained `Permission denied` as suspected rather than
/// confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SandboxDenialKind {
    Confirmed,
    #[cfg(target_os = "linux")]
    Suspected,
}

fn sandbox_denial_kind(
    sandbox_applied: bool,
    success: bool,
    output: &str,
    stderr: &str,
) -> Option<SandboxDenialKind> {
    if !sandbox_applied || success {
        return None;
    }

    if is_sandbox_initialization_failure(sandbox_applied, stderr) {
        return None;
    }

    if output.contains("Operation not permitted")
        || output.contains("os error 1")
        || (output.contains("Permission denied") && output.contains("sandbox"))
    {
        return Some(SandboxDenialKind::Confirmed);
    }

    #[cfg(target_os = "linux")]
    {
        if output.contains("Permission denied") {
            return Some(SandboxDenialKind::Suspected);
        }
    }

    None
}

/// The filesystem operation a path token in a shell command needed, inferred
/// from the command text. Executable command tokens (the leading command or a
/// bare word resolved via `PATH`) are `Execute`; file and directory arguments
/// are `Read` or `Write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SandboxPathOperation {
    Execute,
    Read,
    Write,
}

impl SandboxPathOperation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Execute => "execute",
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// A path referenced by a shell command, with the operation the command likely
/// needed for it. Write targets are allowed to be absent because commands such
/// as `touch` and shell redirections commonly create them.
#[derive(Debug)]
struct SandboxPathRef {
    path: PathBuf,
    operation: SandboxPathOperation,
}

impl SandboxPathRef {
    fn permission_label(&self) -> String {
        format!(
            "sandbox: {} {}",
            self.operation.as_str(),
            self.path.display()
        )
    }
}

/// Scan a failed sandboxed command for path tokens that fall outside the
/// sandbox's allowed directories. This names the missing grant instead of
/// echoing the generic "Operation not permitted". Existing read/execute paths
/// are considered, while write targets may be absent because the denied
/// operation itself is often a create. Only path-like tokens are considered,
/// avoiding false positives on shell words, flags, and operators. A bare word
/// resolves via `PATH` as an executable only in command position (the leading
/// word, or the word after a command separator); bare words in argument
/// position resolve relative to `cwd` as a file path.
struct SandboxScanState<'a> {
    expect_command: bool,
    current_command: &'a str,
    pending_operation: Option<SandboxPathOperation>,
}

impl SandboxScanState<'_> {
    const fn new() -> Self {
        Self {
            expect_command: true,
            current_command: "",
            pending_operation: None,
        }
    }

    const fn reset_command(&mut self) {
        self.expect_command = true;
        self.current_command = "";
        self.pending_operation = None;
    }
}

fn denied_path_refs_in_command(
    command: &str,
    cwd: &Path,
    config: &super::sandbox::SandboxConfig,
) -> Vec<SandboxPathRef> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let mut refs: Vec<SandboxPathRef> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut state = SandboxScanState::new();
    let tokens: Vec<&str> = command.split_whitespace().collect();

    for (index, raw) in tokens.iter().copied().enumerate() {
        let last_argument = is_last_command_argument(&tokens, index);
        let Some(resolved) = scan_sandbox_token(raw, &home, cwd, &mut state, last_argument) else {
            continue;
        };
        if seen.insert((resolved.path.clone(), resolved.operation)) {
            refs.push(resolved);
        }
    }

    refs.into_iter()
        .filter(|r| match r.operation {
            SandboxPathOperation::Write => !config.is_path_writable(&r.path),
            SandboxPathOperation::Execute | SandboxPathOperation::Read => {
                !config.is_path_allowed(&r.path)
            },
        })
        .collect()
}

fn scan_sandbox_token<'a>(
    raw: &'a str,
    home: &Path,
    cwd: &Path,
    state: &mut SandboxScanState<'a>,
    last_argument: bool,
) -> Option<SandboxPathRef> {
    let token = strip_shell_quotes(raw);
    if token.is_empty() {
        return None;
    }
    if let Some(target) = write_redirection_target(token) {
        return scan_write_redirection(target, home, cwd, state);
    }
    if is_command_separator(token) {
        state.reset_command();
        return None;
    }
    if is_shell_noise(token) {
        return None;
    }

    let was_command = state.expect_command;
    let operation = state.pending_operation.take().unwrap_or_else(|| {
        if was_command {
            SandboxPathOperation::Execute
        } else {
            command_argument_operation(state.current_command, last_argument)
        }
    });
    let resolved = resolve_path_token(token, home, cwd, was_command, operation);
    if was_command {
        state.current_command = command_name(token);
        state.expect_command = false;
    }
    resolved
}

fn scan_write_redirection<'a>(
    target: &'a str,
    home: &Path,
    cwd: &Path,
    state: &mut SandboxScanState<'a>,
) -> Option<SandboxPathRef> {
    if target.is_empty() {
        state.pending_operation = Some(SandboxPathOperation::Write);
        return None;
    }
    resolve_path_token(target, home, cwd, false, SandboxPathOperation::Write)
}

/// Remove a surrounding layer of shell quotes from a token.
fn strip_shell_quotes(token: &str) -> &str {
    token.trim_matches(|c| matches!(c, '"' | '\'' | '`'))
}

/// Shell tokens that are never path references: operators, redirections,
/// variable expansions, and flags.
fn is_shell_noise(token: &str) -> bool {
    if token.starts_with('-') || token.starts_with('$') {
        return true;
    }
    if token.contains('>') || token.contains('<') || token.contains('=') {
        return true;
    }
    is_command_separator(token) || matches!(token, "!" | "[" | "]")
}

/// Shell tokens that end one command and start another. The next bare word is
/// a command resolved via `PATH` rather than a file argument.
fn is_command_separator(token: &str) -> bool {
    matches!(
        token,
        "|" | "||"
            | "&&"
            | "&"
            | ";"
            | ";;"
            | "("
            | ")"
            | "{"
            | "}"
            | "then"
            | "do"
            | "else"
            | "fi"
            | "done"
    )
}

/// Resolve a single command token to an on-disk path and its likely operation.
///
/// Bare words resolve via `PATH` as an executable only in command position
/// (`in_command_position`); otherwise they are file arguments relative to
/// `cwd`, so an argument named like a `PATH` executable stays a file read.
fn resolve_path_token(
    token: &str,
    home: &Path,
    cwd: &Path,
    in_command_position: bool,
    operation: SandboxPathOperation,
) -> Option<SandboxPathRef> {
    if let Some(rest) = token.strip_prefix("~/") {
        return existing_ref(home.join(rest), operation);
    }
    if token == "~" {
        return existing_ref(home.to_path_buf(), operation);
    }
    if token.starts_with('/') {
        return existing_ref(PathBuf::from(token), operation);
    }
    if token.contains('/') {
        return existing_ref(cwd.join(token), operation);
    }
    if in_command_position && let Some(found) = lookup_executable_in_path(token) {
        return Some(SandboxPathRef {
            path: found,
            operation: SandboxPathOperation::Execute,
        });
    }
    existing_ref(cwd.join(token), operation)
}

/// Wrap `path` as a reference when it exists, or when it is a write target that
/// may be created by the command. The operation is supplied by shell position
/// and command semantics rather than by the target file's mode.
fn existing_ref(path: PathBuf, operation: SandboxPathOperation) -> Option<SandboxPathRef> {
    if !path.exists() && operation != SandboxPathOperation::Write {
        return None;
    }
    Some(SandboxPathRef { path, operation })
}

/// Infer whether ordinary arguments to a command are likely read or write
/// targets. This is diagnostic metadata only; the OS sandbox remains the
/// enforcement boundary and this intentionally does not try to parse shell.
fn command_argument_operation(command: &str, last_argument: bool) -> SandboxPathOperation {
    match command {
        "cp" | "install" | "ln" | "mv" => {
            if last_argument {
                SandboxPathOperation::Write
            } else {
                SandboxPathOperation::Read
            }
        },
        "chmod" | "chown" | "chgrp" | "mkdir" | "mkfifo" | "mknod" | "rm" | "rmdir" | "shred"
        | "tee" | "touch" | "truncate" | "unlink" => SandboxPathOperation::Write,
        _ => SandboxPathOperation::Read,
    }
}

/// Return whether no later token is an ordinary argument in this shell command.
/// Redirection operators and their targets are skipped because they are handled
/// separately as write references.
fn is_last_command_argument(tokens: &[&str], index: usize) -> bool {
    let mut skip_redirection_target = false;
    for raw in tokens.iter().skip(index + 1) {
        let token = strip_shell_quotes(raw);
        if skip_redirection_target {
            skip_redirection_target = false;
            continue;
        }
        if let Some(target) = write_redirection_target(token) {
            skip_redirection_target = target.is_empty();
            continue;
        }
        if is_command_separator(token) {
            return true;
        }
        if is_shell_noise(token) {
            continue;
        }
        return false;
    }
    true
}

/// Return a write redirection's target when `token` is a standalone or
/// descriptor-prefixed redirection. A non-empty target is returned directly;
/// an empty target means the next shell token is the target.
fn write_redirection_target(token: &str) -> Option<&str> {
    let index = token.find('>')?;
    let prefix = token.get(..index)?;
    if !(prefix.is_empty() || prefix == "&" || prefix.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let rest = token.get(index + 1..)?;
    let target = rest.strip_prefix('>').unwrap_or(rest);
    (!target.starts_with('&')).then_some(target)
}

/// Return the executable-like name used for command-specific argument
/// inference, without interpreting shell quoting or expansions.
fn command_name(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file() && std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(_path: &Path) -> bool {
    false
}

/// Resolve a bare command name to its executable location via `PATH`.
fn lookup_executable_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path).find_map(|dir| {
            let full = dir.join(name);
            is_executable_file(&full).then_some(full)
        })
    })
}

/// Detect when the sandbox engine itself failed before the requested command ran.
///
/// Must be called with **stderr only**, not combined stdout+stderr. The
/// `sandbox-exec` wrapper writes its initialization errors to stderr, so
/// checking only stderr avoids false positives when a user command prints
/// or searches for the literal string `sandbox-exec: sandbox_apply` in its
/// normal output. The pattern is only cake's initialization failure when cake
/// actually applied a sandbox strategy; a child process may emit the same text
/// while cake is relying on inherited Seatbelt enforcement.
fn is_sandbox_initialization_failure(sandbox_applied: bool, stderr: &str) -> bool {
    sandbox_applied && stderr.contains("sandbox-exec: sandbox_apply")
}

const fn should_warn_exit_zero_stderr(success: bool, stderr: &str) -> bool {
    success && !stderr.is_empty()
}

/// Check if raw bytes appear to be binary data rather than text.
/// Returns true if the data contains:
/// - Multiple null bytes (common in binary files)
/// - A high ratio of non-printable characters (excluding common whitespace)
fn is_binary_data(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }

    let mut null_count: usize = 0;
    for &b in data {
        if b == 0 {
            null_count += 1;
        }
    }
    if null_count > BINARY_NULL_BYTE_THRESHOLD {
        return true;
    }

    let mut non_printable_count: usize = 0;
    for &b in data {
        if matches!(b, b'\t' | b'\n' | b'\r') {
            continue;
        }
        if (32..=126).contains(&b) {
            continue;
        }
        if b >= 128 {
            continue;
        }
        non_printable_count += 1;
    }

    non_printable_count * 100 > data.len() * BINARY_RATIO_THRESHOLD_PERCENT
}

/// Return the captured output for a sandbox initialization failure, if any.
///
/// The caller checks this before binary output so a fail-closed setup error
/// cannot be turned into an ordinary binary artifact response.
fn sandbox_initialization_output<'a>(
    sandbox_applied: bool,
    stderr: &str,
    data: &'a [u8],
) -> Option<std::borrow::Cow<'a, str>> {
    is_sandbox_initialization_failure(sandbox_applied, stderr)
        .then(|| String::from_utf8_lossy(data))
}

fn sandbox_initialization_tool_error(
    output: &str,
    gate_events: Vec<CompensationEventTelemetry>,
) -> super::ToolError {
    gate_tool_error(
        gate_events,
        format!(
            "{}\n\n\
            macOS sandbox unavailable: sandbox-exec could not apply a sandbox profile, \
            so the requested command did not run. This commonly happens when cake is \
            itself running inside another Seatbelt sandbox. Run cake with \
            --sandbox danger-full-access (or set CAKE_SANDBOX=off) to run Bash \
            commands without filesystem sandboxing.",
            output.trim_end()
        ),
    )
}

/// Format bytes as KiB with one decimal place using integer rounding.
fn format_kib_tenths(size_bytes: usize) -> String {
    let rounded_tenths = (size_bytes as u128)
        .saturating_mul(TENTHS_PER_KIB)
        .saturating_add(BYTES_PER_KIB / 2)
        / BYTES_PER_KIB;
    format!(
        "{}.{:01}",
        rounded_tenths / TENTHS_PER_KIB,
        rounded_tenths % TENTHS_PER_KIB
    )
}

/// Return a secure per-user temporary directory for Bash output files,
/// creating it on first call and caching the path for the lifetime of the
/// process.
///
/// Delegates to the shared secure-temp-directory helper for creation and
/// validation.
fn bash_temp_output_dir() -> std::io::Result<&'static std::path::Path> {
    secure_temp_dir()
}

/// Create a result message for binary output, saving the data to a temp file.
fn handle_binary_output(
    data: &[u8],
    exit_code: i32,
    elapsed_ms: u128,
    warn_exit_zero_stderr: bool,
) -> String {
    let size_bytes = data.len();
    let size_kb = format_kib_tenths(size_bytes);

    let mime_type = detect_mime_type(data);

    let footer = format_metadata_suffix(exit_code, elapsed_ms, warn_exit_zero_stderr);

    let tmp_path = match bash_temp_output_dir() {
        Ok(dir) => dir.join(format!("bash_binary_{}", uuid::Uuid::new_v4())),
        Err(e) => {
            return format!(
                "[Binary output detected - {size_bytes} bytes ({size_kb} KB)]\n\
                 Detected type: {}\n\
                 Failed to save binary data to temp file: could not create \
                 secure directory: {e}\n\
                 The command produced binary output which cannot be displayed as text.\n\
                 {}",
                mime_type.unwrap_or("unknown"),
                footer
            );
        },
    };

    match std::fs::write(&tmp_path, data) {
        Ok(()) => {
            format!(
                "[Binary output detected - {size_bytes} bytes ({size_kb} KB)]\n\
                 Detected type: {}\n\
                 Binary data saved to: {}\n\
                 The command produced binary output which cannot be displayed as text.\n\
                 You can inspect the file with appropriate tools (e.g., `file`, `hexdump`, `xxd`).\n\
                 {}",
                mime_type.unwrap_or("unknown"),
                tmp_path.display(),
                footer
            )
        },
        Err(e) => {
            format!(
                "[Binary output detected - {size_bytes} bytes ({size_kb} KB)]\n\
                 Detected type: {}\n\
                 Failed to save binary data to temp file: {e}\n\
                 The command produced binary output which cannot be displayed as text.\n\
                 {}",
                mime_type.unwrap_or("unknown"),
                footer
            )
        },
    }
}

/// Attempt to detect the MIME type of binary data using content-based detection.
/// Returns None if the type cannot be determined.
fn detect_mime_type(data: &[u8]) -> Option<&'static str> {
    infer::get(data).map(|kind| kind.mime_type())
}

/// Format metadata footer with exit code and elapsed time
/// Shows milliseconds for values under 1 second, seconds otherwise
fn format_metadata_footer(exit_code: i32, elapsed_ms: u128) -> String {
    if elapsed_ms > 999 {
        let elapsed_sec = format_seconds_tenths(elapsed_ms);
        format!("[exit:{exit_code} | {elapsed_sec}s]")
    } else {
        format!("[exit:{exit_code} | {elapsed_ms}ms]")
    }
}

fn format_metadata_suffix(exit_code: i32, elapsed_ms: u128, warn_exit_zero_stderr: bool) -> String {
    let footer = format_metadata_footer(exit_code, elapsed_ms);
    if warn_exit_zero_stderr {
        format!("{EXIT_ZERO_STDERR_WARNING}\n\n{footer}")
    } else {
        footer
    }
}

/// Append metadata footer to output
fn append_metadata(
    output: &str,
    exit_code: i32,
    elapsed_ms: u128,
    warn_exit_zero_stderr: bool,
) -> String {
    let footer = format_metadata_suffix(exit_code, elapsed_ms, warn_exit_zero_stderr);
    if output.is_empty() {
        footer
    } else {
        format!("{}\n\n{footer}", output.trim_end())
    }
}

fn annotate_empty_search_result(
    command: &str,
    output: String,
    exit_code: i32,
    stderr: &str,
) -> String {
    if exit_code == 1
        && output.is_empty()
        && stderr.is_empty()
        && command_starts_with_search(command)
    {
        EMPTY_SEARCH_NO_MATCH_ANNOTATION.to_string()
    } else {
        output
    }
}

fn command_starts_with_search(command: &str) -> bool {
    let Some(first_token) = command.split_whitespace().next() else {
        return false;
    };
    let command_name = first_token.rsplit('/').next().unwrap_or(first_token);
    matches!(command_name, "rg" | "ripgrep" | "grep" | "egrep" | "fgrep")
}

/// Execute a bash command, attributing gate decisions to the originating tool
/// call when `call_id` is present.
pub(super) async fn execute_bash_for_call(
    context: &super::ToolContext,
    arguments: &str,
    call_id: Option<String>,
) -> Result<super::ToolResult, super::ToolError> {
    let (args, cwd) = parse_bash_call(context, arguments)?;
    Box::pin(execute_bash_with_args(
        context,
        args,
        cwd,
        context.sandbox_config(),
        call_id,
    ))
    .await
}

/// One prepared Bash invocation: the configured child command plus the
/// platform-sandbox guard that must stay alive until the child has finished,
/// so sandbox resources (e.g., macOS temp profile files) are cleaned up
/// deterministically.
struct PreparedBashCommand {
    command: Command,
    sandbox_applied: bool,
    _sandbox_guard: Option<super::sandbox::SandboxGuard>,
}

/// Remove inherited Git variables that can redirect commands away from their
/// working directory. The caller must run this after sandbox application because
/// macOS replaces the command with a `sandbox-exec` wrapper.
fn scrub_ambient_git_environment(command: &mut Command) {
    for var in crate::config::git::AMBIENT_ENV_VARS {
        command.env_remove(var);
    }
}

/// Build the bash child command and apply the sandbox strategy required by
/// the policy. Sandbox-setup failures carry the preflight's telemetry events,
/// so an allow/warn verdict stays observable even when the command never runs.
fn prepare_bash_command(
    args: &BashExecutionArgs,
    cwd: &Path,
    sandbox_config: &super::sandbox::SandboxConfig,
    gate_events: &[CompensationEventTelemetry],
) -> Result<PreparedBashCommand, super::ToolError> {
    let use_sandbox = args.policy != super::sandbox::SandboxPolicy::DangerFullAccess;

    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg(&args.command)
        .current_dir(cwd)
        .env("AI_AGENT", "cake")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let sandbox_guard = if use_sandbox {
        if let Some(strategy) = super::sandbox::detect_platform()
            .map_err(|e| gate_tool_error(gate_events.to_vec(), e))?
        {
            Some(
                strategy
                    .apply(&mut command, sandbox_config)
                    .map_err(|e| gate_tool_error(gate_events.to_vec(), e))?,
            )
        } else {
            None
        }
    } else {
        tracing::debug!("Sandbox disabled; running without filesystem restrictions");
        None
    };

    scrub_ambient_git_environment(&mut command);

    Ok(PreparedBashCommand {
        command,
        sandbox_applied: sandbox_guard.is_some(),
        _sandbox_guard: sandbox_guard,
    })
}

/// Collect the denied-path references to append to a `[Sandbox restriction]`
/// notice and to `task_complete.permission_denials`. Only scans the command
/// when the run looks like a sandbox denial; otherwise it returns an empty
/// list. Kept off the hot path and out of `execute_bash_with_args` so that
/// function's cyclomatic complexity stays within the gate.
fn sandbox_denials(
    command: &str,
    cwd: &Path,
    config: &super::sandbox::SandboxConfig,
    sandbox_applied: bool,
    success: bool,
    output: &str,
    stderr: &str,
) -> Vec<SandboxPathRef> {
    if sandbox_denial_kind(sandbox_applied, success, output, stderr).is_none() {
        return Vec::new();
    }
    denied_path_refs_in_command(command, cwd, config)
}

/// Select the model-visible text form of a completed run's combined output:
/// empty stays empty, a read-cap cut gets a truncation marker, and a failed
/// sandboxed run that looks like a denial gets the appropriate sandbox notice.
fn compose_text_output(
    output: &str,
    stderr: &str,
    hit_cap: bool,
    read_cap: Option<usize>,
    success: bool,
    sandbox_applied: bool,
    denials: &[SandboxPathRef],
) -> String {
    if output.is_empty() {
        String::new()
    } else if hit_cap {
        let cap = read_cap.unwrap_or_default();
        format!("{output}\n[... output truncated at {cap} bytes ...]")
    } else if success {
        output.to_owned()
    } else if let Some(kind) = sandbox_denial_kind(sandbox_applied, success, output, stderr) {
        let (heading, guidance) = match kind {
            SandboxDenialKind::Confirmed => (
                "[Sandbox restriction]: This command was blocked by the filesystem sandbox. \
                 The sandbox restricts file access to the project directory and standard system paths.",
                "Do NOT retry with different workarounds — the restriction is intentional. \
                 Instead, inform the user that this command requires access outside the sandbox \
                 and suggest they run it directly in their terminal.",
            ),
            #[cfg(target_os = "linux")]
            SandboxDenialKind::Suspected => (
                "[Possible sandbox restriction]: This command failed with a permission error while \
                 the filesystem sandbox was active. The sandbox may have denied a path outside the \
                 project directory or standard system paths.",
                "If this is a sandbox denial, do not retry with different workarounds. Report the \
                 path and the suggested grant. If the target has ordinary filesystem permissions, \
                 report that instead.",
            ),
        };
        format!(
            "{output}\n\n{heading}{}\n{guidance}{}",
            sandbox_denial_detail(denials),
            ssh_sandbox_hint(output)
        )
    } else {
        output.to_owned()
    }
}

/// Build the denial-detail paragraph appended to a sandbox notice. When one or
/// more denied paths were found, the missing grant is named with advice that
/// matches the operation the command attempted.
fn sandbox_denial_detail(denials: &[SandboxPathRef]) -> String {
    if denials.is_empty() {
        return String::new();
    }
    let mut detail = String::from("\n\nPaths outside the sandbox grants:\n");
    for denial in denials {
        _ = writeln!(
            detail,
            "  - {} ({})",
            denial.path.display(),
            denial.operation.as_str()
        );
    }
    if denials
        .iter()
        .any(|denial| denial.operation == SandboxPathOperation::Write)
    {
        detail.push_str(
            "\nFor write access, add the directory to `[sandbox].writable` in global settings \
             or project settings.",
        );
    }
    if denials
        .iter()
        .any(|denial| denial.operation != SandboxPathOperation::Write)
    {
        detail.push_str(
            "\nFor read or execute access, add the file or directory to `[sandbox].read_only` \
             in global settings. `--add-dir` accepts directories only and grants read-only \
             access; `directories` grants read-write access.",
        );
    }
    detail
}

fn ssh_sandbox_hint(output: &str) -> &'static str {
    let ssh_failure = output.contains("Permission denied (publickey)")
        || (output.contains("Load key") && output.contains("Permission denied"))
        || output.contains("Could not open a connection to your authentication agent")
        || output.contains("Host key verification failed");
    if !ssh_failure {
        return "";
    }
    "\n\nSSH note: sandboxed commands can read `~/.ssh/config` and `~/.ssh/known_hosts` \
     but cannot read private keys. Load the key into an agent outside Cake \
     (`ssh-add ~/.ssh/id_ed25519`; verify with `ssh-add -l`), or add that key file to \
     `[sandbox].read_only` in global settings. Do not grant the whole `~/.ssh` directory."
}

struct SessionReservation {
    registry: super::bash_session_core::SessionRegistry,
    id: String,
    state: ReservationState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationState {
    Pending,
    Committed,
}

impl SessionReservation {
    fn commit(mut self) -> String {
        self.state = ReservationState::Committed;
        self.id.clone()
    }
}

impl Drop for SessionReservation {
    fn drop(&mut self) {
        if self.state == ReservationState::Pending {
            self.registry.discard(&self.id);
        }
    }
}

fn normalize_trailing_background(command: &str) -> (String, bool) {
    let trimmed = command.trim_end();
    if let Some(prefix) = trimmed.strip_suffix('&')
        && !prefix.ends_with(['&', '\\'])
    {
        return (prefix.trim_end().to_string(), true);
    }
    (command.to_string(), false)
}

async fn execute_bash_with_args(
    context: &super::ToolContext,
    mut args: BashExecutionArgs,
    cwd: PathBuf,
    sandbox_config: &super::sandbox::SandboxConfig,
    call_id: Option<String>,
) -> Result<super::ToolResult, super::ToolError> {
    let (command, stripped_background) = normalize_trailing_background(&args.command);
    args.command = command;
    let registry = context.bash_sessions.clone();
    let id = registry
        .start(args.command.clone(), Instant::now())
        .map_err(super::ToolError::new)?;
    let reservation = SessionReservation {
        registry,
        id,
        state: ReservationState::Pending,
    };
    let (preflight, sandbox_applied) =
        start_session(context, &args, &cwd, sandbox_config, call_id, &reservation).await?;
    let read = read_bash_session(&reservation, &args, &preflight).await?;
    let note = stripped_background
        .then_some("[Trailing & was removed before safety review and execution.]");
    if read.exit_code.is_none() || args.background {
        let id = reservation.commit();
        return Ok(format_yielded(
            &id,
            &read,
            preflight,
            context.limits.bash_output_cap(),
            note,
        ));
    }
    format_completed(
        &CompletionContext {
            context,
            command: &args.command,
            cwd: &cwd,
            sandbox_config,
            sandbox_applied,
            note,
        },
        &read,
        preflight,
    )
}

async fn read_bash_session(
    reservation: &SessionReservation,
    args: &BashExecutionArgs,
    preflight: &GatePreflight,
) -> Result<super::bash_session_core::SessionRead, super::ToolError> {
    if !args.background {
        reservation
            .registry
            .wait_for_completion(&reservation.id, Duration::from_secs(args.timeout))
            .await
            .map_err(|e| gate_tool_error(preflight.compensation_events.clone(), e))?;
    }
    reservation
        .registry
        .read(&reservation.id, Instant::now())
        .map_err(|e| gate_tool_error(preflight.compensation_events.clone(), e))
}

async fn start_session(
    context: &super::ToolContext,
    args: &BashExecutionArgs,
    cwd: &Path,
    sandbox_config: &super::sandbox::SandboxConfig,
    call_id: Option<String>,
    reservation: &SessionReservation,
) -> Result<(GatePreflight, bool), super::ToolError> {
    let preflight = bash_gate_preflight(context, args, cwd, call_id).await?;
    let events = &preflight.compensation_events;
    let PreparedBashCommand {
        command,
        sandbox_applied,
        _sandbox_guard: sandbox_guard,
    } = prepare_bash_command(args, cwd, sandbox_config, events)?;
    let child = SupervisedChild::spawn(command)
        .map_err(|e| gate_tool_error(events.clone(), format!("Failed to spawn command: {e}")))?;
    reservation
        .registry
        .attach_process(
            &reservation.id,
            child,
            sandbox_guard,
            Duration::from_secs(context.limits.bash_session_max_seconds),
        )
        .map_err(|e| gate_tool_error(events.clone(), e))?;
    Ok((preflight, sandbox_applied))
}

fn format_yielded(
    id: &str,
    read: &super::bash_session_core::SessionRead,
    preflight: GatePreflight,
    max_bytes: usize,
    note: Option<&str>,
) -> super::ToolResult {
    let mut events = preflight.compensation_events;
    let (mut output, truncated) = super::bash_session::cap_output(
        &read.output.output,
        max_bytes,
        read.output.dropped_bytes > 0,
    );
    if truncated {
        match spill_output(&read.output.output) {
            Ok(path) => {
                _ = write!(output, "\nCaptured output saved to: {}", path.display());
            },
            Err(e) => debug!("Failed to spill yielded Bash output: {e}"),
        }
    }
    push_truncation_event_if(
        &mut events,
        "Bash",
        read.output.dropped_bytes > 0,
        truncated,
    );
    let elapsed = format_seconds_tenths(read.elapsed.as_millis());
    let gap = if read.output.dropped_bytes > 0 {
        format!(
            "\n[Oldest output was dropped: {} bytes since the last read.]",
            read.output.dropped_bytes
        )
    } else {
        String::new()
    };
    let note = note.map_or(String::new(), |value| format!("\n{value}"));
    let (footer, instruction) = read.exit_code.map_or_else(
        || (format!("[still running | session: {id} | {elapsed}s]"),
            format!("The command was NOT killed; it is still running. Use BashSession with session \"{id}\" to poll for new output or kill it.")),
        |code| (format!("[session: {id} | exit:{code} | {elapsed}s]"),
            format!("The command has finished. Use BashSession with session \"{id}\" to read its final output.")),
    );
    let result = format!("{output}\n\n{footer}{gap}{note}\n{instruction}");
    super::ToolResult {
        output: prepend_safety_warnings(result, &preflight.warnings),
        images: Vec::new(),
        compensation_events: events,
        permission_denials: Vec::new(),
    }
}

struct CompletionContext<'a> {
    context: &'a super::ToolContext,
    command: &'a str,
    cwd: &'a Path,
    sandbox_config: &'a super::sandbox::SandboxConfig,
    sandbox_applied: bool,
    note: Option<&'a str>,
}

fn format_completed(
    meta: &CompletionContext<'_>,
    read: &super::bash_session_core::SessionRead,
    preflight: GatePreflight,
) -> Result<super::ToolResult, super::ToolError> {
    let mut events = preflight.compensation_events;
    let exit_code = read.exit_code.unwrap_or(-1);
    let success = exit_code == 0;
    let stderr = &read.stderr;
    let output = &read.output.output;
    if let Some(initialization) =
        sandbox_initialization_output(meta.sandbox_applied, stderr, &read.output.raw)
    {
        return Err(sandbox_initialization_tool_error(&initialization, events));
    }
    if is_binary_data(&read.output.raw) {
        return Ok(format_completed_binary(
            meta.context,
            read,
            exit_code,
            &preflight.warnings,
            events,
        ));
    }
    let denials = sandbox_denials(
        meta.command,
        meta.cwd,
        meta.sandbox_config,
        meta.sandbox_applied,
        success,
        output,
        stderr,
    );
    let result = compose_text_output(
        output,
        stderr,
        false,
        None,
        success,
        meta.sandbox_applied,
        &denials,
    );
    let mut result = annotate_empty_search_result(meta.command, result, exit_code, stderr);
    if let Some(note) = meta.note {
        result.push('\n');
        result.push_str(note);
    }
    let result = append_journal_gap(result, read.output.dropped_bytes);
    let spilled = result.len() > meta.context.limits.bash_output_cap();
    let result = truncate_output(
        &result,
        meta.context.limits.bash_output_cap(),
        read.output.dropped_bytes > 0,
        exit_code,
        read.elapsed.as_millis(),
        should_warn_exit_zero_stderr(success, stderr),
    );
    push_truncation_event_if(&mut events, "Bash", read.output.dropped_bytes > 0, spilled);
    let termination = read
        .termination
        .map_or(String::new(), |why| format!("\n[Session {why}.]"));
    Ok(super::ToolResult {
        output: prepend_safety_warnings(format!("{result}{termination}"), &preflight.warnings),
        images: Vec::new(),
        compensation_events: events,
        permission_denials: denials
            .iter()
            .map(SandboxPathRef::permission_label)
            .collect(),
    })
}

fn format_completed_binary(
    context: &super::ToolContext,
    read: &super::bash_session_core::SessionRead,
    exit_code: i32,
    warnings: &[String],
    mut events: Vec<CompensationEventTelemetry>,
) -> super::ToolResult {
    let result = handle_binary_output(
        &read.output.raw,
        exit_code,
        read.elapsed.as_millis(),
        should_warn_exit_zero_stderr(exit_code == 0, &read.stderr),
    );
    let result = append_journal_gap(result, read.output.dropped_bytes);
    let spilled = read.output.raw.len() > context.limits.bash_output_cap();
    push_truncation_event_if(&mut events, "Bash", read.output.dropped_bytes > 0, spilled);
    super::ToolResult {
        output: prepend_safety_warnings(result, warnings),
        images: Vec::new(),
        compensation_events: events,
        permission_denials: Vec::new(),
    }
}

fn append_journal_gap(output: String, dropped_bytes: usize) -> String {
    if dropped_bytes == 0 {
        output
    } else {
        format!("{output}\n[Oldest output was dropped: {dropped_bytes} bytes since the last read.]")
    }
}

/// Push an `output_truncation` compensation event when a Bash run hit the
/// read cap (process killed) or its output spilled to a temp file. One event
/// per run that truncated, whichever mechanism fired.
fn push_truncation_event_if(
    events: &mut Vec<CompensationEventTelemetry>,
    tool: &str,
    read_cap: bool,
    spilled: bool,
) {
    if read_cap || spilled {
        events.push(CompensationEventTelemetry::new(
            CompensationKind::OutputTruncation,
            Some(tool.to_string()),
        ));
    }
}

/// The result of a gate preflight that allows the command to run: the
/// warnings to prepend to the output plus the telemetry events recorded for
/// this call.
struct GatePreflight {
    warnings: Vec<String>,
    compensation_events: Vec<CompensationEventTelemetry>,
}

/// Run the command-policy pipeline for one Bash call.
///
/// The gate pipeline is the only non-sandbox command gate: every command is
/// evaluated before spawn, and it stays active under `danger-full-access` and
/// `CAKE_SANDBOX=off`.
///
/// A decision or fail-closed denial is projected onto the legacy
/// `judge_*` compensation events for the current metrics surface, including on
/// the `Err` path, and each event carries the one-way digest of the transcript
/// call it evaluated. The tool layer never sees provider clients or prompts.
async fn bash_gate_preflight(
    context: &super::ToolContext,
    args: &BashExecutionArgs,
    cwd: &Path,
    call_id: Option<String>,
) -> Result<GatePreflight, super::ToolError> {
    let raw_call_id = call_id.as_deref();

    if args.command.trim().is_empty() {
        return Ok(GatePreflight {
            warnings: Vec::new(),
            compensation_events: Vec::new(),
        });
    }

    let Some(pipeline) = context.gates.as_deref() else {
        return Err(fail_closed_tool_error(
            "missing_context",
            "no command-policy gate is configured for this run",
            raw_call_id,
        ));
    };
    bash_pipeline_preflight(pipeline, context, args, cwd, raw_call_id).await
}

/// Run one request through a resolved pipeline and map the outcome onto the
/// tool result.
async fn bash_pipeline_preflight(
    pipeline: &crate::gates::composer::GatePipeline,
    context: &super::ToolContext,
    args: &BashExecutionArgs,
    cwd: &Path,
    raw_call_id: Option<&str>,
) -> Result<GatePreflight, super::ToolError> {
    let (request, script_path) =
        gate_request(context, args, cwd, raw_call_id, !pipeline.is_bypassed())?;
    match pipeline.check(request).await {
        Ok(outcome) => {
            let mut preflight = preflight_from_outcome(outcome, raw_call_id);
            if let Some(path) = &script_path {
                let note = script_evidence_note(path);
                match &mut preflight {
                    Ok(preflight) => preflight.warnings.push(note),
                    Err(error) => {
                        error.message.push_str("\n\n");
                        error.message.push_str(&note);
                    },
                }
            }
            preflight
        },
        Err(error) => {
            let mut message = fail_closed_message(gate_pipeline_error_message(&error));
            if let Some(path) = &script_path {
                message.push_str("\n\n");
                message.push_str(&script_evidence_note(path));
            }
            Err(super::ToolError {
                message,
                compensation_events: vec![
                    CompensationEventTelemetry::judge_fail_closed(error.class().as_str())
                        .with_call_id(raw_call_id),
                ],
            })
        },
    }
}

fn preflight_from_outcome(
    outcome: crate::gates::composer::PipelineOutcome,
    raw_call_id: Option<&str>,
) -> Result<GatePreflight, super::ToolError> {
    if outcome.bypassed {
        return Ok(GatePreflight {
            warnings: Vec::new(),
            compensation_events: vec![
                CompensationEventTelemetry::judge_bypass().with_call_id(raw_call_id),
            ],
        });
    }
    let compensation_events = legacy_verdict_event(&outcome, raw_call_id)
        .into_iter()
        .collect::<Vec<_>>();
    match outcome.authorization {
        PipelineAuthorization::Run => Ok(GatePreflight {
            warnings: outcome.annotations,
            compensation_events,
        }),
        PipelineAuthorization::Block { message } => Err(super::ToolError {
            message: format!("BLOCKED\n\nReason: {message}"),
            compensation_events,
        }),
    }
}

/// Project a generic pipeline decision onto the legacy `judge_verdict`
/// compensation event. The generic `gate_decision` record carries the gate
/// identity; this event keeps existing denial attribution and metrics working
/// while the historical readers remain in place.
fn legacy_verdict_event(
    outcome: &crate::gates::composer::PipelineOutcome,
    raw_call_id: Option<&str>,
) -> Option<CompensationEventTelemetry> {
    let (decision, code, overridden) = if let Some(decision) = outcome.verdict {
        let code = outcome
            .deciding_gate
            .as_ref()
            .and_then(|gate| outcome.stages.iter().find(|stage| &stage.gate == gate))
            .and_then(|stage| stage.code.as_deref());
        (decision, code, outcome.overridden)
    } else {
        let stage = overridden_block(outcome)?;
        (GateDecision::Block, stage.code.as_deref(), true)
    };
    let latency_ms = u64::try_from(outcome.latency.as_millis()).unwrap_or(u64::MAX);
    Some(
        CompensationEventTelemetry::judge_verdict(decision.as_str(), code, latency_ms, overridden)
            .with_call_id(raw_call_id),
    )
}

fn overridden_block(outcome: &crate::gates::composer::PipelineOutcome) -> Option<&StageOutcome> {
    outcome.stages.iter().find(|stage| {
        stage.mode == GateMode::Enforce
            && stage.overridden
            && stage.decision == Some(GateDecision::Block)
    })
}

/// Build the gate request for one Bash call, collecting any directly
/// referenced script as bounded untrusted evidence.
///
/// Returns the collected script's path so the caller can describe what
/// evidence accompanied the gate request.
fn gate_request(
    context: &super::ToolContext,
    args: &BashExecutionArgs,
    cwd: &Path,
    raw_call_id: Option<&str>,
    collect_evidence: bool,
) -> Result<(GateRequest, Option<String>), super::ToolError> {
    let evidence = if collect_evidence {
        crate::clients::tools::script_evidence::collect(context, &args.command)
            .map_err(|detail| {
                super::ToolError {
                    message: format!(
                        "BLOCKED\n\nReferenced script evidence could not be collected, so the command was not executed and no gate request was sent. {detail}\nUse an existing readable regular UTF-8 script within the configured Read grants (at most 32 KiB), or inline the intended command."
                    ),
                    compensation_events: vec![
                        CompensationEventTelemetry::judge_fail_closed("script_evidence")
                            .with_call_id(raw_call_id),
                    ],
                }
            })?
    } else {
        None
    };
    let script_path = evidence.as_ref().map(|evidence| evidence.path.clone());
    let script_evidence = evidence.into_iter().collect();
    let input = BashInput {
        command: args.command.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        reason: args.reason.clone(),
        repo_digest: repo_state_digest(cwd),
        script_evidence,
    };
    let session = CheckSession {
        call_id: raw_call_id.map(String::from),
        ..CheckSession::default()
    };
    Ok((GateRequest::new(input).with_session(session), script_path))
}

/// Model-visible note naming the collected script sent with the gate request.
///
/// The note never claims a gate inspected the contents: a configured gate may
/// decide from command text alone or may not use the evidence at all.
fn script_evidence_note(path: &str) -> String {
    let path = serde_json::json!(path);
    format!(
        "Referenced script {path} was collected as untrusted evidence for the configured policy gate (dependencies and later changes not covered)."
    )
}

/// The model-visible text for a pipeline failure.
fn gate_pipeline_error_message(error: &GatePipelineError) -> String {
    match error {
        GatePipelineError::NoEnforceGate => {
            "no command-policy gate is configured for this run".to_string()
        },
        GatePipelineError::Startup { failure, .. } | GatePipelineError::Check { failure, .. } => {
            failure.message.clone()
        },
    }
}

/// Format a fail-closed block message for gate failures: the command is not
/// executed and the model sees why.
fn fail_closed_message(error: impl std::fmt::Display) -> String {
    format!(
        "BLOCKED\n\nThe command-policy gate was unavailable, so this command was \
         not executed (fail-closed).\n\n{error}"
    )
}

/// Build the tool error for a fail-closed denial, recording the failure class
/// so the denial is observable in telemetry.
fn fail_closed_tool_error(
    class: &'static str,
    error: impl std::fmt::Display,
    raw_call_id: Option<&str>,
) -> super::ToolError {
    let event = CompensationEventTelemetry::judge_fail_closed(class).with_call_id(raw_call_id);
    super::ToolError {
        message: fail_closed_message(error),
        compensation_events: vec![event],
    }
}

/// Attach the gate preflight's telemetry events to a post-preflight tool
/// error, so an `allow`/`warn` decision stays observable even when the command
/// itself fails after the gate (timeout, spawn failure, sandbox-init failure,
/// lifecycle read error). Without this the decision recorded by the preflight
/// would be silently dropped on exactly the sessions the metrics exist to
/// analyze (`review F-001`).
fn gate_tool_error(
    events: Vec<CompensationEventTelemetry>,
    message: impl Into<String>,
) -> super::ToolError {
    super::ToolError {
        message: message.into(),
        compensation_events: events,
    }
}

/// If `output` exceeds `max_bytes`, write the full text to a temporary file
/// and return a summary pointing to that file. Otherwise return the output
/// with the metadata footer appended. `max_bytes` is the effective
/// `bash_output_max_bytes` budget after the shared producer ceiling is
/// applied. `force` returns the spill summary even when the captured text fits,
/// for a capture that already dropped earlier bytes. The temp file receives
/// only the raw command output (no footer); the footer is included in the
/// inline summary so it is always visible in the tool response.
pub(super) fn truncate_output(
    output: &str,
    max_bytes: usize,
    force: bool,
    exit_code: i32,
    elapsed_ms: u128,
    warn_exit_zero_stderr: bool,
) -> String {
    if !force && output.len() <= max_bytes {
        return append_metadata(output, exit_code, elapsed_ms, warn_exit_zero_stderr);
    }

    let footer = format_metadata_suffix(exit_code, elapsed_ms, warn_exit_zero_stderr);
    let total_bytes = output.len();
    let total_lines = output.lines().count();
    let intro = if force {
        "Captured output not retained"
    } else {
        "Output too long"
    };
    let half = TOOL_OUTPUT_PREVIEW_BYTES / 2;
    let head_end = output.floor_char_boundary(half);
    let tail_start = output.ceil_char_boundary(total_bytes.saturating_sub(half));
    let head = output.get(..head_end).unwrap_or("");
    let tail = output.get(tail_start..).unwrap_or("");

    let write_result = spill_output(output);

    match write_result {
        Ok(tmp_path) => format!(
            "[{intro} — {total_bytes} bytes, {total_lines} lines; result not retained in \
             the session.]\n\
             Captured output saved to: {path}\n\
             You can search it with `grep` or view portions with `head`/`tail`.\n\
             Consider reformulating the command to produce less output.\n\n\
             --- first ~{half} bytes ---\n{head}\n\n\
             --- last ~{half} bytes ---\n{tail}\n{footer}",
            path = tmp_path.display(),
        ),
        Err(e) => {
            debug!("Failed to write overflow output to temp file: {e}");
            format!(
                "[{intro} — {total_bytes} bytes, {total_lines} lines; result not retained in \
                 the session. The command was too verbose; reformulate with less output \
                 (e.g. pipe through `head`, `tail`, or `grep`).]\n\n\
                 --- first ~{half} bytes ---\n{head}\n\n\
                 --- last ~{half} bytes ---\n{tail}\n{footer}",
            )
        },
    }
}

pub(super) fn spill_output(output: &str) -> std::io::Result<PathBuf> {
    let dir = bash_temp_output_dir()?;
    let path = dir.join(format!("bash_output_{}.txt", uuid::Uuid::new_v4()));
    std::fs::write(&path, output)?;
    Ok(path)
}

/// Prepend soft safety warnings to command output, if any.
///
/// `truncate_output` always returns a non-empty string (at minimum the
/// metadata footer), so the warning is safely interleaved with `\n\n`.
fn prepend_safety_warnings(output: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        output
    } else {
        format!("{}\n\n{output}", warnings.join("\n\n"))
    }
}
