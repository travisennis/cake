use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::{Context, anyhow};
use tracing::info;

use crate::config::git;

/// Adjectives for random worktree name generation.
const ADJECTIVES: &[&str] = &[
    "bright", "calm", "cool", "dark", "fast", "keen", "pure", "soft", "warm", "wild", "bold",
    "crisp", "fair", "glad", "kind", "neat", "rare", "safe", "tall", "vast",
];

/// Nouns for random worktree name generation.
const NOUNS: &[&str] = &[
    "arch", "beam", "core", "dart", "edge", "flux", "gate", "hive", "iris", "jade", "kite", "leaf",
    "mesa", "node", "opal", "pine", "quay", "reef", "sage", "tide",
];

/// Represents an active git worktree managed by cake.
#[derive(Debug, Clone)]
pub struct Worktree {
    /// The name of the worktree (user-provided or auto-generated).
    pub name: String,
    /// The filesystem path to the worktree directory.
    pub path: PathBuf,
}

/// Generate a random worktree name like "bright-core-a1b2".
pub fn generate_name() -> String {
    let uuid = uuid::Uuid::new_v4();
    let bytes = uuid.as_bytes();

    let adj = ADJECTIVES[bytes[0] as usize % ADJECTIVES.len()];
    let noun = NOUNS[bytes[1] as usize % NOUNS.len()];
    #[expect(
        clippy::string_slice,
        reason = "hex encoding always produces ASCII output"
    )]
    let suffix = &hex::encode(&bytes[2..4])[..4];

    format!("{adj}-{noun}-{suffix}")
}

/// Find the root of the current git repository.
fn find_repo_root(from: &Path) -> anyhow::Result<PathBuf> {
    let output = git::command(from)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Failed to run git rev-parse")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("Not a git repository: {stderr}"));
    }

    let root = String::from_utf8(output.stdout)
        .context("Invalid UTF-8 in git output")?
        .trim()
        .to_string();

    Ok(PathBuf::from(root))
}

/// Get the default remote branch (e.g., origin/main).
fn default_remote_branch(repo_root: &Path) -> anyhow::Result<String> {
    let output = git::command(repo_root)
        .args(["symbolic-ref", "refs/remotes/origin/HEAD"])
        .output()
        .context("Failed to run git symbolic-ref")?;

    if output.status.success() {
        let full_ref = String::from_utf8(output.stdout)
            .context("Invalid UTF-8")?
            .trim()
            .to_string();
        if let Some(branch) = full_ref.strip_prefix("refs/remotes/") {
            return Ok(branch.to_string());
        }
    }

    for candidate in &["origin/main", "origin/master"] {
        let check = git::command(repo_root)
            .args(["rev-parse", "--verify", candidate])
            .output()
            .context("Failed to verify branch")?;

        if check.status.success() {
            return Ok((*candidate).to_string());
        }
    }

    Ok("HEAD".to_string())
}

/// Returns the worktrees base directory: `<repo>/.cake/worktrees/`.
fn worktrees_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(".cake").join("worktrees")
}

/// Create a new worktree with the given name. If `name` is `None`, a random name is generated.
///
/// The worktree is created at `<repo>/.cake/worktrees/<name>` with a new branch
/// `worktree-<name>` based on the default remote branch.
///
/// If a `.worktreeinclude` file exists at the repo root, files matching its
/// glob patterns are copied from the source tree into the new worktree.
pub fn create(from: &Path, name: Option<&str>) -> anyhow::Result<Worktree> {
    let repo_root = find_repo_root(from)?;
    let wt_name = name.map_or_else(generate_name, ToString::to_string);
    validate_worktree_name(&wt_name)?;
    let branch = format!("worktree-{wt_name}");
    let wt_path = worktrees_dir(&repo_root).join(&wt_name);

    if wt_path.exists() {
        return Err(anyhow!(
            "Worktree '{wt_name}' already exists at {}",
            wt_path.display()
        ));
    }

    let start_point = default_remote_branch(&repo_root)?;

    info!(
        "Creating worktree '{wt_name}' at {} (branch: {branch}, from: {start_point})",
        wt_path.display()
    );

    WorktreeCreation::add(repo_root, wt_name, branch, wt_path, &start_point)?.publish()
}

