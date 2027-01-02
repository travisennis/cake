//! Client implementations for AI model providers.
//!
//! This module contains the [`Agent`] orchestrator, tool definitions, and
//! API-specific request/response handling for interacting with AI backends.
//!
//! # Architecture
//!
//! - [`Agent`] - Main orchestrator that manages conversation loops and tool execution
//! - `tools` - Tool definitions for Bash, `BashSession`, Read, Edit, and Write operations
//! - `chat_completions` / `responses` - API-specific request handlers

mod agent;
pub mod agent_observer;
mod agent_runner;
mod agent_state;
pub mod backend;
mod chat_completions;
mod chat_stream;
mod chat_types;
pub mod compaction;
pub mod image_budget;
mod image_source;
pub mod mcp;
mod prompt_images;
mod provider_edge;
mod provider_strategy;
mod provider_stream;
pub mod request_body;
pub mod response_stall;
mod responses;
mod responses_types;
pub mod retry;
pub mod session_title;
mod sse;
mod subagent;
pub mod termination;
mod tls;
pub mod tool_output;
mod tools;

pub use agent::Agent;
#[doc(inline)]
pub use backend::ToolChoice;
pub use prompt_images::{PromptImageSource, PromptImageValidator};
pub use subagent::{
    AgentBlueprint, AgentBlueprintParts, AgentIdentity, PromptEnvironment, ResolvedCompaction,
    SharedHookConfig, SpawnScope, SubagentRuntime, SubagentSupervisor, resolve_gated_tool_context,
};
pub use tls::set_interactive_trust;
pub use tls::validate_environment as validate_tls_environment;
pub use tools::ToolContext;
pub use tools::format_tool_list_section_with_mcp_and_skill_search;
pub use tools::skill_search_enabled;
pub use tools::tool_search_enabled;
pub use tools::{
    BuiltinToolFilterReason, BuiltinToolInventoryEntry, TOOL_SEARCH_NAME, builtin_tool_inventory,
};
pub use tools::{ExternalServerInfo, ExternalToolInfo};
pub use tools::{
    GrantReport, GrantReportInputs, compute_temp_directories, resolve_sandbox_policy_with_source,
};
pub use tools::{SandboxPolicy, resolve_linked_worktree_dirs, resolve_sandbox_policy};

/// Re-exported so hook payloads parse tool arguments through the same repair
/// pass the corresponding tool executors apply, keeping the hook view of
/// `tool_input` aligned with what the tool will act on (#185). The crate has
/// no library target, so this is internal. Which tools repair is declared by
/// each registry entry and queried per call (#277).
pub use tools::repair_json_args;

/// Whether a typed agent failure's `Display` may embed provider or model text.
///
/// Type identity lets exit-code classification settle these failures before
/// message-pattern fallback so an untrusted payload cannot change the code.
pub fn is_external_text_failure(cause: &(dyn std::error::Error + 'static)) -> bool {
    cause
        .downcast_ref::<crate::types::LimitExceededError>()
        .is_some()
        || cause.downcast_ref::<crate::types::CutOffError>().is_some()
        || cause
            .downcast_ref::<backend::ProviderStreamError>()
            .is_some()
        || cause
            .downcast_ref::<backend::ResponseDecodeError>()
            .is_some()
        || cause
            .downcast_ref::<backend::ResponseParseError>()
            .is_some()
        || cause
            .downcast_ref::<responses::ResponsesStreamFailed>()
            .is_some()
}

/// Return a provider-error detail that is safe for telemetry and other
/// out-of-band sinks.
///
/// Typed provider errors keep a bounded response preview for human diagnostics.
/// These sinks must not carry provider response bytes, so this walks the error
/// chain and returns the preview-free detail for each known type.
pub fn telemetry_safe_provider_error_detail(error: &anyhow::Error) -> Option<String> {
    for cause in error.chain() {
        if let Some(stall) = cause.downcast_ref::<response_stall::ResponseStall>() {
            return Some(stall.telemetry_detail());
        }
        if let Some(decode) = cause.downcast_ref::<backend::ResponseDecodeError>() {
            return Some(decode.telemetry_detail());
        }
        if let Some(parse) = cause.downcast_ref::<backend::ResponseParseError>() {
            return Some(parse.telemetry_detail().to_string());
        }
    }
    None
}

#[cfg(test)]
mod provider_adapters_tests;
