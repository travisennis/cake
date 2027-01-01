//! Declarative subagent policy and named agent definitions.
//!
//! The raw `[subagents]` table mixes policy keys with arbitrary named
//! definition tables. [`SubagentsSettings::deserialize`] distinguishes those
//! shapes, preserves unknown definition keys for the existing settings
//! warning diagnostics, and leaves semantic merge and authority checks to
//! [`SubagentsAccumulator`].
//!
//! A definition can only narrow the parent run: `tools` and `skills` are
//! allowlists intersected at runtime, `read_only` and `sandbox` choose a
//! stricter policy, and instructions append to the subagent preamble.
//! Definitions cannot add filesystem grants, gates, proxy routes, MCP servers,
//! hooks, toolbox tools, or a replacement system prompt. A project definition
//! may select a model only when the user authorized that named target in
//! global settings with `allow_project_model = true`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::config::settings::{
    CompactionStrategy, CompactionSummarizerSelection, LoadedSettings,
    SEPARATE_SUMMARIZER_CONTINUATION_REASON, SettingsOrigin, StaticStrategyResolution,
    validate_summary_generation_limits,
};

const POLICY_KEYS: [&str; 2] = ["enabled", "named_only"];

const FORBIDDEN_DEFINITION_KEYS: [(&str, &str); 17] = [
    ("allowed_paths", "filesystem grants"),
    ("default_model", "model selection"),
    ("directories", "filesystem grants"),
    ("env", "environment variables"),
    ("gates", "command-policy gates"),
    ("hooks", "hooks"),
    ("mcp", "MCP servers"),
    ("mcp_servers", "MCP servers"),
    ("models", "model definitions"),
    ("profiles", "profile overlays"),
    ("prompt", "system prompt replacement"),
    ("proxy", "provider routing"),
    ("read_only_paths", "filesystem grants"),
    ("system_prompt", "system prompt replacement"),
    ("toolbox", "toolbox tools"),
    ("toolbox_tools", "toolbox tools"),
    ("writable", "filesystem grants"),
];

/// Raw `[subagents]` settings table.
///
/// Policy keys are optional so a project overlay can change only what it
/// declares. Every other table key is a named definition.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SubagentsSettings {
    /// Whether first-party subagent delegation is enabled. Defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Whether unnamed delegation is rejected. Defaults to false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_only: Option<bool>,
    /// Named agent definitions keyed by definition name.
    #[serde(flatten)]
    pub definitions: BTreeMap<String, SubagentDefinition>,
}

impl<'de> Deserialize<'de> for SubagentsSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SubagentsVisitor;

        impl<'de> Visitor<'de> for SubagentsVisitor {
            type Value = SubagentsSettings;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a [subagents] table of policy keys and named definitions")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut settings = SubagentsSettings::default();
                let mut seen = BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!(
                            "duplicate key '{key}' in [subagents]"
                        )));
                    }
                    let value: toml::Value = map.next_value()?;
                    apply_entry::<A::Error>(&mut settings, key, value)?;
                }
                Ok(settings)
            }
        }

        deserializer.deserialize_map(SubagentsVisitor)
    }
}

fn apply_entry<E: de::Error>(
    settings: &mut SubagentsSettings,
    key: String,
    value: toml::Value,
) -> Result<(), E> {
    match key.as_str() {
        "enabled" => settings.enabled = Some(policy_bool::<E>(&key, value)?),
        "named_only" => settings.named_only = Some(policy_bool::<E>(&key, value)?),
        _ => {
            if let toml::Value::Table(table) = value {
                let definition = parse_definition(&key, table).map_err(E::custom)?;
                settings.definitions.insert(key, definition);
            }
        },
    }
    Ok(())
}

fn policy_bool<E: de::Error>(key: &str, value: toml::Value) -> Result<bool, E> {
    match value {
        toml::Value::Boolean(value) => Ok(value),
        toml::Value::Table(_) => Err(E::custom(format!(
            "[subagents].{key} is a reserved policy key and must be a boolean; it cannot name a definition table"
        ))),
        other => Err(E::custom(format!(
            "[subagents].{key} must be a boolean, got {}",
            other.type_str()
        ))),
    }
}

