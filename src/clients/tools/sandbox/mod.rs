//! OS-level sandboxing for the Bash tool
//!
//! Provides filesystem sandboxing using:
//! - macOS: `sandbox-exec` (Seatbelt profile)
//! - Linux: Landlock LSM (kernel 5.13+)
//!
//! The sandbox restricts filesystem access to:
//! - Read, write, and execute: workspace, temp, and configured writable paths
//! - Read and execute, no write: system, config, skill, and demoted paths
//! - Deny: everything else

use std::path::{Path, PathBuf};

#[cfg(unix)]
use crate::clients::tools::file_access;

mod grants_report;
pub use grants_report::{GrantReport, GrantReportInputs};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::MacOsSandbox;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::LandlockSandbox;

/// The filesystem sandbox policy applied to model-generated shell commands.
///
/// `WorkspaceWrite` reproduces the historical default: read-write access to the
/// project directory, temp directories, and toolchain/runtime caches, with
/// read-only access to system and config paths. `ReadOnly` is strictly more
/// restrictive: the project directory and toolchain caches become read-only,
/// while temp directories stay read-write so commands can still produce
/// intermediate output. `WorkspaceWriteInteractive` keeps those path grants
/// and adds the macOS capabilities that let a command launch and automate
/// other applications. `DangerFullAccess` skips the sandbox entirely.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum SandboxPolicy {
    /// Read-only: deny writes to the workspace and toolchain dirs.
    ReadOnly,
    /// Read-write workspace with toolchain caches (current default).
    #[default]
    WorkspaceWrite,
    /// Workspace-write access plus macOS app launching and automation, for
    /// interactive sessions.
    WorkspaceWriteInteractive,
    /// No sandbox restrictions.
    DangerFullAccess,
}

impl SandboxPolicy {
    /// The stable CLI spelling of this policy.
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

    /// The stricter of two policies; a policy can narrow but never widen.
    #[must_use]
    pub(crate) const fn narrower_of(self, other: Self) -> Self {
        if self.rank() <= other.rank() {
            self
        } else {
            other
        }
    }

    /// Whether Cake applies an OS filesystem sandbox under this policy.
    pub const fn applies_os_sandbox(self) -> bool {
        !matches!(self, Self::DangerFullAccess)
    }

    /// Whether model-generated commands may launch and automate other
    /// applications.
    ///
    /// Only `WorkspaceWriteInteractive` grants the macOS `lsopen` and
    /// `appleevent-send` primitives. They are platform capabilities rather
    /// than filesystem grants, so they never appear in [`SandboxConfig`]'s
    /// path lists; this predicate is the single place that decides whether a
    /// platform strategy emits them.
    #[cfg(target_os = "macos")]
    pub(super) const fn allows_app_interaction(self) -> bool {
        matches!(self, Self::WorkspaceWriteInteractive)
    }
}

/// Where the effective sandbox policy came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxPolicySource {
    /// The explicit `--sandbox` flag.
    Cli,
    /// The backward-compatible `CAKE_SANDBOX=off` environment variable.
    Environment,
    /// The compiled default.
    Default,
}

impl SandboxPolicySource {
    /// The stable label used in diagnostic output.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cli => "--sandbox",
            Self::Environment => "CAKE_SANDBOX",
            Self::Default => "default",
        }
    }
}

/// Resolve the effective sandbox policy and where it came from.
pub fn resolve_sandbox_policy_with_source(
    cli: Option<SandboxPolicy>,
) -> (SandboxPolicy, SandboxPolicySource) {
    if let Some(policy) = cli {
        return (policy, SandboxPolicySource::Cli);
    }
    if is_sandbox_disabled() {
        (
            SandboxPolicy::DangerFullAccess,
            SandboxPolicySource::Environment,
        )
    } else {
        (SandboxPolicy::WorkspaceWrite, SandboxPolicySource::Default)
    }
}

/// Resolve the effective sandbox policy from an optional CLI `--sandbox`
/// value and the `CAKE_SANDBOX` environment variable.
///
/// An explicit CLI value always wins. When no flag is passed, `CAKE_SANDBOX=off`
/// (and its aliases) maps to `DangerFullAccess` for backward compatibility;
/// otherwise the policy defaults to `WorkspaceWrite`.
pub fn resolve_sandbox_policy(cli: Option<SandboxPolicy>) -> SandboxPolicy {
    resolve_sandbox_policy_with_source(cli).0
}

/// A validated grant object held open for Linux Landlock rules.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub(super) struct BoundPath {
    /// The grant path that was opened, kept for error messages.
    pub path: PathBuf,
    /// An `O_PATH` descriptor for the validated object.
    pub handle: std::sync::Arc<std::fs::File>,
}

/// Linux descriptors bound to the two ordinary OS grant classes plus the
/// standard writable devices.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub(super) struct BoundGrants {
    /// Read, write, and execute descriptors.
    pub writable: Vec<BoundPath>,
    /// Read, write, and ioctl descriptors for standard devices.
    pub writable_devices: Vec<BoundPath>,
    /// Read and execute descriptors.
    pub read_execute: Vec<BoundPath>,
}

#[derive(Clone, Debug)]
pub(super) struct SandboxConfig {
    /// Paths with read, write, and execute access.
    pub writable: Vec<PathBuf>,
    /// Paths with read and execute access, but no write access.
    pub read_execute: Vec<PathBuf>,
    /// Descriptors bound to the projected grant paths when grants were
    /// validated. Landlock rules reference these descriptors so retargeting a
    /// configured alias after startup cannot move a grant; `writable` and
    /// `read_execute` keep the lexical and canonical aliases for diagnostics.
    #[cfg(target_os = "linux")]
    pub bound: BoundGrants,
    /// The sandbox policy this config was built for. The macOS strategy uses
    /// this to adjust rules that are not derived purely from the path lists
    /// (e.g. macOS Keychain file grants and app-launching capabilities); the
    /// Linux strategy derives its rules from the path lists and the standard
    /// device list.
    #[cfg(target_os = "macos")]
    pub policy: SandboxPolicy,
    /// The generated Seatbelt profile, shared by every Bash call in the run.
    #[cfg(target_os = "macos")]
    profile: std::sync::Arc<std::sync::OnceLock<String>>,
    /// Directories the user granted directly --- `settings_dirs`,
    /// `additional_dirs`, and `skill_dirs` --- in lexical and canonical form.
    ///
    /// Captured before the read-only policy demotes settings directories out
    /// of the writable set, so it survives that demotion. Used only to decide
    /// whether a Bash call may select a directory as its `cwd`; the platform
    /// sandbox profiles never read it.
    pub user_grants: Vec<PathBuf>,
}