/// A worktree whose `git worktree add` succeeded but whose includes have not
/// been copied yet.
///
/// `Added` owns the worktree path and branch that `git worktree add -b`
/// created. `publish` copies the includes and transfers ownership to the
/// returned [`Worktree`]; any failure rolls both artifacts back. `Drop`
/// performs the same rollback for a future early return that bypasses
/// publication.
struct WorktreeCreation {
    repo_root: PathBuf,
    name: String,
    branch: String,
    path: PathBuf,
    state: CreationState,
}

/// The live creation state and its terminal outcomes.
enum CreationState {
    Added,
    Published,
    RolledBack,
}

impl WorktreeCreation {
    fn add(
        repo_root: PathBuf,
        name: String,
        branch: String,
        path: PathBuf,
        start_point: &str,
    ) -> anyhow::Result<Self> {
        let output = git::command(&repo_root)
            .args([
                "worktree",
                "add",
                &path.to_string_lossy(),
                "-b",
                &branch,
                start_point,
            ])
            .output()
            .context("Failed to run git worktree add")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!("Failed to create worktree: {stderr}"));
        }

        Ok(Self {
            repo_root,
            name,
            branch,
            path,
            state: CreationState::Added,
        })
    }

    fn publish(mut self) -> anyhow::Result<Worktree> {
        if let Err(error) = copy_worktree_includes(&self.repo_root, &self.path) {
            return Err(self.rollback(error));
        }

        self.state = CreationState::Published;
        Ok(Worktree {
            name: self.name.clone(),
            path: self.path.clone(),
        })
    }

    fn rollback(&mut self, error: anyhow::Error) -> anyhow::Error {
        let errors = self.rollback_artifacts();
        self.state = CreationState::RolledBack;

        if errors.is_empty() {
            error
        } else {
            error.context(format!(
                "worktree setup failed and rollback also failed: Failed to roll back partially created worktree: {}",
                errors.join("; ")
            ))
        }
    }

    fn rollback_artifacts(&self) -> Vec<String> {
        let mut errors = Vec::new();
        deregister_rollback_worktree(&self.repo_root, &self.name, &self.path, &mut errors);
        delete_rollback_branch(&self.repo_root, &self.branch, &mut errors);
        remove_rollback_dir(&self.path, &mut errors);
        errors
    }
}

impl Drop for WorktreeCreation {
    fn drop(&mut self) {
        if !matches!(self.state, CreationState::Added) {
            return;
        }

        let errors = self.rollback_artifacts();
        if !errors.is_empty() {
            tracing::warn!(
                "Failed to roll back abandoned worktree '{}': {}",
                self.name,
                errors.join("; ")
            );
        }
    }
}

/// Run `git worktree remove --force` on `wt_path`, pushing a message to
/// `errors` unless it succeeds.
fn deregister_rollback_worktree(
    repo_root: &Path,
    wt_name: &str,
    wt_path: &Path,
    errors: &mut Vec<String>,
) {
    let result = git::command(repo_root)
        .args(["worktree", "remove", "--force", &wt_path.to_string_lossy()])
        .output()
        .context("Failed to run git worktree remove during rollback");
    match result {
        Ok(o) if o.status.success() => {},
        Ok(o) => errors.push(format!(
            "failed to remove worktree '{wt_name}' at {}: {}",
            wt_path.display(),
            String::from_utf8_lossy(&o.stderr)
        )),
        Err(e) => errors.push(format!(
            "failed to remove worktree '{wt_name}' at {}: {e}",
            wt_path.display()
        )),
    }
}