fn parse_definition(name: &str, mut table: toml::Table) -> Result<SubagentDefinition, String> {
    let description = take_field::<String>(name, &mut table, "description")?;
    let instructions = take_field::<String>(name, &mut table, "instructions")?;
    let model = take_field::<String>(name, &mut table, "model")?;
    let allow_project_model = take_field::<bool>(name, &mut table, "allow_project_model")?;
    let tools = take_field::<Vec<String>>(name, &mut table, "tools")?;
    let skills = take_field::<Vec<String>>(name, &mut table, "skills")?;
    let read_only = take_field::<bool>(name, &mut table, "read_only")?;
    let sandbox = take_field::<SubagentSandbox>(name, &mut table, "sandbox")?;
    Ok(SubagentDefinition {
        description,
        instructions,
        model,
        allow_project_model,
        tools,
        skills,
        read_only,
        sandbox,
        extra: table,
    })
}

fn take_field<T>(definition: &str, table: &mut toml::Table, key: &str) -> Result<Option<T>, String>
where
    T: DeserializeOwned,
{
    let Some(value) = table.remove(key) else {
        return Ok(None);
    };
    value
        .try_into::<T>()
        .map(Some)
        .map_err(|error| format!("[subagents.{definition}].{key}: {error}"))
}

/// Raw one named `[subagents.<name>]` definition.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SubagentDefinition {
    /// Human and model-facing summary of the definition's purpose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Text appended to the built-in subagent preamble.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Global `[[models]]` entry name; absent inherits the parent model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Global-only authorization for a trusted project model override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_project_model: Option<bool>,
    /// Parent-effective tool allowlist; only narrows the parent set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Parent-effective skill allowlist; only narrows the parent set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Restrict the child sandbox policy to read-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Narrowing sandbox policy requested for the child.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SubagentSandbox>,
    /// Unknown keys retained so widening keys can be rejected and the
    /// round-trip settings diff can warn about the rest.
    #[serde(skip)]
    pub extra: toml::Table,
}

/// Sandbox policy spelling accepted in a subagent definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubagentSandbox {
    /// Read-only workspace and toolchain access.
    ReadOnly,
    /// Workspace-write access without interactive capabilities.
    WorkspaceWrite,
    /// Workspace-write plus macOS application interaction capabilities.
    WorkspaceWriteInteractive,
    /// No Cake filesystem sandbox; never widens a stricter parent policy.
    DangerFullAccess,
}

impl SubagentSandbox {
    /// The stable CLI spelling of this policy.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::WorkspaceWriteInteractive => "workspace-write-interactive",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::WorkspaceWrite => 1,
            Self::WorkspaceWriteInteractive => 2,
            Self::DangerFullAccess => 3,
        }
    }

    const fn stricter(self, other: Self) -> Self {
        if self.rank() <= other.rank() {
            self
        } else {
            other
        }
    }

    const fn is_wider_than(self, other: Self) -> bool {
        self.rank() > other.rank()
    }
}

/// Resolved `[subagents]` settings after merge and validation.
#[derive(Debug, Clone, Default)]
pub struct ResolvedSubagentsSettings {
    /// Whether subagent delegation is enabled.
    pub enabled: bool,
    /// Whether delegation must name a configured definition.
    pub named_only: bool,
    /// Named definitions in sorted name order.
    pub definitions: BTreeMap<String, ResolvedSubagentDefinition>,
}

/// One valid, narrowed subagent definition.
#[derive(Debug, Clone)]
pub struct ResolvedSubagentDefinition {
    /// Model-facing summary, when configured.
    pub description: Option<String>,
    /// Appended preamble text, when configured.
    pub instructions: Option<String>,
    /// Explicit `[[models]]` name; `None` inherits the resolved parent model.
    pub model: Option<String>,
    /// Tool allowlist; `None` inherits the parent effective set.
    pub tools: Option<Vec<String>>,
    /// Skill allowlist; `None` inherits the parent effective set.
    pub skills: Option<Vec<String>>,
    /// Narrowing sandbox cap; `None` inherits the parent policy.
    pub sandbox: Option<SubagentSandbox>,
    /// Compaction strategy override for fallback cases; `None` inherits.
    pub compaction_strategy: Option<CompactionStrategy>,
}