const SCM_CLI_PATHS: &[&str] = &[
    ".config/gh",
    ".cache/gh",
    ".local/share/gh",
    ".local/state/gh",
    ".config/glab-cli",
    ".cache/glab-cli",
    ".local/share/glab-cli",
    ".local/state/glab-cli",
];

/// Git metadata names whose sibling files Git may load by convention.
///
/// Seatbelt can express `~/.gitconfig*` and `~/.gitignore*` as prefix reads.
/// Landlock cannot, so the shared grant set enumerates the existing siblings
/// under these names when grants are resolved.
pub(super) const SCM_READ_PREFIXES: &[&str] = &[".gitconfig", ".gitignore"];

/// SCM metadata files the Bash sandbox may read on every supported platform.
///
/// These are individual files rather than the `~/.ssh` directory because a
/// recursive directory grant would expose private keys. They are projected
/// into the OS-only read set, so the in-process credential deny list continues
/// to reject `~/.ssh` for `Read` and `ReadImage`. `scm_read_paths` also returns
/// the existing siblings named by [`SCM_READ_PREFIXES`]; the macOS profile
/// grants those as prefix reads, while Landlock receives them as literal files.
const SCM_READ_PATHS: &[&str] = &[
    ".gitconfig",
    ".gitignore",
    ".ssh/config",
    ".ssh/known_hosts",
];

/// Credential-bearing paths that the in-process file tools never expose.
///
/// A file entry denies exactly that path; a directory entry denies its
/// subtree. Entries are expanded under the resolved home directory and stored
/// in both lexical and canonical form so a symlink cannot bypass them.
const DENIED_HOME_PATHS: &[(&str, DenyKind)] = &[
    (".ssh", DenyKind::Directory),
    (".aws", DenyKind::Directory),
    (".azure", DenyKind::Directory),
    (".config/gcloud", DenyKind::Directory),
    (".kube", DenyKind::Directory),
    (".docker/config.json", DenyKind::File),
    (".config/gh", DenyKind::Directory),
    (".config/glab-cli", DenyKind::Directory),
    (".npmrc", DenyKind::File),
    (".yarnrc", DenyKind::File),
    (".yarnrc.yml", DenyKind::File),
    (".cargo/credentials", DenyKind::File),
    (".cargo/credentials.toml", DenyKind::File),
    (".netrc", DenyKind::File),
    (".git-credentials", DenyKind::File),
    ("Library/Keychains", DenyKind::Directory),
];

/// Whether a denied path names a single file or a directory subtree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DenyKind {
    File,
    Directory,
}

/// Canonicalize a path, resolving the deepest existing ancestor and appending
/// any missing components lexically.
///
/// Deny entries must match a target that does not exist yet, such as a new
/// `~/.npmrc` or a file under a not-yet-created `~/.ssh`. Canonicalizing only
/// the existing prefix also keeps the comparison correct when `HOME` itself
/// is reached through a symlink (for example `/var` -> `/private/var`).
fn canonicalize_allow_missing(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Some(canonical);
    }

    let parent = path.parent()?;
    let name = path.file_name()?;
    Some(canonicalize_allow_missing(parent)?.join(name))
}

/// One credential-bearing path that wins over every ordinary grant.
#[derive(Clone, Debug)]
pub(super) struct DeniedPath {
    path: PathBuf,
    canonical: Option<PathBuf>,
    kind: DenyKind,
}

impl DeniedPath {
    fn new(path: PathBuf, kind: DenyKind) -> Self {
        let canonical = canonicalize_allow_missing(&path);
        Self {
            path,
            canonical,
            kind,
        }
    }

    fn matches(&self, path: &Path, canonical: Option<&Path>) -> bool {
        let matches_candidate = |candidate: &Path| match self.kind {
            DenyKind::File => {
                self.path == candidate || self.canonical.as_deref() == Some(candidate)
            },
            DenyKind::Directory => {
                candidate.starts_with(&self.path)
                    || self
                        .canonical
                        .as_deref()
                        .is_some_and(|denied| candidate.starts_with(denied))
            },
        };

        matches_candidate(path) || canonical.is_some_and(matches_candidate)
    }
}

/// The single owner of resolved filesystem grants.
///
/// Each ordinary grant vector stores both the lexical input path and its
/// canonical target, resolved once when this value is built. Consumers compare
/// candidate paths against those frozen entries without resolving the grant
/// paths again.
///
/// The OS sandbox and the in-process file tools intentionally see different
/// projections of this value: Bash may write toolchain caches and can read
/// OS-only paths, while the in-process tools keep toolchain paths read-only and
/// apply the credential deny list. Building both views from one value prevents
/// the two enforcement layers from drifting.
#[derive(Clone, Debug)]
pub(super) struct PathGrants {
    /// Paths the in-process tools may read and write.
    pub read_write: Vec<PathBuf>,
    /// Paths the in-process tools may read but not write.
    pub read_only: Vec<PathBuf>,
    /// Toolchain paths Bash may write under `WorkspaceWrite`.
    pub sandbox_writable: Vec<PathBuf>,
    /// OS-only read paths excluded from the in-process projection.
    pub sandbox_only_read: Vec<PathBuf>,
    /// Credential paths that win over every ordinary grant.
    pub denied: Vec<DeniedPath>,
    /// User-granted directories used for Bash `cwd` admission.
    pub user_grants: Vec<PathBuf>,
    /// The policy this value was built for.
    pub policy: SandboxPolicy,
    /// Linux descriptors bound to the projected grant paths when the grants
    /// were validated.
    #[cfg(target_os = "linux")]
    pub bound: BoundGrants,
}

impl PathGrants {
    /// Build the grant value from the resolved path inputs.
    ///
    /// `additional_dirs` are read-only grants from `--add-dir` and
    /// `[sandbox].read_only`; `settings_dirs` are read-write grants from
    /// `settings.toml` and `directories`; `skill_dirs` are read-only grants.
    /// `home` is the resolved account home, or `None` when it is unavailable.
    pub(super) fn build(
        policy: SandboxPolicy,
        cwd: &Path,
        temp_dirs: &[PathBuf],
        additional_dirs: &[PathBuf],
        settings_dirs: &[PathBuf],
        skill_dirs: &[PathBuf],
        home: Option<&Path>,
    ) -> Self {
        let linked_worktree_dirs = resolve_linked_worktree_dirs_with_home(cwd, home);
        Self::build_with_linked_dirs(
            policy,
            cwd,
            temp_dirs,
            &linked_worktree_dirs,
            additional_dirs,
            settings_dirs,
            skill_dirs,
            home,
        )
    }

