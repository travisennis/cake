//! Skill discovery, parsing, and catalog management for cake.
//!
//! Skills provide specialized instructions for specific tasks. They are discovered
//! from `.agents/skills/` directories at both project and user levels, plus
//! optional configured skill directories.
//!
//! Each skill is defined by a `SKILL.md` file with YAML frontmatter containing
//! metadata (name, description) and markdown body content.

use std::collections::HashSet;
use std::io::BufRead;
use std::path::{Path, PathBuf};

/// A discovered skill with parsed metadata.
///
/// Skills are loaded from `SKILL.md` files found in skill root subdirectories.
/// The body content is lazy-loaded at activation time to minimize memory usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Skill name (from YAML frontmatter)
    pub name: String,
    /// Skill description (from YAML frontmatter)
    pub description: String,
    /// Absolute path to the SKILL.md file
    pub location: PathBuf,
    /// Parent directory of SKILL.md (base for resolving relative paths)
    pub base_directory: PathBuf,
    /// Scope indicating whether this is a project-level or user-level skill
    pub scope: SkillScope,
}

/// Scope of a skill indicating its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    /// Skill discovered from the project's `.agents/skills/` directory
    Project,
    /// Skill discovered from a directory configured in settings.toml
    Configured,
    /// Skill discovered from the user's `~/.agents/skills/` directory
    User,
}

impl SkillScope {
    /// Stable label used by diagnostic and inventory output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Configured => "configured",
            Self::User => "user",
        }
    }
}

/// Diagnostic level for skill parsing/loading issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticLevel {
    /// Non-fatal issue (e.g., name mismatch)
    Warning,
    /// Fatal issue that prevents the skill from being loaded
    Error,
}

impl DiagnosticLevel {
    /// Stable label used by diagnostic output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// A diagnostic message about a skill.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkillDiagnostic {
    /// Severity level
    pub level: DiagnosticLevel,
    /// Human-readable message
    pub message: String,
    /// Path to the file that caused the diagnostic
    pub file: PathBuf,
}

/// Collection of discovered skills with diagnostics.
#[derive(Debug, Clone)]
pub struct SkillCatalog {
    /// Discovered skills (filtered by configuration)
    pub skills: Vec<Skill>,
    /// Diagnostics from discovery/parsing
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Parsed YAML frontmatter from a SKILL.md file.
#[derive(Debug, serde::Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

impl Skill {
    /// Parse a SKILL.md file and extract metadata.
    ///
    /// Reads the file, extracts YAML frontmatter between `---` delimiters,
    /// and validates required fields.
    ///
    /// # Errors
    ///
    /// Returns a diagnostic if the file cannot be read, has invalid frontmatter,
    /// or is missing required fields.
    pub fn parse(path: &Path, scope: SkillScope) -> Result<Self, SkillDiagnostic> {
        let (yaml_text, frontmatter_line) = Self::read_frontmatter(path)?;
        let (name, description) = Self::parse_frontmatter_yaml(&yaml_text, frontmatter_line, path)?;

        let base_directory = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);

        Ok(Self {
            name,
            description,
            location: path.to_path_buf(),
            base_directory,
            scope,
        })
    }

    /// Read the YAML frontmatter from a skill file and the 1-based line where it starts.
    fn read_frontmatter(path: &Path) -> Result<(String, u64), SkillDiagnostic> {
        let file = std::fs::File::open(path).map_err(|e| SkillDiagnostic {
            level: DiagnosticLevel::Error,
            message: format!("Failed to read SKILL.md: {e}"),
            file: path.to_path_buf(),
        })?;
        let reader = std::io::BufReader::new(file);
        let mut yaml_text = String::new();
        let mut saw_open = false;
        let mut frontmatter_line = 0;

        for (index, line_result) in reader.lines().enumerate() {
            let file_line = index as u64 + 1;
            let line = line_result.map_err(|e| SkillDiagnostic {
                level: DiagnosticLevel::Error,
                message: format!("Failed to read SKILL.md: {e}"),
                file: path.to_path_buf(),
            })?;
            let trimmed = line.trim();

            if !saw_open {
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "---" {
                    saw_open = true;
                    frontmatter_line = file_line + 1;
                    continue;
                }
                return Err(SkillDiagnostic {
                    level: DiagnosticLevel::Error,
                    message: "SKILL.md missing YAML frontmatter (expected '---' at start)"
                        .to_string(),
                    file: path.to_path_buf(),
                });
            }

            if line.trim_end() == "---" {
                if yaml_text.ends_with('\n') {
                    yaml_text.pop();
                }
                return Ok((yaml_text, frontmatter_line));
            }
            yaml_text.push_str(&line);
            yaml_text.push('\n');
        }

        if !saw_open {
            return Err(SkillDiagnostic {
                level: DiagnosticLevel::Error,
                message: "SKILL.md missing YAML frontmatter (expected '---' at start)".to_string(),
                file: path.to_path_buf(),
            });
        }

        Err(SkillDiagnostic {
            level: DiagnosticLevel::Error,
            message: "SKILL.md frontmatter not closed (expected closing '---')".to_string(),
            file: path.to_path_buf(),
        })
    }