/// How a delegation request resolves to a configured target.
#[derive(Debug, Clone, Copy)]
pub enum SubagentSelection<'a> {
    /// No named definition: inherit the parent's resolved configuration.
    Unnamed,
    /// A named definition selected by the agent argument.
    Named {
        /// Configured definition name.
        name: &'a str,
        /// The selected definition.
        definition: &'a ResolvedSubagentDefinition,
    },
}

/// Why a delegation request cannot be served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubagentSelectionError {
    #[error("Subagents are disabled; set [subagents].enabled = true in settings.toml.")]
    Disabled,
    #[error("[subagents].named_only = true requires selecting a named agent{available}.")]
    NameRequired {
        /// Configured definitions the caller can choose, formatted for a model.
        available: String,
    },
    #[error("Unknown subagent definition '{name}'{available}.")]
    UnknownDefinition {
        /// The requested definition name.
        name: String,
        /// Configured definitions the caller can choose, formatted for a model.
        available: String,
    },
}

impl ResolvedSubagentsSettings {
    /// Resolve a named or unnamed target and enforce `named_only`.
    ///
    /// # Errors
    ///
    /// Returns an error when subagents are disabled, when `named_only` rejects
    /// an unnamed request, or when a named request does not match a definition.
    #[must_use = "selection errors must be reported to the caller"]
    pub fn select(
        &self,
        name: Option<&str>,
    ) -> Result<SubagentSelection<'_>, SubagentSelectionError> {
        if !self.enabled {
            return Err(SubagentSelectionError::Disabled);
        }
        if let Some(name) = name {
            return self
                .definitions
                .get_key_value(name)
                .map(|(configured_name, definition)| SubagentSelection::Named {
                    name: configured_name.as_str(),
                    definition,
                })
                .ok_or_else(|| SubagentSelectionError::UnknownDefinition {
                    name: name.to_string(),
                    available: self.available_definitions(),
                });
        }
        if self.named_only {
            return Err(SubagentSelectionError::NameRequired {
                available: self.available_definitions(),
            });
        }
        Ok(SubagentSelection::Unnamed)
    }

    fn available_definitions(&self) -> String {
        if self.definitions.is_empty() {
            " (no named definitions are configured)".to_string()
        } else {
            let names: Vec<&str> = self.definitions.keys().map(String::as_str).collect();
            format!(" (available: {})", names.join(", "))
        }
    }
}

/// Mutable merge state for `[subagents]` across global and project sources.
#[derive(Debug, Default)]
pub struct SubagentsAccumulator {
    enabled: Option<bool>,
    global_enabled: Option<bool>,
    named_only: bool,
    global_named_only: bool,
    definitions: BTreeMap<String, DefinitionAccumulator>,
}

#[derive(Debug, Default)]
struct DefinitionAccumulator {
    description: Option<String>,
    instructions: Option<String>,
    model: Option<String>,
    allow_project_model: bool,
    tools: Option<Vec<String>>,
    skills: Option<Vec<String>>,
    sandbox: Option<SubagentSandbox>,
}

impl SubagentsAccumulator {
    /// Merge one settings source's `[subagents]` table.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid or duplicated definition, a forbidden
    /// widening key, an unauthorized project model override, or a project value
    /// that attempts to relax a global restriction.
    pub fn merge(
        &mut self,
        settings: Option<&SubagentsSettings>,
        origin: SettingsOrigin,
        source_path: &Path,
    ) -> Result<(), SubagentsError> {
        let Some(settings) = settings else {
            return Ok(());
        };
        self.merge_policy(settings, origin, source_path)?;
        for (name, definition) in &settings.definitions {
            self.merge_definition(name, definition, origin, source_path)?;
        }
        Ok(())
    }