/// Delete the rollback branch via `git branch -D`, treating absence as already
/// cleaned up and pushing any other failure to `errors`.
fn delete_rollback_branch(repo_root: &Path, branch: &str, errors: &mut Vec<String>) {
    let result = git::command(repo_root)
        .args(["branch", "-D", branch])
        .output()
        .context("Failed to delete branch during rollback");
    match result {
        Ok(o) if o.status.success() => {},
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            if !stderr.contains("not found") {
                errors.push(format!("failed to delete branch '{branch}': {stderr}"));
            }
        },
        Err(e) => errors.push(format!("failed to delete branch '{branch}': {e}")),
    }
}

/// Remove a leftover worktree directory, pushing a message to `errors` unless
/// it is already gone or removes cleanly.
fn remove_rollback_dir(wt_path: &Path, errors: &mut Vec<String>) {
    if !wt_path.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(wt_path) {
        errors.push(format!(
            "failed to remove leftover worktree directory '{}': {e}",
            wt_path.display()
        ));
    }
}

/// Check if a worktree has uncommitted changes or commits ahead of its start point.
pub fn has_changes(wt_path: &Path) -> anyhow::Result<bool> {
    let status = git::command(wt_path)
        .args(["status", "--porcelain"])
        .output()
        .context("Failed to run git status")?;

    if !status.status.success() {
        return Err(anyhow!("Failed to check worktree status"));
    }

    let status_output = String::from_utf8_lossy(&status.stdout);
    if !status_output.trim().is_empty() {
        return Ok(true);
    }

    let log = git::command(wt_path)
        .args(["log", "--oneline", "@{upstream}..HEAD"])
        .output();

    match log {
        Ok(output) if output.status.success() => {
            let log_output = String::from_utf8_lossy(&output.stdout);
            Ok(!log_output.trim().is_empty())
        },
        _ => Err(anyhow!(
            "Cannot determine whether worktree has changes: no upstream branch configured"
        )),
    }
}

/// Remove a worktree by name. Deletes the worktree directory and its branch.
///
/// Set `force` to `true` to remove even if there are uncommitted changes.
pub fn remove(from: &Path, name: &str, force: bool) -> anyhow::Result<()> {
    let repo_root = find_repo_root(from)?;
    validate_worktree_name(name)?;
    let wt_path = worktrees_dir(&repo_root).join(name);
    let branch = format!("worktree-{name}");

    if !wt_path.exists() {
        return Err(anyhow!("Worktree '{name}' not found"));
    }

    info!("Removing worktree '{name}' at {}", wt_path.display());

    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    let wt_path_str = wt_path.to_string_lossy().to_string();
    args.push(&wt_path_str);

    let output = git::command(&repo_root)
        .args(&args)
        .output()
        .context("Failed to run git worktree remove")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("Failed to remove worktree: {stderr}"));
    }

    delete_worktree_branch(&repo_root, &branch, force)?;

    Ok(())
}

fn delete_worktree_branch(repo_root: &Path, branch: &str, force: bool) -> anyhow::Result<()> {
    let branch_flag = if force { "-D" } else { "-d" };
    let branch_output = git::command(repo_root)
        .args(["branch", branch_flag, branch])
        .output()
        .context("Failed to delete branch")?;

    if !branch_output.status.success() {
        let stderr = String::from_utf8_lossy(&branch_output.stderr);
        if !stderr.contains("not found") {
            tracing::warn!("Failed to delete branch '{branch}': {stderr}");
        }
    }

    Ok(())
}

/// Reject a worktree name that is not one plain path component.
///
/// The name becomes both a directory under `.cake/worktrees` and a branch
/// suffix, so separators, `.`, `..`, and absolute paths are rejected before
/// any path join can escape the worktree root.
fn validate_worktree_name(name: &str) -> anyhow::Result<()> {
    let mut components = Path::new(name).components();
    let valid = !name.is_empty()
        && matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if valid {
        Ok(())
    } else {
        Err(anyhow!(
            "Invalid worktree name '{name}': use a single name without path separators"
        ))
    }
}