    /// Build the grant value from resolved inputs, including linked-worktree
    /// Git directories resolved once by the caller.
    ///
    /// [`Self::build`] resolves the linked-worktree directories itself. The
    /// diagnostic report resolves them once so its source list and the
    /// effective sets describe the same paths.
    #[expect(
        clippy::too_many_arguments,
        reason = "the grant inputs are the security-relevant path sources"
    )]
    pub(super) fn build_with_linked_dirs(
        policy: SandboxPolicy,
        cwd: &Path,
        temp_dirs: &[PathBuf],
        linked_worktree_dirs: &[PathBuf],
        additional_dirs: &[PathBuf],
        settings_dirs: &[PathBuf],
        skill_dirs: &[PathBuf],
        home: Option<&Path>,
    ) -> Self {
        let settings_dirs = frozen_existing_dirs(settings_dirs);
        let additional_dirs = frozen_existing_dirs(additional_dirs);
        let skill_dirs = frozen_existing_dirs(skill_dirs);
        let temp_dirs = deduplicated_with_canonical(temp_dirs);
        let linked_worktree_dirs = dedup_vec(linked_worktree_dirs.to_vec());
        let cwd = cwd.to_path_buf();
        let mut read_write = deduplicated_with_canonical(std::slice::from_ref(&cwd));
        read_write.extend(temp_dirs.iter().cloned());
        read_write.extend(linked_worktree_dirs);
        read_write.extend(settings_dirs.iter().cloned());
        let read_write = dedup_vec(read_write);

        let mut toolchain_paths = Vec::new();
        if let Some(home) = home {
            Self::extend_with_toolchain_paths(&mut toolchain_paths, home);
        }
        let sandbox_writable = deduplicated_with_canonical(&toolchain_paths);

        let (read_only, mut sandbox_only_read) = Self::system_read_paths(home);
        if let Some(home) = home {
            sandbox_only_read.extend(
                Self::scm_read_paths(home)
                    .into_iter()
                    .filter(|path| path.exists()),
            );
        }
        let mut read_only = deduplicated_with_canonical(&read_only);
        let sandbox_only_read = deduplicated_with_canonical(&sandbox_only_read);
        read_only.extend(additional_dirs.iter().cloned());
        read_only.extend(skill_dirs.iter().cloned());
        read_only.extend(sandbox_writable.iter().cloned());
        let read_only = dedup_vec(read_only);

        let mut user_grants = settings_dirs;
        user_grants.extend(additional_dirs);
        user_grants.extend(skill_dirs);
        let user_grants = dedup_vec(user_grants);

        let (read_write, read_only, sandbox_writable) = if policy == SandboxPolicy::ReadOnly {
            Self::demote_read_write(read_write, &temp_dirs, read_only)
        } else {
            (read_write, read_only, sandbox_writable)
        };

        #[cfg(target_os = "linux")]
        let bound = {
            let (writable, read_execute) = bash_path_classes(
                &read_write,
                &read_only,
                &sandbox_writable,
                &sandbox_only_read,
            );
            BoundGrants {
                writable: bind_existing_paths(&writable),
                writable_devices: Vec::new(),
                read_execute: bind_existing_paths(&read_execute),
            }
        };

        Self {
            read_write,
            read_only,
            sandbox_writable,
            sandbox_only_read,
            denied: Self::denied_paths(home),
            user_grants,
            policy,
            #[cfg(target_os = "linux")]
            bound,
        }
    }

    /// Build the grant value against the current process home directory.
    pub(super) fn build_with_home_from_env(
        policy: SandboxPolicy,
        cwd: &Path,
        temp_dirs: &[PathBuf],
        additional_dirs: &[PathBuf],
        settings_dirs: &[PathBuf],
        skill_dirs: &[PathBuf],
    ) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::build(
            policy,
            cwd,
            temp_dirs,
            additional_dirs,
            settings_dirs,
            skill_dirs,
            home.as_deref(),
        )
    }

    /// Derive grants narrowed to `requested`, never widening the current policy.
    ///
    /// Non-read-only policies share the same path classes; moving to read-only
    /// demotes every non-temporary writable path while keeping temporary paths
    /// writable, matching [`Self::build`].
    pub(super) fn narrowed(&self, requested: SandboxPolicy, temp_dirs: &[PathBuf]) -> Self {
        let policy = self.policy.narrower_of(requested);
        if policy == self.policy {
            return self.clone();
        }
        let mut next = self.clone();
        next.policy = policy;
        if policy == SandboxPolicy::ReadOnly {
            let temp_dirs = deduplicated_with_canonical(temp_dirs);
            let (read_write, read_only, sandbox_writable) = Self::demote_read_write(
                self.read_write.clone(),
                &temp_dirs,
                self.read_only.clone(),
            );
            next.read_write = read_write;
            next.read_only = read_only;
            next.sandbox_writable = sandbox_writable;
        }
        #[cfg(target_os = "linux")]
        {
            let (writable, read_execute) = bash_path_classes(
                &next.read_write,
                &next.read_only,
                &next.sandbox_writable,
                &next.sandbox_only_read,
            );
            next.bound = BoundGrants {
                writable: bind_existing_paths(&writable),
                writable_devices: Vec::new(),
                read_execute: bind_existing_paths(&read_execute),
            };
        }
        next
    }

    /// Whether `path` is a denied credential path.
    ///
    /// The lexical path and its canonical form are both checked, so a symlink
    /// from a granted directory to a denied file still fails closed.
    pub(super) fn is_denied(&self, path: &Path) -> bool {
        let canonical = canonicalize_allow_missing(path);
        self.denied
            .iter()
            .any(|denied| denied.matches(path, canonical.as_deref()))
    }

    fn denied_paths(home: Option<&Path>) -> Vec<DeniedPath> {
        let Some(home) = home else {
            return Vec::new();
        };
        DENIED_HOME_PATHS
            .iter()
            .map(|(relative, kind)| DeniedPath::new(home.join(relative), *kind))
            .collect()
    }

    /// Swap the writable/read-only split for the read-only policy.
    ///
    /// Temp directories stay writable; every other read-write grant is demoted
    /// into the read-only set. Toolchain paths are already read-only to the
    /// in-process tools and become read-only to Bash as well.
    fn demote_read_write(
        read_write: Vec<PathBuf>,
        temp_dirs: &[PathBuf],
        mut read_only: Vec<PathBuf>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
        let temp_set: std::collections::HashSet<&Path> =
            temp_dirs.iter().map(PathBuf::as_path).collect();
        for path in read_write {
            if !temp_set.contains(path.as_path()) {
                read_only.push(path);
            }
        }

        (temp_dirs.to_vec(), dedup_vec(read_only), Vec::new())
    }

    /// Return the SCM metadata files the Bash sandbox may read.
    ///
    /// The returned paths are not filtered for existence so diagnostics can
    /// report a missing file that a user expected. The grant builder filters
    /// them before adding rules. Existing Git config and ignore siblings are
    /// included so Landlock grants the same files as the macOS prefix rules.
    pub(super) fn scm_read_paths(home: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = SCM_READ_PATHS
            .iter()
            .map(|relative| home.join(relative))
            .collect();
        paths.extend(scm_prefix_siblings(home));
        dedup_vec(paths)
    }

    /// Split the built-in read paths into the in-process grant set and the
    /// Linux-only OS projection. Landlock grants `/proc`, `/dev`, and `/sys`,
    /// but `/proc/self/environ` must never become readable through `Read`.
    fn system_read_paths(home: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let paths = Self::get_read_execute_paths(home);

        #[cfg(target_os = "linux")]
        {
            let mut in_process = Vec::new();
            let mut os_only = Vec::new();
            for path in paths {
                if path == Path::new("/dev")
                    || path == Path::new("/proc")
                    || path == Path::new("/sys")
                {
                    os_only.push(path);
                } else {
                    in_process.push(path);
                }
            }
            (in_process, os_only)
        }

        #[cfg(not(target_os = "linux"))]
        {
            (paths, Vec::new())
        }
    }

    /// Get built-in paths that need read and execute access.
    fn get_read_execute_paths(home: Option<&Path>) -> Vec<PathBuf> {
        let mut paths = Vec::new();

        #[cfg(target_os = "macos")]
        {
            paths.extend([
                PathBuf::from("/usr"),
                PathBuf::from("/bin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/Library"),
                PathBuf::from("/System/Library"),
                PathBuf::from("/System/Cryptexes"),
                PathBuf::from("/Applications"),
                PathBuf::from("/opt/homebrew"),
                PathBuf::from("/opt/local"),
                PathBuf::from("/etc"),
                PathBuf::from("/private/etc"),
                PathBuf::from("/private/var"),
                PathBuf::from("/dev"),
                PathBuf::from("/var"),
            ]);
            if let Ok(safari) = PathBuf::from("/Applications/Safari.app").canonicalize() {
                paths.push(safari);
            }
        }

        #[cfg(target_os = "linux")]
        {
            paths.extend([
                PathBuf::from("/usr"),
                PathBuf::from("/bin"),
                PathBuf::from("/sbin"),
                PathBuf::from("/lib"),
                PathBuf::from("/lib64"),
                PathBuf::from("/etc/alternatives"),
                PathBuf::from("/snap"),
                PathBuf::from("/etc"),
                PathBuf::from("/dev"),
                PathBuf::from("/proc"),
                PathBuf::from("/sys"),
            ]);
        }

        if let Some(home) = home {
            paths.extend([home.join(".config/git"), home.join(".gitattributes")]);
            #[cfg(target_os = "macos")]
            paths.push(home.join("Library/Preferences/com.apple.LaunchServices"));
        }

        paths.into_iter().filter(|p| p.exists()).collect()
    }
}