    fn merge_policy(
        &mut self,
        settings: &SubagentsSettings,
        origin: SettingsOrigin,
        source_path: &Path,
    ) -> Result<(), SubagentsError> {
        match origin {
            SettingsOrigin::Global => {
                self.merge_global_policy(settings);
                Ok(())
            },
            SettingsOrigin::Project => self.merge_project_policy(settings, source_path),
        }
    }

    const fn merge_global_policy(&mut self, settings: &SubagentsSettings) {
        if settings.enabled.is_some() {
            self.enabled = settings.enabled;
            self.global_enabled = settings.enabled;
        }
        if let Some(named_only) = settings.named_only {
            self.named_only = named_only;
            self.global_named_only = named_only;
        }
    }

    fn merge_project_policy(
        &mut self,
        settings: &SubagentsSettings,
        source_path: &Path,
    ) -> Result<(), SubagentsError> {
        if settings.enabled == Some(true) && self.global_enabled == Some(false) {
            return Err(SubagentsError::ProjectEnabledAfterGlobalDisable {
                path: source_path.to_path_buf(),
            });
        }
        if settings.enabled.is_some() {
            self.enabled = settings.enabled;
        }
        let Some(named_only) = settings.named_only else {
            return Ok(());
        };
        if !named_only && self.global_named_only {
            return Err(SubagentsError::ProjectRestrictionRelaxed {
                path: source_path.to_path_buf(),
                key: "[subagents].named_only".to_string(),
            });
        }
        self.named_only = named_only;
        Ok(())
    }

    fn merge_definition(
        &mut self,
        name: &str,
        definition: &SubagentDefinition,
        origin: SettingsOrigin,
        source_path: &Path,
    ) -> Result<(), SubagentsError> {
        validate_definition_name(name, source_path)?;
        reject_forbidden_keys(name, definition, source_path)?;
        let entry = self.definitions.entry(name.to_string()).or_default();
        match origin {
            SettingsOrigin::Global => merge_global_definition(entry, definition, name, source_path),
            SettingsOrigin::Project => {
                merge_project_definition(entry, definition, name, source_path)
            },
        }
    }

    /// Resolve models, compaction compatibility, and narrowing caps.
    ///
    /// # Errors
    ///
    /// Returns an error when a definition names an unknown model or when its
    /// explicit model is incompatible with the resolved compaction policy.
    pub fn resolve(
        self,
        loaded: &LoadedSettings,
    ) -> Result<ResolvedSubagentsSettings, SubagentsError> {
        let mut definitions = BTreeMap::new();
        for (name, definition) in self.definitions {
            let resolved = definition.resolve(&name, loaded)?;
            definitions.insert(name, resolved);
        }
        Ok(ResolvedSubagentsSettings {
            enabled: self.enabled.unwrap_or(false),
            named_only: self.named_only,
            definitions,
        })
    }
}

fn validate_definition_name(name: &str, source_path: &Path) -> Result<(), SubagentsError> {
    if POLICY_KEYS.contains(&name) {
        return Err(SubagentsError::ReservedName {
            name: name.to_string(),
            path: source_path.to_path_buf(),
        });
    }
    if name.is_empty() {
        return Err(SubagentsError::InvalidName {
            name: name.to_string(),
            reason: "name cannot be empty".to_string(),
            path: source_path.to_path_buf(),
        });
    }
    let valid = name.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
    });
    if !valid {
        return Err(SubagentsError::InvalidName {
            name: name.to_string(),
            reason: "must contain only lowercase letters, numbers, and hyphens".to_string(),
            path: source_path.to_path_buf(),
        });
    }
    Ok(())
}

fn reject_forbidden_keys(
    name: &str,
    definition: &SubagentDefinition,
    source_path: &Path,
) -> Result<(), SubagentsError> {
    for key in definition.extra.keys() {
        if let Some((_, kind)) = FORBIDDEN_DEFINITION_KEYS
            .iter()
            .find(|(forbidden, _)| forbidden == key)
        {
            return Err(SubagentsError::ForbiddenKey {
                path: source_path.to_path_buf(),
                definition: name.to_string(),
                key: key.clone(),
                kind,
            });
        }
    }
    Ok(())
}