/// The name of the control file that lists files to copy into new worktrees.
const WORKTREE_INCLUDE_FILENAME: &str = ".worktreeinclude";

/// Parse `.worktreeinclude` from `source_root` and return the list of
/// non-empty, non-comment lines (glob patterns).
fn parse_worktree_includes(source_root: &Path) -> anyhow::Result<Vec<String>> {
    let path = source_root.join(WORKTREE_INCLUDE_FILENAME);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {WORKTREE_INCLUDE_FILENAME}"))?;

    Ok(content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect())
}

/// Copy files matching glob patterns from `source_root` to `dest_root`.
///
/// Patterns are read from `.worktreeinclude` in `source_root`.  If the file
/// does not exist or contains no patterns, this is a no-op.
fn copy_worktree_includes(source_root: &Path, dest_root: &Path) -> anyhow::Result<()> {
    let patterns = parse_worktree_includes(source_root)?;
    if patterns.is_empty() {
        return Ok(());
    }

    let mut copied = 0;
    collect_matching_files(source_root, source_root, &patterns, dest_root, &mut copied)
        .with_context(|| "Failed to copy .worktreeinclude files")?;

    if copied > 0 {
        info!("Copied {copied} file(s) matched by {WORKTREE_INCLUDE_FILENAME}");
    }

    Ok(())
}

/// Recursively walk `dir` (under `base`), match each file against `patterns`,
/// and copy matches to the corresponding path under `dest_root`.
///
/// Uses `any_pattern_could_match_under` to prune directories whose contents
/// cannot match any configured pattern, avoiding traversal into known heavy
/// irrelevant trees.
///
/// Symlinks are never followed: entries whose type is a symlink (directory or
/// file) are skipped. This bounds traversal against symlink cycles (a
/// self-referential link would otherwise recurse without limit) and keeps
/// collection inside the source repository (a link to a directory outside the
/// repo would otherwise copy out-of-repo files into the worktree).
fn collect_matching_files(
    base: &Path,
    dir: &Path,
    patterns: &[String],
    dest_root: &Path,
    copied: &mut usize,
) -> anyhow::Result<()> {
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("Failed to read dir {}", dir.display()))?
    {
        collect_matching_entry(base, &entry?, patterns, dest_root, copied)?;
    }
    Ok(())
}

fn collect_matching_entry(
    base: &Path,
    entry: &std::fs::DirEntry,
    patterns: &[String],
    dest_root: &Path,
    copied: &mut usize,
) -> anyhow::Result<()> {
    let path = entry.path();

    let file_type = entry
        .file_type()
        .with_context(|| format!("Failed to stat {}", path.display()))?;
    if file_type.is_symlink() {
        return Ok(());
    }

    if file_type.is_dir() {
        collect_matching_directory(base, &path, &entry.file_name(), patterns, dest_root, copied)?;
    } else if file_type.is_file() {
        let relative = path.strip_prefix(base).with_context(|| {
            format!(
                "path {} is not under base {}",
                path.display(),
                base.display()
            )
        })?;
        copy_matching_file(&path, relative, patterns, dest_root, copied)?;
    }
    Ok(())
}

fn collect_matching_directory(
    base: &Path,
    path: &Path,
    name: &std::ffi::OsStr,
    patterns: &[String],
    dest_root: &Path,
    copied: &mut usize,
) -> anyhow::Result<()> {
    if name == ".git" || name == ".cake" {
        return Ok(());
    }
    let relative_dir = path.strip_prefix(base).with_context(|| {
        format!(
            "path {} is not under base {}",
            path.display(),
            base.display()
        )
    })?;
    let relative_dir_str = relative_dir.to_string_lossy();
    if !any_pattern_could_match_under(patterns, &relative_dir_str) {
        return Ok(());
    }
    collect_matching_files(base, path, patterns, dest_root, copied)
}