    /// Parse YAML frontmatter from a skill file.
    ///
    /// `frontmatter_line` is the 1-based line in `SKILL.md` where `yaml_text`
    /// begins, used to report parse failures against the file rather than the
    /// extracted fragment.
    fn parse_frontmatter_yaml(
        yaml_text: &str,
        frontmatter_line: u64,
        path: &Path,
    ) -> Result<(String, String), SkillDiagnostic> {
        let frontmatter: SkillFrontmatter =
            serde_saphyr::from_str(yaml_text).map_err(|error| SkillDiagnostic {
                level: DiagnosticLevel::Error,
                message: format!(
                    "SKILL.md frontmatter is not valid YAML: {}. Quote values that contain ': '.",
                    error.render_with_options(serde_saphyr::render_options! {
                        snippets: serde_saphyr::SnippetMode::Off,
                        line_offset: frontmatter_line.saturating_sub(1),
                    })
                ),
                file: path.to_path_buf(),
            })?;

        let name = frontmatter
            .name
            .map(|name| name.trim_end().to_string())
            .ok_or_else(|| SkillDiagnostic {
                level: DiagnosticLevel::Error,
                message: "SKILL.md missing required field 'name' in frontmatter".to_string(),
                file: path.to_path_buf(),
            })?;

        let description = frontmatter
            .description
            .map(|description| description.trim_end().to_string())
            .ok_or_else(|| SkillDiagnostic {
                level: DiagnosticLevel::Error,
                message: "SKILL.md missing required field 'description' in frontmatter".to_string(),
                file: path.to_path_buf(),
            })?;

        Ok((name, description))
    }
}

/// Compiled default for the rendered skill catalog, in Unicode scalar
/// characters.
pub const DEFAULT_SKILL_CATALOG_CHARACTERS: usize = 8_000;
/// Compiled default for each routing description, in Unicode scalar characters.
pub const DEFAULT_SKILL_DESCRIPTION_CHARACTERS: usize = 400;
/// The share of a known context window reserved for the skill catalog.
const SKILL_CATALOG_CONTEXT_PERCENT: u64 = 2;
/// Character estimate used to translate context-window tokens into characters.
const CHARACTERS_PER_TOKEN: u64 = 4;
/// Keep a context-relative catalog large enough for a useful handful of skills.
const MIN_CONTEXT_SKILL_CATALOG_CHARACTERS: usize = 1_000;
/// Keep a malformed or enormous context window from producing an absurd budget.
const MAX_CONTEXT_SKILL_CATALOG_CHARACTERS: usize = 64 * 1024 * 1024;
/// Bound the names repeated in an omission notice.
const MAX_OMITTED_SKILL_NAMES: usize = 8;

/// Resolved character budgets for the skill catalog.
///
/// The catalog budget applies to the complete rendered XML, including escaping,
/// locations, and any omission notice. The description budget applies to each
/// routing description before the catalog is assembled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillCatalogBudget {
    /// Maximum rendered catalog characters.
    pub catalog_characters: usize,
    /// Maximum characters of each routing description.
    pub description_characters: usize,
}