fn merge_global_definition(
    entry: &mut DefinitionAccumulator,
    definition: &SubagentDefinition,
    name: &str,
    source_path: &Path,
) -> Result<(), SubagentsError> {
    if definition.description.is_some() {
        entry.description.clone_from(&definition.description);
    }
    append_instructions(&mut entry.instructions, definition.instructions.as_deref());
    if definition.model.is_some() {
        entry.model.clone_from(&definition.model);
    }
    entry.allow_project_model = definition.allow_project_model.unwrap_or(false);
    if let Some(tools) = &definition.tools {
        entry.tools = Some(normalize_names(tools));
    }
    if let Some(skills) = &definition.skills {
        entry.skills = Some(normalize_names(skills));
    }
    let requested = requested_sandbox(definition, name, source_path)?;
    entry.sandbox = match (entry.sandbox, requested) {
        (Some(existing), Some(requested)) => Some(existing.stricter(requested)),
        (Some(existing), None) => Some(existing),
        (None, requested) => requested,
    };
    Ok(())
}

fn merge_project_definition(
    entry: &mut DefinitionAccumulator,
    definition: &SubagentDefinition,
    name: &str,
    source_path: &Path,
) -> Result<(), SubagentsError> {
    if definition.allow_project_model.is_some() {
        return Err(SubagentsError::ProjectAuthorizationInProject {
            path: source_path.to_path_buf(),
            definition: name.to_string(),
        });
    }
    if let Some(model) = &definition.model {
        if !entry.allow_project_model {
            return Err(SubagentsError::ProjectModelUnauthorized {
                path: source_path.to_path_buf(),
                definition: name.to_string(),
                model: model.clone(),
            });
        }
        entry.model = Some(model.clone());
    }
    if definition.description.is_some() {
        entry.description.clone_from(&definition.description);
    }
    append_instructions(&mut entry.instructions, definition.instructions.as_deref());
    entry.tools = merge_project_allowlist(
        entry.tools.take(),
        definition.tools.as_deref(),
        "tools",
        name,
        source_path,
    )?;
    entry.skills = merge_project_allowlist(
        entry.skills.take(),
        definition.skills.as_deref(),
        "skills",
        name,
        source_path,
    )?;
    let requested = requested_sandbox(definition, name, source_path)?;
    merge_project_sandbox(entry, definition, requested, name, source_path)
}

fn merge_project_allowlist(
    current: Option<Vec<String>>,
    incoming: Option<&[String]>,
    field: &'static str,
    name: &str,
    source_path: &Path,
) -> Result<Option<Vec<String>>, SubagentsError> {
    let Some(incoming) = incoming else {
        return Ok(current);
    };
    if let Some(existing) = &current {
        let added: Vec<String> = incoming
            .iter()
            .filter(|candidate| !existing.iter().any(|name| name == *candidate))
            .cloned()
            .collect();
        if !added.is_empty() {
            return Err(SubagentsError::ProjectAllowlistWidened {
                path: source_path.to_path_buf(),
                definition: name.to_string(),
                field,
                added,
            });
        }
    }
    Ok(Some(normalize_names(incoming)))
}

fn merge_project_sandbox(
    entry: &mut DefinitionAccumulator,
    definition: &SubagentDefinition,
    requested: Option<SubagentSandbox>,
    name: &str,
    source_path: &Path,
) -> Result<(), SubagentsError> {
    let Some(existing) = entry.sandbox else {
        if let Some(requested) = requested {
            entry.sandbox = Some(requested);
        }
        return Ok(());
    };
    if definition.read_only == Some(false)
        && definition.sandbox.is_none()
        && existing == SubagentSandbox::ReadOnly
    {
        return Err(SubagentsError::ProjectRestrictionRelaxed {
            path: source_path.to_path_buf(),
            key: format!("[subagents.{name}].read_only"),
        });
    }
    if let Some(requested) = requested {
        if requested.is_wider_than(existing) {
            return Err(SubagentsError::ProjectSandboxWidened {
                path: source_path.to_path_buf(),
                definition: name.to_string(),
                existing: existing.label(),
                requested: requested.label(),
            });
        }
        entry.sandbox = Some(existing.stricter(requested));
    }
    Ok(())
}

