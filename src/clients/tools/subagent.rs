//! The built-in `Subagent` tool for in-process child runs.
//!
//! The tool schema stays small and stable; the model-facing description
//! carries a bounded catalog of the configured `[subagents.<name>]`
//! definitions. Execution delegates to the session runtime through the
//! dispatch scope, so the tool never owns session or child-run state. A child
//! that finishes within the yield window returns its final text; otherwise the
//! tool returns the run ID that `SubagentSession` controls.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::clients::SpawnScope;
use crate::clients::subagent::execute_tool;
use crate::clients::tools::{Tool, ToolContext, ToolEntry, ToolError, ToolResult};
use crate::config::subagents::ResolvedSubagentsSettings;
use crate::text::bounded_description;

/// Registered name of the child-agent tool.
pub const SUBAGENT_NAME: &str = "Subagent";

/// Registered name of the child-session control tool.
pub const SUBAGENT_SESSION_NAME: &str = "SubagentSession";

/// Default foreground yield window in seconds.
const YIELD_TIMEOUT_DEFAULT_SECS: u64 = 60;

/// Floor for the model-supplied yield window; a zero window would always
/// yield before a fresh child can finish.
const YIELD_TIMEOUT_MIN_SECS: u64 = 1;

/// Ceiling for the model-supplied yield window in seconds.
const YIELD_TIMEOUT_MAX_SECS: u64 = 60;

/// Maximum rendered definition catalog characters.
const MAX_CATALOG_CHARS: usize = 4000;

/// Maximum characters in one definition description.
const MAX_DEFINITION_DESCRIPTION_CHARS: usize = 200;

/// Maximum characters in one definition's model/tools/skills summary field.
const MAX_SUMMARY_LIST_CHARS: usize = 200;

/// Characters reserved for the catalog omission notice.
const OMISSION_NOTICE_CHARS: usize = 128;

/// Base tool description with the catalog placeholder.
const BASE_DESCRIPTION: &str = include_str!("subagent-description.txt");

/// Whether a tool name is one of the built-in delegation tools excluded from
/// children in the initial single-level implementation.
pub fn is_delegation_tool(name: &str) -> bool {
    matches!(name, SUBAGENT_NAME | SUBAGENT_SESSION_NAME)
}

/// Return the model-facing `Subagent` tool definition.
pub(super) fn subagent_tool(settings: &ResolvedSubagentsSettings) -> Tool {
    Tool {
        type_: "function".to_string(),
        name: SUBAGENT_NAME.to_string(),
        description: render_description(settings),
        parameters: serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "Optional configured [subagents.<name>] definition name. Omit for an unnamed spawn that inherits the parent configuration when named_only is false."
                },
                "prompt": {
                    "type": "string",
                    "description": "Task prompt for the child agent."
                },
                "timeout": {
                    "type": "number",
                    "description": "Seconds to wait before yielding a running child (default: 60; range 1-60)"
                },
                "background": {
                    "type": "boolean",
                    "description": "Return the run ID immediately while the child keeps running"
                }
            },
            "required": ["prompt"]
        }),
    }
}

/// Build the registry entry for the `Subagent` tool.
pub fn subagent_tool_entry(settings: &ResolvedSubagentsSettings) -> ToolEntry {
    let definition = subagent_tool(settings);
    ToolEntry::new(definition, |context, scope, arguments| {
        Box::pin(async move { Box::pin(execute(context, scope, &arguments)).await })
    })
    .read_safe()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    agent: Option<String>,
    prompt: String,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    timeout: Option<u64>,
}

async fn execute(
    context: Arc<ToolContext>,
    scope: SpawnScope,
    arguments: &str,
) -> Result<ToolResult, ToolError> {
    let args: Arguments = serde_json::from_str(arguments)
        .map_err(|error| ToolError::new(format!("Invalid Subagent arguments: {error}")))?;
    if args.prompt.trim().is_empty() {
        return Err(ToolError::new(
            "Invalid Subagent arguments: prompt must not be empty",
        ));
    }
    let timeout = Duration::from_secs(
        args.timeout
            .unwrap_or(YIELD_TIMEOUT_DEFAULT_SECS)
            .clamp(YIELD_TIMEOUT_MIN_SECS, YIELD_TIMEOUT_MAX_SECS),
    );
    let output = Box::pin(execute_tool(
        context,
        scope,
        args.agent,
        args.prompt,
        args.background,
        timeout,
    ))
    .await?;
    Ok(ToolResult {
        output,
        images: Vec::new(),
        compensation_events: Vec::new(),
        permission_denials: Vec::new(),
    })
}

fn render_description(settings: &ResolvedSubagentsSettings) -> String {
    BASE_DESCRIPTION.replace("{{SUBAGENT_CATALOG}}", &render_catalog(settings))
}

fn render_catalog(settings: &ResolvedSubagentsSettings) -> String {
    if settings.definitions.is_empty() {
        return "No named `[subagents.<name>]` definitions are configured; unnamed spawns inherit the parent configuration unless `[subagents].named_only = true`."
            .to_string();
    }
    let mut catalog = String::new();
    if settings.named_only {
        catalog.push_str(
            "Only named definitions are allowed because `[subagents].named_only = true`.\n\n",
        );
    }
    catalog.push_str("Configured definitions:\n");
    let total = settings.definitions.len();
    let mut omitted = 0;
    for (index, (name, definition)) in settings.definitions.iter().enumerate() {
        let line = definition_line(name, definition);
        let used = catalog.chars().count();
        let line_chars = line.chars().count();
        if used + line_chars + OMISSION_NOTICE_CHARS > MAX_CATALOG_CHARS {
            omitted = total - index;
            break;
        }
        catalog.push_str(&line);
    }
    if omitted > 0 {
        let noun = if omitted == 1 {
            "definition"
        } else {
            "definitions"
        };
        _ = writeln!(
            catalog,
            "... and {omitted} more {noun} omitted; see settings.toml."
        );
    }
    catalog
}

fn definition_line(
    name: &str,
    definition: &crate::config::subagents::ResolvedSubagentDefinition,
) -> String {
    let description = definition
        .description
        .as_deref()
        .and_then(|text| bounded_description(text, MAX_DEFINITION_DESCRIPTION_CHARS, false))
        .unwrap_or_else(|| "no description".to_string());
    let mut details = Vec::new();
    if let Some(model) = definition.model.as_deref() {
        details.push(format!("model: {model}"));
    } else {
        details.push("model: inherited".to_string());
    }
    if let Some(tools) = definition.tools.as_deref() {
        details.push(format!("tools: {}", summarize_names(tools)));
    } else {
        details.push("tools: inherited".to_string());
    }
    if let Some(skills) = definition.skills.as_deref() {
        details.push(format!("skills: {}", summarize_names(skills)));
    }
    if let Some(sandbox) = definition.sandbox {
        details.push(format!("sandbox: {}", sandbox.label()));
    }
    format!("- `{name}`: {description} ({})\n", details.join("; "))
}

fn summarize_names(names: &[String]) -> String {
    if names.is_empty() {
        return "none".to_string();
    }
    let joined = names.join(", ");
    if joined.chars().count() <= MAX_SUMMARY_LIST_CHARS {
        return joined;
    }
    let mut bounded: String = joined
        .chars()
        .take(MAX_SUMMARY_LIST_CHARS.saturating_sub(3))
        .collect();
    bounded.push_str("...");
    bounded
}