impl SandboxConfig {
    /// Project the shared grants into the Bash-facing path classes.
    ///
    /// The OS sandbox does not apply the in-process credential deny list:
    /// Bash remains governed by the OS sandbox and the external gate, and its
    /// diagnostics must describe what the OS profile allows.
    pub(super) fn from_grants(grants: &PathGrants) -> Self {
        let (writable, read_execute) = bash_path_classes(
            &grants.read_write,
            &grants.read_only,
            &grants.sandbox_writable,
            &grants.sandbox_only_read,
        );

        #[cfg(target_os = "linux")]
        let bound = {
            let mut bound = grants.bound.clone();
            bound.writable_devices = linux::bound_writable_devices();
            bound
        };

        let config = Self {
            writable,
            read_execute,
            #[cfg(target_os = "macos")]
            policy: grants.policy,
            #[cfg(target_os = "macos")]
            profile: std::sync::Arc::new(std::sync::OnceLock::new()),
            #[cfg(target_os = "linux")]
            bound,
            user_grants: grants.user_grants.clone(),
        };

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = &config.writable;
            let _ = &config.read_execute;
        }

        config
    }
}

#[cfg(target_os = "macos")]
impl SandboxConfig {
    /// Return the Seatbelt profile for this run's fixed grants.
    ///
    /// The profile depends only on the cached grant paths and policy, so it is
    /// generated on the first Bash call and reused by later calls. A path that
    /// changes kind during the run keeps the grant it had when the profile was
    /// generated; grants are resolved once at context construction.
    pub(super) fn profile(&self) -> &str {
        self.profile
            .get_or_init(|| MacOsSandbox::generate_profile(self))
    }
}

impl PathGrants {
    /// Return the built-in toolchain paths before deduplication.
    ///
    /// The diagnostic report lists these as their own source. Keeping the
    /// expansion in one function prevents the report from drifting from the
    /// paths a run grants Bash.
    fn toolchain_paths(home: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        Self::extend_with_toolchain_paths(&mut paths, home);
        paths
    }