fn requested_sandbox(
    definition: &SubagentDefinition,
    name: &str,
    source_path: &Path,
) -> Result<Option<SubagentSandbox>, SubagentsError> {
    let read_only = definition.read_only;
    let sandbox = definition.sandbox;
    let conflict = match (read_only, sandbox) {
        (Some(true), Some(value)) => value != SubagentSandbox::ReadOnly,
        (Some(false), Some(value)) => value == SubagentSandbox::ReadOnly,
        _ => false,
    };
    if conflict {
        return Err(SubagentsError::SandboxConflict {
            path: source_path.to_path_buf(),
            definition: name.to_string(),
            read_only: read_only.unwrap_or(false),
            sandbox: sandbox.map_or("read-only", SubagentSandbox::label),
        });
    }
    Ok(match (read_only, sandbox) {
        (Some(true), _) => Some(SubagentSandbox::ReadOnly),
        (_, Some(value)) => Some(value),
        (Some(false) | None, None) => None,
    })
}

fn append_instructions(target: &mut Option<String>, incoming: Option<&str>) {
    let Some(incoming) = incoming else {
        return;
    };
    match target {
        None => *target = Some(incoming.to_string()),
        Some(existing) if existing.is_empty() => *target = Some(incoming.to_string()),
        Some(_) if incoming.is_empty() => {},
        Some(existing) => {
            existing.push_str("\n\n");
            existing.push_str(incoming);
        },
    }
}

fn normalize_names(names: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    names
        .iter()
        .filter(|name| seen.insert((*name).clone()))
        .cloned()
        .collect()
}

impl DefinitionAccumulator {
    fn resolve(
        self,
        name: &str,
        loaded: &LoadedSettings,
    ) -> Result<ResolvedSubagentDefinition, SubagentsError> {
        let compaction_strategy =
            match self.model.as_deref() {
                Some(model_name) => {
                    let model = loaded.models.get(model_name).ok_or_else(|| {
                        SubagentsError::ModelNotFound {
                            definition: name.to_string(),
                            model: model_name.to_string(),
                            available: available_models(loaded),
                        }
                    })?;
                    validate_definition_compaction(loaded, name, model_name, model)?
                },
                None => None,
            };
        Ok(ResolvedSubagentDefinition {
            description: self.description,
            instructions: self.instructions,
            model: self.model,
            tools: self.tools,
            skills: self.skills,
            sandbox: self.sandbox,
            compaction_strategy,
        })
    }
}

fn available_models(loaded: &LoadedSettings) -> String {
    let mut names: Vec<&str> = loaded.models.keys().map(String::as_str).collect();
    names.sort_unstable();
    if names.is_empty() {
        "no [[models]] entries are configured".to_string()
    } else {
        format!("configured models: {}", names.join(", "))
    }
}

fn validate_definition_compaction(
    loaded: &LoadedSettings,
    definition: &str,
    model_name: &str,
    model: &crate::config::settings::ModelDefinition,
) -> Result<Option<CompactionStrategy>, SubagentsError> {
    if !loaded.compaction.enabled {
        return Ok(None);
    }
    let window = model.context_window;
    loaded
        .compaction
        .validate(window)
        .map_err(|error| SubagentsError::CompactionIncompatible {
            definition: definition.to_string(),
            model: model_name.to_string(),
            reason: error.to_string(),
        })?;
    if !(loaded.compaction_enabled_explicit || window.is_some()) {
        return Ok(None);
    }
    if window.is_none() {
        return Err(SubagentsError::CompactionNeedsWindow {
            definition: definition.to_string(),
            model: model_name.to_string(),
        });
    }
    let selection = loaded.resolve_compaction_summarizer_selection();
    validate_summary_model(definition, model_name, model, selection.as_ref())?;
    resolve_definition_strategy(loaded, definition, model_name, selection.as_ref())
}