impl SkillCatalogBudget {
    /// Build an explicit budget.
    #[must_use]
    pub const fn new(catalog_characters: usize, description_characters: usize) -> Self {
        Self {
            catalog_characters,
            description_characters,
        }
    }

    /// The compiled fallback used when the model has no context window.
    #[must_use]
    pub const fn defaults() -> Self {
        Self::new(
            DEFAULT_SKILL_CATALOG_CHARACTERS,
            DEFAULT_SKILL_DESCRIPTION_CHARACTERS,
        )
    }

    /// Resolve a context-relative catalog budget.
    ///
    /// A known context window reserves roughly 2% of its tokens for the skill
    /// catalog, converted at four characters per token. The result is clamped
    /// so tiny windows still get a usable catalog and malformed windows cannot
    /// allocate an unbounded prompt. Unknown windows use the compiled fallback.
    /// The description budget stays fixed; descriptions are shortened before
    /// entries are omitted.
    #[must_use]
    pub fn from_context_window(context_window: Option<u32>) -> Self {
        let Some(window) = context_window else {
            return Self::defaults();
        };
        let characters = u64::from(window)
            .saturating_mul(CHARACTERS_PER_TOKEN)
            .saturating_mul(SKILL_CATALOG_CONTEXT_PERCENT)
            / 100;
        let catalog_characters = usize::try_from(characters).unwrap_or(usize::MAX).clamp(
            MIN_CONTEXT_SKILL_CATALOG_CHARACTERS,
            MAX_CONTEXT_SKILL_CATALOG_CHARACTERS,
        );
        Self::new(catalog_characters, DEFAULT_SKILL_DESCRIPTION_CHARACTERS)
    }

    /// Resolve explicit settings over the context-relative default.
    #[must_use]
    pub fn resolve(
        context_window: Option<u32>,
        catalog_characters: Option<usize>,
        description_characters: Option<usize>,
    ) -> Self {
        let mut budget = Self::from_context_window(context_window);
        if let Some(catalog_characters) = catalog_characters {
            budget.catalog_characters = catalog_characters;
        }
        if let Some(description_characters) = description_characters {
            budget.description_characters = description_characters;
        }
        budget
    }
}

/// A budgeted rendering of the skill catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCatalogRender {
    /// Rendered catalog XML, possibly with an omission notice.
    pub xml: String,
    /// Names omitted from the catalog, in discovery order.
    pub omitted_skills: Vec<String>,
    /// Number of retained descriptions that were shortened.
    pub shortened_descriptions: usize,
    /// Whether the rendered catalog still exceeds its resolved budget.
    pub over_budget: bool,
    /// The budget used for this rendering.
    pub budget: SkillCatalogBudget,
}

impl SkillCatalogRender {
    /// Measure the rendered catalog.
    #[must_use]
    pub fn metrics(&self) -> SkillCatalogMetrics {
        SkillCatalogMetrics::from_xml(&self.xml)
    }
}

/// Size metrics for the rendered skill catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillCatalogMetrics {
    /// UTF-8 bytes in the rendered catalog XML.
    pub bytes: usize,
    /// Unicode scalar characters in the rendered catalog XML.
    pub characters: usize,
    /// Advisory token estimate: `ceil(characters / 4)`.
    pub estimated_tokens: usize,
}

impl SkillCatalogMetrics {
    /// Measure already-rendered catalog XML.
    #[must_use]
    pub fn from_xml(xml: &str) -> Self {
        let characters = xml.chars().count();
        Self {
            bytes: xml.len(),
            characters,
            estimated_tokens: characters.div_ceil(4),
        }
    }

    /// Characters over an advisory budget, or zero when within it.
    #[must_use]
    pub const fn catalog_over_budget_by(self, budget: usize) -> usize {
        self.characters.saturating_sub(budget)
    }
}

impl SkillCatalog {
    /// Create an empty skill catalog.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            skills: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Filter catalog to only include specified skills.
    pub fn filter_to(&mut self, skill_names: &[String]) {
        self.skills.retain(|s| skill_names.contains(&s.name));
    }