    /// Extend the writable paths with directories needed by common toolchains
    /// and CLIs.
    ///
    /// Patterned after the Safehouse macOS profile. The goal is for cake to
    /// work across the languages, package managers, and runtime managers a
    /// coding agent typically encounters, without users having to add per-tool
    /// `--add-dir` flags.
    #[expect(
        clippy::too_many_lines,
        reason = "toolchain path discovery covers many language ecosystems"
    )]
    fn extend_with_toolchain_paths(writable: &mut Vec<PathBuf>, home: &Path) {
        let cargo_home =
            std::env::var_os("CARGO_HOME").map_or_else(|| home.join(".cargo"), PathBuf::from);
        let rustup_home =
            std::env::var_os("RUSTUP_HOME").map_or_else(|| home.join(".rustup"), PathBuf::from);
        writable.push(cargo_home);
        writable.push(rustup_home);
        writable.extend([
            home.join(".config/cargo"),
            home.join(".cache/cargo"),
            home.join(".cache/sccache"),
        ]);

        writable.push(home.join(".cache/prek"));

        writable.extend(SCM_CLI_PATHS.iter().map(|path| home.join(path)));

        writable.extend([
            home.join(".config/mise"),
            home.join(".local/share/mise"),
            home.join(".local/state/mise"),
            home.join(".cache/mise"),
            home.join(".mise.toml"),
            home.join(".volta"),
            home.join(".asdf"),
            home.join(".config/asdf"),
            home.join(".local/share/asdf"),
            home.join(".local/state/asdf"),
            home.join(".cache/asdf"),
            home.join(".asdfrc"),
            home.join(".tool-versions"),
            home.join(".proto"),
            home.join(".prototools"),
            home.join(".pkgx"),
            home.join(".local/share/pkgx"),
            home.join(".cache/pkgx"),
        ]);

        writable.extend([
            home.join(".nvm"),
            home.join(".fnm"),
            home.join(".local/share/fnm"),
            home.join(".local/state/fnm"),
            home.join(".local/state/fnm_multishells"),
            home.join(".cache/fnm"),
            home.join(".npm"),
            home.join(".config/npm"),
            home.join(".cache/npm"),
            home.join(".cache/node"),
            home.join(".npmrc"),
            home.join(".config/configstore"),
            home.join(".node-gyp"),
            home.join(".cache/node-gyp"),
            home.join(".config/pnpm"),
            home.join(".pnpm-state"),
            home.join(".pnpm-store"),
            home.join(".local/share/pnpm"),
            home.join(".local/state/pnpm"),
            home.join(".yarn"),
            home.join(".yarnrc"),
            home.join(".yarnrc.yml"),
            home.join(".config/yarn"),
            home.join(".cache/yarn"),
            home.join(".cache/node/corepack"),
            home.join(".cache/turbo"),
            home.join(".cache/puppeteer"),
            home.join(".cache/prisma"),
        ]);

        writable.extend([
            home.join(".bun"),
            home.join(".cache/bun"),
            home.join(".local/state/bun"),
            home.join(".local/share/bun"),
            home.join(".bunfig.toml"),
            home.join(".config/bunfig.toml"),
        ]);

        writable.extend([home.join(".deno"), home.join(".cache/deno")]);

        let gopath = std::env::var_os("GOPATH").map_or_else(|| home.join("go"), PathBuf::from);
        writable.push(gopath);
        let gomodcache = std::env::var_os("GOMODCACHE").map(PathBuf::from);
        if let Some(p) = gomodcache {
            writable.push(p);
        }
        let gocache = std::env::var_os("GOCACHE").map(PathBuf::from);
        if let Some(p) = gocache {
            writable.push(p);
        }
        writable.extend([
            home.join(".cache/go-build"),
            home.join(".config/go"),
            home.join(".cache/golangci-lint"),
            home.join(".config/golangci-lint"),
            home.join(".local/share/go"),
            home.join(".goenv"),
            home.join(".cache/gopls"),
        ]);

        writable.extend([
            home.join(".m2"),
            home.join(".gradle"),
            home.join(".ivy2"),
            home.join(".sbt"),
            home.join(".jenv"),
            home.join(".sdkman"),
            home.join(".cache/coursier"),
            home.join(".coursier"),
            home.join(".java"),
            home.join(".mavenrc"),
        ]);

        writable.extend([
            home.join(".local/bin/uv"),
            home.join(".local/bin/uvx"),
            home.join(".local/share/uv"),
            home.join(".local/state/uv"),
            home.join(".local/pipx"),
            home.join(".cache/uv"),
            home.join(".config/uv"),
            home.join(".cache/pip"),
            home.join(".config/pip"),
            home.join(".cache/pypoetry"),
            home.join(".config/pypoetry"),
            home.join(".local/share/pypoetry"),
            home.join(".cache/pdm"),
            home.join(".config/pdm"),
            home.join(".local/share/pdm"),
            home.join(".cache/pre-commit"),
            home.join(".cache/mypy"),
            home.join(".cache/ruff"),
            home.join(".virtualenvs"),
            home.join(".ipython"),
            home.join(".jupyter"),
            home.join(".pyenv"),
            home.join(".pypirc"),
            home.join(".python_history"),
            home.join(".conda"),
            home.join("miniconda3"),
            home.join("miniforge3"),
            home.join(".condarc"),
            home.join(".cache/hatch"),
            home.join(".config/hatch"),
            home.join(".local/share/hatch"),
        ]);

        writable.extend([
            home.join(".rbenv"),
            home.join(".rvm"),
            home.join(".rubies"),
            home.join(".bundle"),
            home.join(".gem"),
            home.join(".cache/bundler"),
            home.join(".cache/rubygems"),
            home.join(".gemrc"),
            home.join(".irbrc"),
            home.join(".irb_history"),
            home.join(".pryrc"),
            home.join(".pry_history"),
        ]);

        writable.extend([
            home.join(".perlbrew"),
            home.join(".plenv"),
            home.join(".cpan"),
            home.join(".cpanm"),
            home.join(".perl-cpm"),
            home.join("perl5"),
            home.join(".local/lib/perl5"),
            home.join(".cpanrc"),
        ]);

        writable.extend([
            home.join(".composer"),
            home.join(".config/composer"),
            home.join(".cache/composer"),
            home.join(".local/share/composer"),
            home.join(".phpenv"),
            home.join(".config/php"),
            home.join(".cache/php"),
            home.join(".pearrc"),
        ]);

        #[cfg(target_os = "macos")]
        writable.extend([
            home.join("Library/Caches/cargo"),
            home.join("Library/Caches/Mozilla.sccache"),
            home.join("Library/Caches/sccache"),
            home.join("Library/Application Support/Mozilla.sccache"),
            home.join("Library/Caches/mise"),
            home.join("Library/Caches/asdf"),
            home.join("Library/Caches/pkgx"),
            home.join("Library/Packages"),
            home.join("Library/Caches/fnm"),
            home.join("Library/Application Support/fnm"),
            home.join("Library/Caches/npm"),
            home.join("Library/pnpm"),
            home.join("Library/Caches/pnpm"),
            home.join("Library/Preferences/pnpm"),
            home.join("Library/Caches/Yarn"),
            home.join("Library/Caches/node/corepack"),
            home.join("Library/Caches/ms-playwright"),
            home.join("Library/Caches/Cypress"),
            home.join("Library/Caches/typescript"),
            home.join("Library/Caches/prisma-nodejs"),
            home.join("Library/Caches/checkpoint-nodejs"),
            home.join("Library/Caches/turbo"),
            home.join("Library/Application Support/turborepo"),
            home.join("Library/Caches/bun"),
            home.join("Library/Caches/deno"),
            home.join("Library/Caches/go-build"),
            home.join("Library/Caches/golangci-lint"),
            home.join("Library/Java"),
            home.join("Library/Application Support/Coursier"),
            home.join("Library/Caches/Coursier"),
            home.join("Library/Caches/uv"),
            home.join("Library/Caches/pip"),
            home.join("Library/Caches/pypoetry"),
            home.join("Library/Caches/bundle"),
            home.join("Library/Caches/cpanm"),
            home.join("Library/Caches/composer"),
        ]);
    }
}