fn validate_summary_model(
    definition: &str,
    model_name: &str,
    model: &crate::config::settings::ModelDefinition,
    selection: Option<&CompactionSummarizerSelection>,
) -> Result<(), SubagentsError> {
    let uses_model_for_summary = match selection {
        None | Some(CompactionSummarizerSelection::ReasoningEffort(_)) => true,
        Some(CompactionSummarizerSelection::Model { .. }) => false,
    };
    if !uses_model_for_summary {
        return Ok(());
    }
    validate_summary_generation_limits(model.max_output_tokens, model.reasoning_max_tokens)
        .map_err(|error| SubagentsError::CompactionSummaryBackend {
            definition: definition.to_string(),
            model: model_name.to_string(),
            reason: error.to_string(),
        })?;
    Ok(())
}

fn resolve_definition_strategy(
    loaded: &LoadedSettings,
    definition: &str,
    model_name: &str,
    selection: Option<&CompactionSummarizerSelection>,
) -> Result<Option<CompactionStrategy>, SubagentsError> {
    let incompatibility = selection.map(|_| SEPARATE_SUMMARIZER_CONTINUATION_REASON);
    match loaded.compaction.strategy.resolve_static(incompatibility) {
        StaticStrategyResolution::Unsupported(reason) => {
            Err(SubagentsError::CompactionStrategyUnsupported {
                definition: definition.to_string(),
                model: model_name.to_string(),
                reason: reason.to_string(),
            })
        },
        StaticStrategyResolution::Transcript { fallback: true } => {
            Ok(Some(CompactionStrategy::Transcript))
        },
        StaticStrategyResolution::Transcript { fallback: false }
        | StaticStrategyResolution::Continuation { .. } => Ok(None),
    }
}