    /// Create a disabled catalog (no skills).
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            skills: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Render the catalog within `budget`.
    ///
    /// Descriptions are shortened first. When the catalog still exceeds the
    /// budget and `allow_omissions` is true, entries at the end of discovery
    /// order are omitted and a bounded notice names them. A non-empty catalog
    /// always retains its first entry; if the budget cannot fit one entry, the
    /// render is marked over budget instead of being emptied. Omission is
    /// disabled when the run has no way to search the full catalog.
    pub fn to_prompt_xml_with_budget(
        &self,
        budget: SkillCatalogBudget,
        allow_omissions: bool,
    ) -> SkillCatalogRender {
        if self.skills.is_empty() {
            return SkillCatalogRender {
                xml: String::new(),
                omitted_skills: Vec::new(),
                shortened_descriptions: 0,
                over_budget: false,
                budget,
            };
        }

        let descriptions: Vec<String> = self
            .skills
            .iter()
            .map(|skill| shorten_description(&skill.description, budget.description_characters))
            .collect();
        let entries: Vec<String> = self
            .skills
            .iter()
            .zip(descriptions.iter())
            .map(|(skill, description)| render_skill_entry(skill, description))
            .collect();
        let keep = if allow_omissions {
            select_kept_skills(&entries, &self.skills, budget.catalog_characters)
        } else {
            self.skills.len()
        };
        let omitted_skills: Vec<String> = self.skills[keep..]
            .iter()
            .map(|skill| skill.name.clone())
            .collect();
        let xml = render_skill_catalog(&entries[..keep], &omitted_skills);
        let over_budget = xml.chars().count() > budget.catalog_characters;
        let shortened_descriptions = self.skills[..keep]
            .iter()
            .zip(descriptions[..keep].iter())
            .filter(|(skill, description)| skill.description.as_str() != description.as_str())
            .count();
        SkillCatalogRender {
            xml,
            omitted_skills,
            shortened_descriptions,
            over_budget,
            budget,
        }
    }
}

const SKILL_CATALOG_WRAPPER_CHARS: usize =
    "<available_skills>\n".len() + "</available_skills>".len();

/// Pick the largest retained prefix that fits the rendered character budget.
fn select_kept_skills(entries: &[String], skills: &[Skill], catalog_characters: usize) -> usize {
    let mut prefix_chars = Vec::with_capacity(entries.len() + 1);
    let mut total = 0_usize;
    prefix_chars.push(total);
    for entry in entries {
        total = total.saturating_add(entry.chars().count());
        prefix_chars.push(total);
    }
    let escaped_name_chars: Vec<usize> = skills
        .iter()
        .map(|skill| xml_escape(&skill.name).chars().count())
        .collect();
    let mut keep = skills.len();
    while keep > 1 {
        let characters = SKILL_CATALOG_WRAPPER_CHARS
            .saturating_add(prefix_chars[keep])
            .saturating_add(omitted_notice_chars(&escaped_name_chars, keep));
        if characters <= catalog_characters {
            break;
        }
        keep -= 1;
    }
    keep
}

fn omitted_notice_chars(escaped_name_chars: &[usize], keep: usize) -> usize {
    let omitted = escaped_name_chars.len().saturating_sub(keep);
    if omitted == 0 {
        return 0;
    }
    let listed = omitted.min(MAX_OMITTED_SKILL_NAMES);
    let mut characters = "  <omitted_skills count=\"\">\n"
        .len()
        .saturating_add(decimal_digits(omitted))
        .saturating_add(listed.saturating_mul("    <skill>".len() + "</skill>\n".len()))
        .saturating_add(
            escaped_name_chars[keep..keep + listed]
                .iter()
                .fold(0_usize, |sum, chars| sum.saturating_add(*chars)),
        )
        .saturating_add("  </omitted_skills>\n".len());
    if omitted > MAX_OMITTED_SKILL_NAMES {
        characters = characters
            .saturating_add("    <more count=\"\"/>\n".len())
            .saturating_add(decimal_digits(omitted - MAX_OMITTED_SKILL_NAMES));
    }
    characters
}

const fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// Render one skill entry exactly as it appears inside the catalog.
fn render_skill_entry(skill: &Skill, description: &str) -> String {
    use std::fmt::Write as _;

    let mut xml = String::new();
    xml.push_str("  <skill>\n");
    _ = writeln!(xml, "    <name>{}</name>", xml_escape(&skill.name));
    _ = writeln!(
        xml,
        "    <description>{}</description>",
        xml_escape(description)
    );
    _ = writeln!(
        xml,
        "    <location>{}</location>",
        xml_escape(&skill.location.to_string_lossy())
    );
    xml.push_str("  </skill>\n");
    xml
}

/// Render the catalog XML for a selected set of skills.
fn render_skill_catalog(entries: &[String], omitted_skills: &[String]) -> String {
    use std::fmt::Write as _;

    let mut xml = String::from("<available_skills>\n");
    for entry in entries {
        xml.push_str(entry);
    }
    if !omitted_skills.is_empty() {
        _ = writeln!(xml, "  <omitted_skills count=\"{}\">", omitted_skills.len());
        for name in omitted_skills.iter().take(MAX_OMITTED_SKILL_NAMES) {
            _ = writeln!(xml, "    <skill>{}</skill>", xml_escape(name));
        }
        if omitted_skills.len() > MAX_OMITTED_SKILL_NAMES {
            _ = writeln!(
                xml,
                "    <more count=\"{}\"/>",
                omitted_skills.len() - MAX_OMITTED_SKILL_NAMES
            );
        }
        xml.push_str("  </omitted_skills>\n");
    }
    xml.push_str("</available_skills>");
    xml
}

/// Shorten a routing description at a word boundary, preserving the budget.
fn shorten_description(description: &str, max_characters: usize) -> String {
    if description.chars().count() <= max_characters {
        return description.to_string();
    }
    if max_characters == 0 {
        return String::new();
    }

    let mut shortened: String = description.chars().take(max_characters - 1).collect();
    if let Some(index) = shortened.rfind(char::is_whitespace) {
        let word_boundary = shortened.get(..index).unwrap_or_default().trim_end();
        if !word_boundary.is_empty() {
            shortened.truncate(word_boundary.len());
        }
    }
    shortened.push('…');
    shortened
}

/// Escape special XML characters in a string.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Directories to skip during skill discovery.
const EXCLUDED_DIRS: &[&str] = &[".git", "node_modules", "target"];

/// Maximum directory depth for skill discovery.
const MAX_DEPTH: usize = 4;

/// Maximum number of directories to scan.
const MAX_DIRS: usize = 2000;

/// Discover skills from the filesystem.
///
/// Scans project-level and user-level skill directories for SKILL.md files.
/// Project skills take precedence over user skills with the same name.
///
/// # Arguments
///
/// * `working_dir` - The current working directory (for finding project-level skills)
///
/// Returns a `SkillCatalog` with discovered skills and any diagnostics.
pub fn discover_skills(working_dir: &Path) -> SkillCatalog {
    discover_skills_with_paths(working_dir, &[])
}

/// The user-level skill root, `~/.agents/skills`.
///
/// Returns `None` when no home directory can be resolved. Both skill discovery
/// and the default writable sandbox grant use this function so they cannot
/// disagree about the path.
#[must_use]
pub fn user_skills_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".agents").join("skills"))
}

/// Discover skills from default locations plus configured skill roots.
///
/// Precedence is project skills, configured skills in path order, then user
/// skills. Lower-precedence skills with duplicate names are skipped.
pub fn discover_skills_with_paths(
    working_dir: &Path,
    configured_skill_dirs: &[PathBuf],
) -> SkillCatalog {
    let user_skills_dir = user_skills_dir();
    let mut catalog = SkillCatalog::empty();
    let mut scanned_dirs = 0;

    let project_skills_dir = working_dir.join(".agents").join("skills");
    let project_skill_names =
        discover_project_skills(&project_skills_dir, &mut catalog, &mut scanned_dirs);
    let configured_skill_names =
        discover_configured_skills(configured_skill_dirs, &mut catalog, &mut scanned_dirs);

    catalog.skills.retain(|s| {
        if s.scope == SkillScope::Configured && project_skill_names.contains(&s.name) {
            catalog.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: format!(
                    "Configured skill '{}' shadowed by project skill with same name",
                    s.name
                ),
                file: s.location.clone(),
            });
            false
        } else {
            true
        }
    });

    if let Some(user_dir) = user_skills_dir.as_deref() {
        discover_user_skills(
            user_dir,
            &mut catalog,
            &mut scanned_dirs,
            &project_skill_names,
            &configured_skill_names,
        );
    }

    catalog
}