impl SandboxConfig {
    /// Whether `path` is inside any ordinary grant that permits reading or
    /// execution under this config. Use [`Self::is_path_writable`] when the
    /// operation being audited is a write.
    ///
    /// A path is allowed when it is inside a writable directory
    /// (read/write/execute) or a read-and-execute directory (read/execute).
    /// Both the lexical path and its canonical form are checked so symlinked
    /// paths (e.g. `/tmp` -> `/private/tmp` on macOS) match their grant.
    ///
    /// This is a best-effort hint for naming a missing directory grant after
    /// a sandbox denial; it is not an exact model of Seatbelt/Landlock
    /// enforcement. A sibling of a `[sandbox].read_only` file grant is still
    /// reported as allowed here even though the OS denies it, because the
    /// command token resolves to a path outside the granted file.
    pub(super) fn is_path_allowed(&self, path: &Path) -> bool {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.writable
            .iter()
            .chain(self.read_execute.iter())
            .any(|allowed| path.starts_with(allowed) || canonical.starts_with(allowed))
    }

    /// Whether `path` is inside a read-write grant. Read-only grants must not
    /// suppress a write-denial audit label even though they allow reads and
    /// execution. Standard device nodes are included because platform profiles
    /// grant them separately from the ordinary path classes.
    pub(super) fn is_path_writable(&self, path: &Path) -> bool {
        if is_standard_writable_device(path) {
            return true;
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.writable
            .iter()
            .any(|allowed| path.starts_with(allowed) || canonical.starts_with(allowed))
    }

    /// Whether `path` may be selected as a Bash working directory: it is inside
    /// a read-write grant or inside a directory the user granted directly with
    /// `--add-dir`, a `[sandbox]` settings entry, or a skill directory.
    ///
    /// Under the read-only policy the demoted settings directories are still
    /// selectable, because selecting a directory is not a write and read-only
    /// work happens in read-only directories. The built-in read-and-execute
    /// system paths are not selectable; see `user_grants`.
    ///
    /// Like [`Self::is_path_writable`], this is a best-effort predicate that
    /// compares path prefixes over this config's own lists: it is coarse enough
    /// to admit a directory the OS still denies. That is acceptable here
    /// because it gates admission only --- the OS governs every access from the
    /// selected directory, so a wrong admission degrades the error message and
    /// never widens the command's authority.
    pub(super) fn is_path_selectable(&self, path: &Path) -> bool {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.writable
            .iter()
            .chain(self.user_grants.iter())
            .any(|granted| path.starts_with(granted) || canonical.starts_with(granted))
    }
}

/// Device paths with explicit write access in the platform sandbox profiles.
fn is_standard_writable_device(path: &Path) -> bool {
    [
        "/dev/null",
        "/dev/tty",
        "/dev/ptmx",
        "/dev/dtracehelper",
        "/dev/stdout",
        "/dev/stderr",
    ]
    .iter()
    .any(|candidate| path == Path::new(candidate))
        || path.starts_with(Path::new("/dev/fd"))
}

/// Freeze each existing directory to its lexical and canonical forms.
fn frozen_existing_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let frozen = crate::concurrency::map_ordered(dirs, |dir| {
        let exists = dir.exists();
        let canonical = if exists {
            dir.canonicalize().ok()
        } else {
            None
        };
        (exists, canonical)
    });
    let mut result = Vec::with_capacity(dirs.len().saturating_mul(2));
    let mut seen = std::collections::HashSet::new();
    for (dir, (exists, canonical)) in dirs.iter().zip(frozen) {
        if !exists {
            continue;
        }
        if seen.insert(dir.clone()) {
            result.push(dir.clone());
        }
        if let Some(canonical) = canonical
            && seen.insert(canonical.clone())
        {
            result.push(canonical);
        }
    }
    result
}

/// Freeze each path to its lexical and canonical forms once, deduplicated.
/// Both forms are stored in the grant vectors so rules match symlink aliases
/// (e.g., /tmp and /private/tmp on macOS) without re-resolving grants later.
fn deduplicated_with_canonical(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for p in paths {
        if seen.insert(p.clone()) {
            result.push(p.clone());
        }
        if let Ok(canonical) = p.canonicalize()
            && seen.insert(canonical.clone())
        {
            result.push(canonical);
        }
    }

    result
}