/// Copy `path` to `dest_root.join(relative)` when any pattern matches
/// `relative`. Increments `copied` when a copy happens.
fn copy_matching_file(
    path: &Path,
    relative: &Path,
    patterns: &[String],
    dest_root: &Path,
    copied: &mut usize,
) -> anyhow::Result<()> {
    let relative_str = relative.to_string_lossy();

    if patterns.iter().any(|p| glob_match(p, &relative_str)) {
        let dest = dest_root.join(relative);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create dir {}", parent.display()))?;
        }
        std::fs::copy(path, &dest)
            .with_context(|| format!("Failed to copy {} to {}", path.display(), dest.display()))?;
        *copied += 1;
    }
    Ok(())
}

/// Simple glob-pattern matcher for worktree include patterns.
///
/// Supports:
/// - `*` — matches any characters except `/`
/// - `**` — matches any characters including `/`
/// - `?` — matches a single character except `/`
///
/// Everything else is matched literally.  Anchoring to the start of the path
/// is implicit (the whole path must match).
///
/// Uses an iterative byte-level algorithm with a visited set to avoid the
/// exponential backtracking of a naive recursive matcher.  Each unique
/// (pattern position, path position) pair is explored at most once,
/// bounding the search to `O(pattern_len` × `path_len`).
fn glob_match(pattern: &str, path: &str) -> bool {
    glob_match_bytes(pattern.as_bytes(), path.as_bytes())
}

/// Byte-level iterative glob matcher with visited-set deduplication.
///
/// Each unique `(pattern_pos, path_pos)` pair is explored at most once,
/// bounding the total search to `O(pattern_len` × `path_len`).
fn glob_match_bytes(pattern: &[u8], path: &[u8]) -> bool {
    let mut visited: HashSet<MatchPosition> = HashSet::new();
    let mut stack: Vec<MatchPosition> = vec![(0, 0)];
    visited.insert((0, 0));

    while let Some((pi, si)) = stack.pop() {
        if pi >= pattern.len() {
            if si >= path.len() {
                return true;
            }
            continue;
        }

        enqueue_transitions(pattern, path, (pi, si), &mut visited, &mut stack);
    }

    false
}

/// A matcher search state: an index into the pattern paired with an index
/// into the path.
type MatchPosition = (usize, usize);

/// One pattern token starting at a pattern index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PatternToken {
    /// `**` -- matches any characters, including `/`.
    DoubleStar,
    /// `*` -- matches characters except `/`.
    Star,
    /// `?` -- matches one character except `/`.
    Question,
    /// Any other byte, matched literally.
    Literal(u8),
}

/// Classify the token starting at pattern index `pi`, which must be inside
/// `pattern`.
const fn classify_token(pattern: &[u8], pi: usize) -> PatternToken {
    match pattern[pi] {
        b'*' if pi + 1 < pattern.len() && pattern[pi + 1] == b'*' => PatternToken::DoubleStar,
        b'*' => PatternToken::Star,
        b'?' => PatternToken::Question,
        byte => PatternToken::Literal(byte),
    }
}

/// Queue `pos` when it has not been explored yet.
///
/// The visited set deduplicates converging search paths so each unique
/// `(pattern_pos, path_pos)` pair is expanded at most once.
fn queue_position(
    pos: MatchPosition,
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    if visited.insert(pos) {
        stack.push(pos);
    }
}

/// Queue every unexplored state reachable from `pos`, one per way the token
/// at `pattern[pos.0]` can consume input.
fn enqueue_transitions(
    pattern: &[u8],
    path: &[u8],
    pos: MatchPosition,
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    match classify_token(pattern, pos.0) {
        PatternToken::DoubleStar => enqueue_double_star(pattern, pos, path, visited, stack),
        PatternToken::Star => enqueue_star(pos, path, visited, stack),
        PatternToken::Question => enqueue_question(pos, path, visited, stack),
        PatternToken::Literal(expected) => enqueue_literal(expected, pos, path, visited, stack),
    }
}