/// Whether `dir` is a directory, `false` when it is missing or not a directory,
/// and an error message when it cannot be inspected.
fn inspect_skill_dir(dir: &Path) -> Result<bool, String> {
    match std::fs::metadata(dir) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn discover_project_skills(
    project_skills_dir: &Path,
    catalog: &mut SkillCatalog,
    scanned_dirs: &mut usize,
) -> HashSet<String> {
    let mut project_skill_names = HashSet::new();
    match inspect_skill_dir(project_skills_dir) {
        Ok(true) => scan_directory(
            project_skills_dir,
            SkillScope::Project,
            catalog,
            &mut project_skill_names,
            scanned_dirs,
            0,
        ),
        Ok(false) => {},
        Err(error) => push_skill_warning(
            catalog,
            format!("Failed to inspect skill directory: {error}"),
            project_skills_dir,
        ),
    }
    project_skill_names
}

fn discover_configured_skills(
    configured_skill_dirs: &[PathBuf],
    catalog: &mut SkillCatalog,
    scanned_dirs: &mut usize,
) -> HashSet<String> {
    let mut configured_skill_names = HashSet::new();
    for configured_dir in configured_skill_dirs {
        match inspect_skill_dir(configured_dir) {
            Ok(true) => {
                let before = configured_skill_names.len();
                scan_directory(
                    configured_dir,
                    SkillScope::Configured,
                    catalog,
                    &mut configured_skill_names,
                    scanned_dirs,
                    0,
                );
                if configured_skill_names.len() == before {
                    push_skill_warning(
                        catalog,
                        format!(
                            "Configured skills path '{}' resolved to zero skills (directory exists but contains no SKILL.md files)",
                            configured_dir.display()
                        ),
                        configured_dir,
                    );
                }
            },
            Ok(false) => push_skill_warning(
                catalog,
                "Configured skill directory does not exist or is not a directory".to_string(),
                configured_dir,
            ),
            Err(error) => push_skill_warning(
                catalog,
                format!("Configured skill directory could not be inspected: {error}"),
                configured_dir,
            ),
        }
    }
    configured_skill_names
}

fn discover_user_skills(
    user_dir: &Path,
    catalog: &mut SkillCatalog,
    scanned_dirs: &mut usize,
    project_skill_names: &HashSet<String>,
    configured_skill_names: &HashSet<String>,
) {
    match inspect_skill_dir(user_dir) {
        Ok(true) => {
            let mut user_skill_names = HashSet::new();
            scan_directory(
                user_dir,
                SkillScope::User,
                catalog,
                &mut user_skill_names,
                scanned_dirs,
                0,
            );

            catalog.skills.retain(|s| {
                if s.scope == SkillScope::User
                    && (project_skill_names.contains(&s.name)
                        || configured_skill_names.contains(&s.name))
                {
                    catalog.diagnostics.push(SkillDiagnostic {
                        level: DiagnosticLevel::Warning,
                        message: format!(
                            "User skill '{}' shadowed by higher-precedence skill",
                            s.name
                        ),
                        file: s.location.clone(),
                    });
                    false
                } else {
                    true
                }
            });
        },
        Ok(false) => {},
        Err(error) => push_skill_warning(
            catalog,
            format!("Failed to inspect skill directory: {error}"),
            user_dir,
        ),
    }
}

fn push_skill_warning(catalog: &mut SkillCatalog, message: String, file: &Path) {
    catalog.diagnostics.push(SkillDiagnostic {
        level: DiagnosticLevel::Warning,
        message,
        file: file.to_path_buf(),
    });
}

/// Parse a platform-separated skill path string and expand `~` to the home directory.
pub fn parse_skill_path_list(path_list: &str) -> Vec<PathBuf> {
    std::env::split_paths(path_list)
        .filter(|p| !p.as_os_str().is_empty())
        .map(crate::config::expand_home)
        .collect()
}

/// Recursively scan a directory for SKILL.md files.
fn scan_directory(
    dir: &Path,
    scope: SkillScope,
    catalog: &mut SkillCatalog,
    names_seen: &mut HashSet<String>,
    scanned_dirs: &mut usize,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    if *scanned_dirs >= MAX_DIRS {
        catalog.diagnostics.push(SkillDiagnostic {
            level: DiagnosticLevel::Warning,
            message: format!("Skill discovery stopped after scanning {MAX_DIRS} directories"),
            file: dir.to_path_buf(),
        });
        return;
    }
    *scanned_dirs += 1;

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            catalog.diagnostics.push(SkillDiagnostic {
                level: DiagnosticLevel::Warning,
                message: format!("Failed to read directory: {e}"),
                file: dir.to_path_buf(),
            });
            return;
        },
    };

    let mut candidate_paths = collect_candidate_paths(entries, dir, catalog);
    candidate_paths.sort();

    let parsed_skills = crate::concurrency::map_ordered(&candidate_paths, |path| {
        parse_skill_candidate(path, scope)
    });

    for (path, parsed_skill) in candidate_paths.into_iter().zip(parsed_skills) {
        if let Some(parsed_skill) = parsed_skill {
            apply_parsed_skill(catalog, names_seen, parsed_skill);
        }
        scan_directory(&path, scope, catalog, names_seen, scanned_dirs, depth + 1);
    }
}