/// Existing home entries whose names start with a Git metadata prefix.
///
/// Landlock has no prefix matcher, so this enumerates the siblings the macOS
/// `(prefix ...)` rules cover. A sibling created after grants are resolved is
/// visible only to the macOS prefix rule.
fn scm_prefix_siblings(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            SCM_READ_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// Project the shared grant classes into the Bash-facing writable and
/// read-execute path lists.
fn bash_path_classes(
    read_write: &[PathBuf],
    read_only: &[PathBuf],
    sandbox_writable: &[PathBuf],
    sandbox_only_read: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut writable = read_write.to_vec();
    writable.extend(sandbox_writable.iter().cloned());
    let writable = dedup_vec(writable);

    let sandbox_writable_set: std::collections::HashSet<&Path> =
        sandbox_writable.iter().map(PathBuf::as_path).collect();
    let mut read_execute: Vec<PathBuf> = read_only
        .iter()
        .filter(|path| !sandbox_writable_set.contains(path.as_path()))
        .cloned()
        .collect();
    read_execute.extend(sandbox_only_read.iter().cloned());
    let read_execute = dedup_vec(read_execute);

    (writable, read_execute)
}

/// Deduplicate a path vector preserving first-seen order.
fn dedup_vec(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    paths
}

/// Open every existing grant path once and retain its descriptor.
#[cfg(target_os = "linux")]
fn bind_existing_paths(paths: &[PathBuf]) -> Vec<BoundPath> {
    let mut bound = Vec::new();
    for path in paths {
        if let Ok(handle) = open_bound_path(path) {
            bound.push(BoundPath {
                path: path.clone(),
                handle: std::sync::Arc::new(handle),
            });
        }
    }
    bound
}

#[cfg(target_os = "linux")]
fn open_bound_path(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("grant path contains a NUL byte: {error}"),
        )
    })?;
    let fd = loop {
        // SAFETY: `raw` is NUL-terminated and O_PATH takes no mode argument.
        let fd = unsafe { libc::open(raw.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd >= 0 {
            break fd;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    // SAFETY: a successful open returns a new, uniquely owned descriptor.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// Platform-specific sandbox strategy trait
pub(super) trait SandboxStrategy: Send + Sync {
    /// Wrap the given Command with sandbox restrictions.
    ///
    /// On macOS: replace the command with `sandbox-exec -p <profile> bash -c <cmd>`
    /// On Linux: apply Landlock rules before spawning
    fn apply(
        &self,
        command: &mut tokio::process::Command,
        config: &SandboxConfig,
    ) -> Result<(), String>;
}

/// Detect the appropriate sandbox strategy for the current platform.
///
/// If sandboxing is expected on a supported platform but cannot be enforced,
/// return an error instead of silently falling back to unsandboxed execution.
/// The exception is a macOS process already constrained by Seatbelt, where
/// applying a nested profile is not permitted and the inherited sandbox remains
/// the enforcement boundary.
#[cfg_attr(
    target_os = "linux",
    expect(
        clippy::unnecessary_wraps,
        reason = "shared cross-platform API also represents macOS detection failures"
    )
)]
pub(super) fn detect_platform() -> Result<Option<Box<dyn SandboxStrategy>>, String> {
    #[cfg(target_os = "macos")]
    {
        detect_macos_platform(
            std::path::Path::new("/usr/bin/sandbox-exec").exists(),
            MacOsSandbox::can_apply_profile(),
            MacOsSandbox::profile_probe_failure(),
        )
    }

    #[cfg(target_os = "linux")]
    {
        tracing::debug!("Using Linux Landlock LSM for filesystem sandboxing");
        Ok(Some(Box::new(LandlockSandbox)))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(format!(
            "sandbox unavailable: no supported OS sandbox is available for platform '{}'. \
             Set CAKE_SANDBOX=off to run Bash commands without filesystem sandboxing.",
            std::env::consts::OS
        ))
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_platform(
    sandbox_exec_exists: bool,
    can_apply_profile: bool,
    profile_probe_failure: Option<&str>,
) -> Result<Option<Box<dyn SandboxStrategy>>, String> {
    if !sandbox_exec_exists {
        return Err(
            "macOS sandbox unavailable: /usr/bin/sandbox-exec was not found. \
             Set CAKE_SANDBOX=off to run Bash commands without filesystem sandboxing."
                .to_string(),
        );
    }

    if !can_apply_profile {
        if profile_probe_failure
            .is_some_and(|failure| failure.contains("sandbox_apply: Operation not permitted"))
        {
            tracing::warn!(
                "macOS sandbox-exec cannot apply a nested Seatbelt profile; relying on \
                 inherited Seatbelt enforcement and running Bash commands without cake's \
                 filesystem sandbox"
            );
            return Ok(None);
        }

        let details = profile_probe_failure
            .map(|failure| format!(" Probe failure: {failure}."))
            .unwrap_or_default();
        return Err(format!(
            "macOS sandbox unavailable: sandbox-exec could not apply a Seatbelt profile \
             in this process context.{details} Set CAKE_SANDBOX=off to run Bash commands \
             without filesystem sandboxing."
        ));
    }

    tracing::debug!("Using macOS sandbox-exec for filesystem sandboxing");
    Ok(Some(Box::new(MacOsSandbox)))
}

/// Check if sandboxing should be disabled via environment variable
pub(super) fn is_sandbox_disabled() -> bool {
    match std::env::var("CAKE_SANDBOX").as_deref() {
        Ok("off" | "0" | "false" | "no") => {
            tracing::warn!("Sandbox disabled via CAKE_SANDBOX environment variable");
            true
        },
        Ok("warn") => {
            tracing::warn!("Sandbox 'warn' mode requested; falling back to enforce mode");
            false
        },
        _ => false,
    }
}

/// Maximum bytes read from each linked-worktree Git metadata file.
#[cfg(unix)]
const MAX_WORKTREE_METADATA_BYTES: u64 = 8 * 1024;

/// Resolve git directories for a linked worktree, if the workspace
/// `cwd/.git` is a regular file (created by `git worktree add`) rather than a
/// directory.
///
/// Returns the validated per-worktree gitdir and common git dir that git
/// needs to operate. The caller adds these to the sandbox writable set so git
/// commands (status, add, commit, etc.) can access HEAD, index, refs,
/// objects, and config outside the workspace subtree.
///
/// Metadata is untrusted workspace input. On Unix the `.git` file,
/// `commondir`, and backlink are read through bounded no-follow regular-file
/// opens, and the grant is returned only for the expected linked-worktree
/// layout with real directories and no overlap with credential-denied home
/// paths. If `.git` is not a regular file, returns an empty vec silently. Any
/// validation or read failure logs a warning and returns an empty vec.
pub fn resolve_linked_worktree_dirs(cwd: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_linked_worktree_dirs_with_home(cwd, home.as_deref())
}

pub(super) fn resolve_linked_worktree_dirs_with_home(
    cwd: &Path,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        match resolve_linked_worktree_dirs_checked(cwd, home) {
            Ok(Some(dirs)) => dirs,
            Ok(None) => Vec::new(),
            Err(message) => {
                tracing::warn!(
                    "{message} Git commands inside a linked worktree may fail under the sandbox."
                );
                Vec::new()
            },
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (cwd, home);
        Vec::new()
    }
}

#[cfg(unix)]
fn resolve_linked_worktree_dirs_checked(
    cwd: &Path,
    home: Option<&Path>,
) -> Result<Option<Vec<PathBuf>>, String> {
    let workspace = std::fs::canonicalize(cwd).map_err(|error| {
        format!(
            "Cannot resolve working directory '{}' for linked-worktree metadata: {error}.",
            cwd.display()
        )
    })?;
    let Some(content) = read_worktree_git_file(&workspace)? else {
        return Ok(None);
    };
    let worktree_dir = gitdir_path_from_text(&workspace, &content)?;
    let worktree_handle = file_access::RealDirectory::open(&worktree_dir).map_err(|error| {
        format!(
            "Linked-worktree gitdir '{}' (from .git file at {}) is not a real directory: {error}.",
            worktree_dir.display(),
            workspace.join(".git").display()
        )
    })?;
    let common_dir = read_common_git_dir(&worktree_handle, &worktree_dir)?;
    let common_handle = file_access::RealDirectory::open(&common_dir).map_err(|error| {
        format!(
            "Common git directory '{}' (from linked worktree '{}') is not a real directory: {error}.",
            common_dir.display(),
            worktree_dir.display()
        )
    })?;
    validate_linked_layout(
        &workspace,
        &worktree_dir,
        &worktree_handle,
        &common_dir,
        &common_handle,
    )?;
    reject_denied_worktree_grants(&[worktree_dir.as_path(), common_dir.as_path()], home)?;
    Ok(Some(vec![worktree_dir, common_dir]))
}

#[cfg(unix)]
fn read_worktree_git_file(workspace: &Path) -> Result<Option<String>, String> {
    let git_file = workspace.join(".git");
    match std::fs::symlink_metadata(&git_file) {
        Ok(metadata) if metadata.file_type().is_file() => {},
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                ".git entry at {} is a symlink; linked-worktree metadata must be a regular file.",
                git_file.display()
            ));
        },
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Cannot inspect .git entry at {}: {error}.",
                git_file.display()
            ));
        },
    }
    let file = file_access::open_regular_file(&git_file).map_err(|error| {
        format!(
            "Cannot safely open .git file at {}: {error}.",
            git_file.display()
        )
    })?;
    file.read_utf8_bounded(MAX_WORKTREE_METADATA_BYTES)
        .map(Some)
        .map_err(|error| format!("Cannot read .git file at {}: {error}.", git_file.display()))
}