/// Semantic `[subagents]` configuration errors.
#[derive(Debug, thiserror::Error)]
pub enum SubagentsError {
    /// A definition name is not lowercase letters, digits, and hyphens.
    #[error(
        "Invalid subagent definition name '{name}' in {path}: {reason}. Use lowercase letters, numbers, and hyphens."
    )]
    InvalidName {
        /// The rejected name.
        name: String,
        /// Why it was rejected.
        reason: String,
        /// Settings file that declared it.
        path: PathBuf,
    },

    /// A definition reused a reserved `[subagents]` policy key name.
    #[error(
        "[subagents.{name}] in {path} uses a reserved [subagents] policy key as a definition name. Choose a different definition name."
    )]
    ReservedName {
        /// The reserved name.
        name: String,
        /// Settings file that declared it.
        path: PathBuf,
    },

    /// A definition used an unsupported widening or prompt-replacement key.
    #[error(
        "[subagents.{definition}].{key} in {path} is not allowed: subagent definitions cannot add {kind} or replace the system prompt. Remove {key}."
    )]
    ForbiddenKey {
        /// Settings file that declared the key.
        path: PathBuf,
        /// Definition containing the key.
        definition: String,
        /// The forbidden key name.
        key: String,
        /// The kind of authority the key would add.
        kind: &'static str,
    },

    /// A project set `allow_project_model`, which is user-only authorization.
    #[error(
        "Project settings {path} set [subagents.{definition}].allow_project_model, but that user authorization is global-only. Move allow_project_model to [subagents.{definition}] in global settings, or remove it from the project."
    )]
    ProjectAuthorizationInProject {
        /// Project settings path.
        path: PathBuf,
        /// Definition containing the key.
        definition: String,
    },

    /// A project selected a definition model without user authorization.
    #[error(
        "Project settings {path} set [subagents.{definition}].model = '{model}', but global [subagents.{definition}] does not authorize a project model override. Add allow_project_model = true to the global definition to authorize this delegation target, or remove the project model override."
    )]
    ProjectModelUnauthorized {
        /// Project settings path.
        path: PathBuf,
        /// Definition being overridden.
        definition: String,
        /// Project-selected model name.
        model: String,
    },

    /// A definition named a model that is not configured globally.
    #[error(
        "[subagents.{definition}].model = '{model}' is not defined in [[models]]. Define a [[models]] entry with name = '{model}' in <config>/cake/settings.toml or choose another model ({available})."
    )]
    ModelNotFound {
        /// Definition selecting the model.
        definition: String,
        /// Requested model name.
        model: String,
        /// Models that are configured.
        available: String,
    },

    /// A project allowlist added names beyond the global definition's list.
    #[error(
        "Project settings {path} widen [subagents.{definition}].{field} with [{}], but a project definition may only narrow the global allowlist.",
        added.join(", ")
    )]
    ProjectAllowlistWidened {
        /// Project settings path.
        path: PathBuf,
        /// Definition being overridden.
        definition: String,
        /// `tools` or `skills`.
        field: &'static str,
        /// Names not present in the global allowlist.
        added: Vec<String>,
    },

    /// A project sandbox policy is wider than the global definition's cap.
    #[error(
        "Project settings {path} set [subagents.{definition}].sandbox = \"{requested}\", which is wider than the global definition's \"{existing}\"; a project definition can only narrow the sandbox policy."
    )]
    ProjectSandboxWidened {
        /// Project settings path.
        path: PathBuf,
        /// Definition being overridden.
        definition: String,
        /// Global policy label.
        existing: &'static str,
        /// Project policy label.
        requested: &'static str,
    },

    /// A project attempted to relax a global restriction.
    #[error(
        "Project settings {path} set {key} = false, but global settings keep the stricter restriction; a project cannot relax user restrictions."
    )]
    ProjectRestrictionRelaxed {
        /// Project settings path.
        path: PathBuf,
        /// The setting that attempted relaxation.
        key: String,
    },

    /// A project attempted to enable subagents after a global disable.
    #[error(
        "[subagents].enabled = true in project settings {path} cannot override global [subagents].enabled = false. Remove the project override or enable subagents in global settings."
    )]
    ProjectEnabledAfterGlobalDisable {
        /// Project settings path.
        path: PathBuf,
    },

    /// `read_only` and `sandbox` contradict each other.
    #[error(
        "[subagents.{definition}] in {path} sets read_only = {read_only} and sandbox = \"{sandbox}\", which conflict. Use read_only = true or sandbox = \"read-only\", or read_only = false with a writable sandbox policy."
    )]
    SandboxConflict {
        /// Settings file containing the definition.
        path: PathBuf,
        /// Definition containing both keys.
        definition: String,
        /// The configured `read_only` value.
        read_only: bool,
        /// The configured `sandbox` label.
        sandbox: &'static str,
    },

    /// The compaction policy is invalid for the definition's context window.
    #[error(
        "[subagents.{definition}] selects model '{model}', but the [compaction] policy is invalid for that model: {reason}. Adjust the [compaction] thresholds or the model's context_window, use a different model, or set [compaction] enabled = false."
    )]
    CompactionIncompatible {
        /// Definition selecting the model.
        definition: String,
        /// Selected model name.
        model: String,
        /// Validation failure from compaction policy resolution.
        reason: String,
    },

    /// Automatic compaction is enabled for a model without a context window.
    #[error(
        "[subagents.{definition}] selects model '{model}' with no context_window, but automatic compaction is enabled. Add context_window to the [[models]] entry named '{model}' or set [compaction] enabled = false."
    )]
    CompactionNeedsWindow {
        /// Definition selecting the model.
        definition: String,
        /// Selected model name.
        model: String,
    },

    /// The definition's model cannot serve bounded compaction summaries.
    #[error(
        "[subagents.{definition}] selects model '{model}', which cannot serve compaction summaries: {reason}. Adjust the model's max_output_tokens or reasoning_max_tokens, configure a different [compaction] summarizer, or set [compaction] enabled = false."
    )]
    CompactionSummaryBackend {
        /// Definition selecting the model.
        definition: String,
        /// Selected model name.
        model: String,
        /// Summary backend validation failure.
        reason: String,
    },

    /// The configured compaction strategy cannot apply to the definition model.
    #[error(
        "[subagents.{definition}] selects model '{model}', but it cannot inherit the configured [compaction] strategy: {reason}. Set [compaction] strategy = \"auto\" or \"transcript\", or remove the conflicting summarizer settings."
    )]
    CompactionStrategyUnsupported {
        /// Definition selecting the model.
        definition: String,
        /// Selected model name.
        model: String,
        /// Static strategy incompatibility reason.
        reason: String,
    },
}