fn collect_candidate_paths(
    entries: std::fs::ReadDir,
    dir: &Path,
    catalog: &mut SkillCatalog,
) -> Vec<PathBuf> {
    let mut candidate_paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                push_skill_warning(
                    catalog,
                    format!("Failed to read directory entry: {error}"),
                    dir,
                );
                continue;
            },
        };
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_directory = file_type.is_dir() || (file_type.is_symlink() && path.is_dir());
        if !is_directory {
            continue;
        }

        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if EXCLUDED_DIRS.contains(&name) {
            continue;
        }

        candidate_paths.push(path);
    }
    candidate_paths
}

fn parse_skill_candidate(path: &Path, scope: SkillScope) -> Option<Result<Skill, SkillDiagnostic>> {
    let skill_md = path.join("SKILL.md");
    if !skill_md.is_file() {
        return None;
    }
    Some(Skill::parse(&skill_md, scope))
}

fn apply_parsed_skill(
    catalog: &mut SkillCatalog,
    names_seen: &mut HashSet<String>,
    parsed_skill: Result<Skill, SkillDiagnostic>,
) {
    match parsed_skill {
        Ok(skill) => {
            if names_seen.contains(&skill.name) {
                catalog.diagnostics.push(SkillDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message: format!(
                        "Duplicate skill name '{}' within same scope, using first found",
                        skill.name
                    ),
                    file: skill.location,
                });
            } else {
                names_seen.insert(skill.name.clone());
                catalog.skills.push(skill);
            }
        },
        Err(diagnostic) => {
            catalog.diagnostics.push(diagnostic);
        },
    }
}

/// Resolved skill configuration from CLI and settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillConfig {
    /// Load all discovered skills
    All,
    /// Don't load any skills
    Disabled,
    /// Load only these named skills
    Only(Vec<String>),
}

impl SkillConfig {
    /// Apply this configuration to a skill catalog.
    ///
    /// Returns a new catalog with skills filtered according to the configuration.
    /// Adds diagnostics for any requested skill names that were not found.
    pub fn apply(&self, mut catalog: SkillCatalog) -> SkillCatalog {
        match *self {
            Self::All => catalog,
            Self::Disabled => SkillCatalog::disabled(),
            Self::Only(ref names) => {
                let resolved: std::collections::HashSet<&str> =
                    catalog.skills.iter().map(|s| s.name.as_str()).collect();
                for name in names {
                    if !resolved.contains(name.as_str()) {
                        catalog.diagnostics.push(SkillDiagnostic {
                            level: DiagnosticLevel::Warning,
                            message: format!(
                                "Requested skill '{name}' was not found among discovered skills"
                            ),
                            file: PathBuf::new(),
                        });
                    }
                }
                catalog.filter_to(names);
                catalog
            },
        }
    }
}