#[cfg(unix)]
fn gitdir_path_from_text(workspace: &Path, content: &str) -> Result<PathBuf, String> {
    let git_file = workspace.join(".git");
    let line = single_metadata_line(content).ok_or_else(|| {
        format!(
            ".git file at {} does not contain a single valid metadata line.",
            git_file.display()
        )
    })?;
    let raw = line
        .strip_prefix("gitdir: ")
        .or_else(|| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| {
            format!(
                ".git file at {} does not contain a valid gitdir: path.",
                git_file.display()
            )
        })?;
    normalize_metadata_path(workspace, raw).ok_or_else(|| {
        format!(
            ".git file at {} contains an invalid gitdir path.",
            git_file.display()
        )
    })
}

#[cfg(unix)]
fn read_common_git_dir(
    worktree_handle: &file_access::RealDirectory,
    worktree_dir: &Path,
) -> Result<PathBuf, String> {
    let content = worktree_handle
        .read_utf8_bounded("commondir", MAX_WORKTREE_METADATA_BYTES)
        .map_err(|error| {
            format!(
                "Cannot read commondir in linked-worktree gitdir '{}': {error}.",
                worktree_dir.display()
            )
        })?;
    let raw = single_metadata_line(&content).ok_or_else(|| {
        format!(
            "commondir in linked-worktree gitdir '{}' is empty or malformed.",
            worktree_dir.display()
        )
    })?;
    normalize_metadata_path(worktree_dir, raw).ok_or_else(|| {
        format!(
            "commondir in linked-worktree gitdir '{}' names an invalid path.",
            worktree_dir.display()
        )
    })
}

#[cfg(unix)]
fn validate_linked_layout(
    workspace: &Path,
    worktree_dir: &Path,
    worktree_handle: &file_access::RealDirectory,
    common_dir: &Path,
    common_handle: &file_access::RealDirectory,
) -> Result<(), String> {
    validate_worktree_child(worktree_dir, common_dir)?;
    worktree_handle
        .require_regular_file("HEAD")
        .map_err(|error| {
            format!(
                "Linked-worktree gitdir '{}' is missing a regular HEAD file: {error}.",
                worktree_dir.display()
            )
        })?;
    validate_worktree_backlink(workspace, worktree_dir, worktree_handle)?;
    validate_common_git_layout(common_handle)
}

#[cfg(unix)]
fn validate_worktree_child(worktree_dir: &Path, common_dir: &Path) -> Result<(), String> {
    let Some(name) = worktree_dir.file_name() else {
        return Err(format!(
            "Linked-worktree gitdir '{}' has no entry name.",
            worktree_dir.display()
        ));
    };
    if worktree_dir != common_dir.join("worktrees").join(name) {
        return Err(format!(
            "Linked-worktree gitdir '{}' is not a direct worktrees/<id> child of common git directory '{}'.",
            worktree_dir.display(),
            common_dir.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_worktree_backlink(
    workspace: &Path,
    worktree_dir: &Path,
    worktree_handle: &file_access::RealDirectory,
) -> Result<(), String> {
    let content = worktree_handle
        .read_utf8_bounded("gitdir", MAX_WORKTREE_METADATA_BYTES)
        .map_err(|error| {
            format!(
                "Cannot read linked-worktree backlink in '{}': {error}.",
                worktree_dir.display()
            )
        })?;
    let raw = single_metadata_line(&content).ok_or_else(|| {
        format!(
            "Linked-worktree backlink in '{}' is empty or malformed.",
            worktree_dir.display()
        )
    })?;
    let backlink = normalize_metadata_path(worktree_dir, raw).ok_or_else(|| {
        format!(
            "Linked-worktree backlink in '{}' names an invalid path.",
            worktree_dir.display()
        )
    })?;
    let git_file = workspace.join(".git");
    if backlink != git_file {
        return Err(format!(
            "Linked-worktree backlink in '{}' names '{}', not workspace .git file '{}'.",
            worktree_dir.display(),
            backlink.display(),
            git_file.display()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_common_git_layout(common_handle: &file_access::RealDirectory) -> Result<(), String> {
    common_handle
        .require_regular_file("HEAD")
        .map_err(|error| {
            format!("Common git directory is missing a regular HEAD file: {error}.")
        })?;
    common_handle
        .open_subdirectory("objects")
        .map_err(|error| {
            format!("Common git directory is missing a real objects directory: {error}.")
        })?;
    Ok(())
}

#[cfg(unix)]
fn reject_denied_worktree_grants(paths: &[&Path], home: Option<&Path>) -> Result<(), String> {
    let denied = PathGrants::denied_paths(home);
    for path in paths {
        if denied
            .iter()
            .any(|entry| grant_overlaps_denied(path, entry))
        {
            return Err(format!(
                "Linked-worktree grant '{}' overlaps a credential-denied path; refusing linked-worktree grants.",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn grant_overlaps_denied(grant: &Path, denied: &DeniedPath) -> bool {
    let overlaps = |candidate: &Path| grant.starts_with(candidate) || candidate.starts_with(grant);
    overlaps(&denied.path) || denied.canonical.as_deref().is_some_and(overlaps)
}

#[cfg(unix)]
fn single_metadata_line(content: &str) -> Option<&str> {
    let line = content.trim();
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return None;
    }
    Some(line)
}

#[cfg(unix)]
fn normalize_metadata_path(base: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let candidate = Path::new(raw);
    let absolute = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    };
    let mut normalized = PathBuf::from("/");
    for component in absolute.components() {
        match component {
            std::path::Component::RootDir => normalized = PathBuf::from("/"),
            std::path::Component::CurDir => {},
            std::path::Component::ParentDir => {
                normalized.pop();
            },
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::Prefix(_) => return None,
        }
    }
    (normalized != Path::new("/")).then_some(normalized)
}
