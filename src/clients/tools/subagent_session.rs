//! The built-in `SubagentSession` tool for controlling child runs.
//!
//! The tool exposes the session-scoped runtime's live and retained child
//! runs: status, wait, cancel, and list. Execution delegates to the runtime
//! through the dispatch scope, so the tool never owns session or child-run
//! state.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use uuid::Uuid;

use crate::clients::SpawnScope;
use crate::clients::subagent::{SubagentSessionAction, execute_session_tool};
use crate::clients::tools::{
    SUBAGENT_SESSION_NAME, Tool, ToolContext, ToolEntry, ToolError, ToolResult,
};

/// Default wait timeout in whole seconds.
const WAIT_TIMEOUT_DEFAULT_SECS: u64 = 60;

/// Maximum wait timeout in whole seconds.
const WAIT_TIMEOUT_MAX_SECS: u64 = 600;

pub(super) fn subagent_session_tool() -> Tool {
    Tool {
        type_: "function".to_string(),
        name: SUBAGENT_SESSION_NAME.to_string(),
        description: include_str!("subagent-session-description.txt").to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"type": "string", "enum": ["status", "wait", "cancel", "list"]},
                "run_id": {"type": "string", "description": "Subagent run ID returned by Subagent; required for status, wait, and cancel"},
                "timeout": {"type": "integer", "minimum": 0, "description": "Whole seconds to wait for a running child on wait (default 60, maximum 600; 0 polls immediately)"}
            },
            "required": ["action"]
        }),
    }
}

/// Build the registry entry for the `SubagentSession` tool.
pub fn subagent_session_tool_entry() -> ToolEntry {
    ToolEntry::new(subagent_session_tool(), |context, scope, arguments| {
        Box::pin(async move { Box::pin(execute(context, scope, &arguments)).await })
    })
    .read_safe()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    action: String,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
}

async fn execute(
    _context: Arc<ToolContext>,
    scope: SpawnScope,
    arguments: &str,
) -> Result<ToolResult, ToolError> {
    let args: Arguments = serde_json::from_str(arguments)
        .map_err(|error| ToolError::new(format!("Invalid SubagentSession arguments: {error}")))?;
    let action = parse_action(&args)?;
    let output = execute_session_tool(scope, action).await?;
    Ok(ToolResult {
        output,
        images: Vec::new(),
        compensation_events: Vec::new(),
        permission_denials: Vec::new(),
    })
}

fn parse_action(args: &Arguments) -> Result<SubagentSessionAction, ToolError> {
    if args.action == "list" {
        return list_action(args);
    }
    let run_id = parse_run_id(args.run_id.as_deref())?;
    match args.action.as_str() {
        "status" => status_action(args, run_id),
        "wait" => Ok(SubagentSessionAction::Wait {
            run_id,
            timeout: Duration::from_secs(
                args.timeout
                    .unwrap_or(WAIT_TIMEOUT_DEFAULT_SECS)
                    .min(WAIT_TIMEOUT_MAX_SECS),
            ),
        }),
        "cancel" => cancel_action(args, run_id),
        other => Err(ToolError::new(format!(
            "Invalid SubagentSession arguments: unknown action '{other}'; expected status, wait, cancel, or list"
        ))),
    }
}

fn status_action(args: &Arguments, run_id: Uuid) -> Result<SubagentSessionAction, ToolError> {
    reject_timeout(args)?;
    Ok(SubagentSessionAction::Status { run_id })
}

fn cancel_action(args: &Arguments, run_id: Uuid) -> Result<SubagentSessionAction, ToolError> {
    reject_timeout(args)?;
    Ok(SubagentSessionAction::Cancel { run_id })
}

fn list_action(args: &Arguments) -> Result<SubagentSessionAction, ToolError> {
    if args.run_id.is_some() {
        return Err(ToolError::new(
            "Invalid SubagentSession arguments: run_id is not valid with action list",
        ));
    }
    reject_timeout(args)?;
    Ok(SubagentSessionAction::List)
}

fn reject_timeout(args: &Arguments) -> Result<(), ToolError> {
    if args.timeout.is_some() {
        return Err(ToolError::new(format!(
            "Invalid SubagentSession arguments: timeout is only valid with action wait, not {}",
            args.action
        )));
    }
    Ok(())
}

fn parse_run_id(value: Option<&str>) -> Result<Uuid, ToolError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Err(ToolError::new(
            "Invalid SubagentSession arguments: status, wait, and cancel require run_id",
        ));
    };
    Uuid::parse_str(value).map_err(|_error| {
        ToolError::new(format!(
            "Invalid SubagentSession arguments: run_id '{value}' is not a valid run ID"
        ))
    })
}