/// Queue the successors of a `**` token at `pos.0`.
///
/// `**` matches any characters including `/`, so it can absorb one more path
/// byte and stay in place.
fn enqueue_double_star(
    pattern: &[u8],
    pos: MatchPosition,
    path: &[u8],
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    let (pi, si) = pos;
    let rest = if pi + 2 < pattern.len() && pattern[pi + 2] == b'/' {
        pi + 3
    } else {
        pi + 2
    };

    queue_position((rest, si), visited, stack);
    if si < path.len() {
        queue_position((pi, si + 1), visited, stack);
    }
}

/// Queue the successors of a single `*` token at `pos.0`.
///
/// `*` matches zero or more characters except `/`. It can match zero
/// characters even when the path is exhausted.
fn enqueue_star(
    pos: MatchPosition,
    path: &[u8],
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    let (pi, si) = pos;
    queue_position((pi + 1, si), visited, stack);
    if si < path.len() && path[si] != b'/' {
        queue_position((pi, si + 1), visited, stack);
    }
}

/// Queue the successor of a `?` token at `pos.0`, which advances across one
/// non-`/` Unicode scalar value.
fn enqueue_question(
    pos: MatchPosition,
    path: &[u8],
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    let (pi, si) = pos;
    if si < path.len() && path[si] != b'/' && (path[si] & 0xC0) != 0x80 {
        let mut next = si + 1;
        while next < path.len() && (path[next] & 0xC0) == 0x80 {
            next += 1;
        }
        queue_position((pi + 1, next), visited, stack);
    }
}

/// Queue the successor of a literal byte at `pos.0`, which advances across
/// one equal path byte.
fn enqueue_literal(
    expected: u8,
    pos: MatchPosition,
    path: &[u8],
    visited: &mut HashSet<MatchPosition>,
    stack: &mut Vec<MatchPosition>,
) {
    let (pi, si) = pos;
    if si < path.len() && expected == path[si] {
        queue_position((pi + 1, si + 1), visited, stack);
    }
}

/// Returns `true` if `pattern` could match a file under the relative directory
/// `dir_relative`.  Used to prune directory traversal: if no pattern can
/// possibly reach a directory, we skip it entirely.
///
/// `dir_relative` is the path from the source root to the directory being
/// considered (empty string for root).
fn pattern_could_match_under(pattern: &str, dir_relative: &str) -> bool {
    if dir_relative.is_empty() {
        return true;
    }

    if pattern.starts_with("**") {
        return true;
    }

    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let dir_segments: Vec<&str> = dir_relative.split('/').filter(|s| !s.is_empty()).collect();

    let has_doublestar = pattern_segments.iter().any(|s| s.contains("**"));
    if !has_doublestar && pattern_segments.len() <= dir_segments.len() {
        return false;
    }

    for (i, dir_seg) in dir_segments.iter().enumerate() {
        let pat_seg = pattern_segments[i];
        if pat_seg.contains("**") {
            return true;
        }
        if pat_seg == "*" {
            continue;
        }
        if pat_seg.contains('*') || pat_seg.contains('?') {
            if !glob_match(pat_seg, dir_seg) {
                return false;
            }
            continue;
        }
        if pat_seg != *dir_seg {
            return false;
        }
    }

    true
}

/// Returns `true` if any pattern in `patterns` could match a file under
/// `dir_relative`.
fn any_pattern_could_match_under(patterns: &[String], dir_relative: &str) -> bool {
    if dir_relative.is_empty() {
        return true;
    }
    patterns
        .iter()
        .any(|p| pattern_could_match_under(p, dir_relative))
}
