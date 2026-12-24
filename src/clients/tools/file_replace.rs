//! Atomic replacement for the in-process Edit and Write tools.
//!
//! A replacement is prepared in a hidden sibling file and renamed over the
//! target only after every preparation step succeeds. Preparation failures
//! remove the sibling and leave the target entry untouched. [`TargetSnapshot`]
//! owns the target's pre-staging state, and [`StageState`] owns the staged
//! file's lifecycle through publication.

#![cfg(unix)]

use sha2::{Digest, Sha256};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem;
use std::path::{Path, PathBuf};

use crate::clients::tools::file_access::{EntryStat, ParentDirectory};

const STAGE_PREFIX: &str = ".cake-replace-";
const STAGE_ATTEMPTS: usize = 8;
const WRITE_CHUNK_BYTES: usize = 64 * 1024;
const HASH_BUFFER_BYTES: usize = 8 * 1024;

/// Replace `target` with `content` through a staged sibling and an atomic
/// rename, optionally creating missing parent directories under the retained
/// parent handle.
///
/// # Errors
///
/// Returns a model-visible diagnostic when the target is not a replaceable
/// regular file, when preparation fails, when the target or its parent changes
/// during preparation, or when publication fails. A failed preparation
/// attempts to remove its sibling; a cleanup failure is included in the
/// diagnostic.
pub(super) fn replace_file(
    target: &Path,
    content: &[u8],
    create_parents: bool,
) -> Result<(), String> {
    let parent = ParentDirectory::open_for_target(target, create_parents)?;
    let snapshot = TargetSnapshot::inspect(&parent)?;
    let mut stage = StageFile::create(parent, &snapshot)?;
    stage
        .write_and_publish(content, &snapshot)
        .map_err(|error| stage.failure_message(&error))
}

/// What the target looked like before staging began.
///
/// The variant is the revalidation policy as well as the recorded state:
/// `Missing` rejects a target that appears before publication, and `Existing`
/// must still match its identity and remain a regular file. `Existing` also
/// owns the permissions the staged file copies before publication.
enum TargetSnapshot {
    Missing,
    Existing {
        identity: FileIdentity,
        permissions: Permissions,
    },
}

impl TargetSnapshot {
    fn inspect(parent: &ParentDirectory) -> Result<Self, String> {
        let target = parent.target_path();
        match parent.stat_target() {
            Ok(stat) => existing_target_snapshot(parent, &stat),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(error) => Err(format!(
                "Failed to inspect file '{}': {error}",
                target.display()
            )),
        }
    }

    fn existing(metadata: &fs::Metadata) -> Self {
        Self::Existing {
            identity: FileIdentity::from_metadata(metadata),
            permissions: stage_permissions(metadata),
        }
    }

    fn permissions(&self) -> Option<Permissions> {
        match self {
            Self::Missing => None,
            Self::Existing { permissions, .. } => Some(permissions.clone()),
        }
    }

    fn revalidate(&self, parent: &ParentDirectory) -> io::Result<()> {
        parent.revalidate()?;
        let target = parent.target_path();
        match parent.stat_target() {
            Ok(stat) => self.validate_unchanged(target, &stat),
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.is_missing() => Ok(()),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!("failed to revalidate '{}': {error}", target.display()),
            )),
        }
    }

    const fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    fn validate_unchanged(&self, target: &Path, stat: &EntryStat) -> io::Result<()> {
        let Self::Existing { identity, .. } = self else {
            return Err(target_appeared(target));
        };
        if stat.is_symlink() || !stat.is_file() || !identity.matches_entry(stat) {
            return Err(io::Error::other(target_changed(target)));
        }
        Ok(())
    }
}

/// Identity of a directory entry, used to reject concurrent replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    nlink: u64,
    dev: u64,
    ino: u64,
    mode: u32,
}

impl FileIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        Self {
            len: metadata.len(),
            nlink: metadata.nlink(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            mode: metadata.permissions().mode() & 0o777,
        }
    }

    const fn from_entry(stat: &EntryStat) -> Self {
        Self {
            len: stat.size_bytes(),
            nlink: stat.hard_link_count(),
            dev: stat.device(),
            ino: stat.inode(),
            mode: stat.permissions_mode(),
        }
    }

    fn matches(self, metadata: &fs::Metadata) -> bool {
        self == Self::from_metadata(metadata)
    }

    fn matches_entry(self, stat: &EntryStat) -> bool {
        self == Self::from_entry(stat)
    }
}

/// A staged replacement that owns its temporary file until publication.
///
/// The state machine is `Created -> Open -> Sealed -> Published`. `Created`
/// holds an open handle before its identity is recorded; `Open` is the only
/// writable, verifiable, and revalidatable state; `Sealed` has closed the
/// handle and retains the identity so a failed rename can remove the
/// temporary file; `Published` is terminal. [`Drop`] removes the temporary
/// file from every non-`Published` state.
struct StageFile {
    parent: ParentDirectory,
    stage_name: String,
    stage_path: PathBuf,
    state: StageState,
}

enum StageState {
    Created(File),
    Open { file: File, identity: FileIdentity },
    Sealed { identity: FileIdentity },
    Published,
}

impl StageState {
    fn into_cleanup_identity(self) -> Option<FileIdentity> {
        match self {
            Self::Created(file) => file
                .metadata()
                .ok()
                .map(|metadata| FileIdentity::from_metadata(&metadata)),
            Self::Open { file, identity } => file.metadata().map_or(Some(identity), |metadata| {
                Some(FileIdentity::from_metadata(&metadata))
            }),
            Self::Sealed { identity } => Some(identity),
            Self::Published => None,
        }
    }
}

impl StageFile {
    fn create(parent: ParentDirectory, snapshot: &TargetSnapshot) -> Result<Self, String> {
        parent.revalidate().map_err(|error| error.to_string())?;
        let (stage_name, file) = create_stage(&parent)?;
        let stage_path = parent.parent_path().join(&stage_name);
        let mut stage = Self {
            parent,
            stage_name,
            stage_path,
            state: StageState::Created(file),
        };
        match stage.initialize(snapshot) {
            Ok(()) => Ok(stage),
            Err(error) => Err(stage.failure_message(&error)),
        }
    }

    fn initialize(&mut self, snapshot: &TargetSnapshot) -> io::Result<()> {
        let state = mem::replace(&mut self.state, StageState::Published);
        let StageState::Created(file) = state else {
            self.state = state;
            return Err(io::Error::other(
                "temporary replacement file is already initialized",
            ));
        };
        let identity = match file.metadata() {
            Ok(metadata) => FileIdentity::from_metadata(&metadata),
            Err(error) => {
                self.state = StageState::Created(file);
                return Err(error);
            },
        };
        self.state = StageState::Open { file, identity };
        if identity.nlink != 1 {
            return Err(io::Error::other(
                "temporary replacement file has more than one link",
            ));
        }
        snapshot
            .permissions()
            .map_or(Ok(()), |permissions| self.apply_permissions(permissions))
    }

    fn apply_permissions(&mut self, permissions: Permissions) -> io::Result<()> {
        let StageState::Open { file, identity } = &mut self.state else {
            return Err(io::Error::other("temporary replacement file is closed"));
        };
        file.set_permissions(permissions)?;
        *identity = FileIdentity::from_metadata(&file.metadata()?);
        Ok(())
    }

    fn write_and_publish(&mut self, content: &[u8], snapshot: &TargetSnapshot) -> io::Result<()> {
        let StageState::Open { file, identity } = &mut self.state else {
            return Err(io::Error::other("temporary replacement file is closed"));
        };
        write_and_verify(
            file,
            identity,
            content,
            &self.parent,
            &self.stage_name,
            &self.stage_path,
            snapshot,
        )?;
        self.publish()
    }

    fn publish(&mut self) -> io::Result<()> {
        let state = mem::replace(&mut self.state, StageState::Published);
        let StageState::Open { file, identity } = state else {
            self.state = state;
            return Err(io::Error::other("temporary replacement file is closed"));
        };
        drop(file);
        self.state = StageState::Sealed { identity };
        let target = self.parent.target_path();
        self.parent.revalidate().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("failed to publish '{}': {error}", target.display()),
            )
        })?;
        self.parent
            .rename_stage(&self.stage_name)
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("failed to publish '{}': {error}", target.display()),
                )
            })?;
        self.state = StageState::Published;
        Ok(())
    }

    fn failure_message(&mut self, error: &io::Error) -> String {
        self.cleanup().map_or_else(
            || error.to_string(),
            |residue| format!("{error}; {residue}"),
        )
    }

    fn cleanup(&mut self) -> Option<String> {
        if matches!(self.state, StageState::Published) {
            return None;
        }
        let identity = mem::replace(&mut self.state, StageState::Published).into_cleanup_identity();
        identity.map_or_else(
            || {
                Some(format!(
                    "temporary replacement file '{}' could not be identified for cleanup and was left in place",
                    self.stage_path.display()
                ))
            },
            |identity| {
                cleanup_stage(
                    &self.parent,
                    &self.stage_name,
                    &self.stage_path,
                    identity,
                )
            },
        )
    }
}

impl Drop for StageFile {
    fn drop(&mut self) {
        drop(self.cleanup());
    }
}

fn write_and_verify(
    file: &mut File,
    identity: &mut FileIdentity,
    content: &[u8],
    parent: &ParentDirectory,
    stage_name: &str,
    stage_path: &Path,
    snapshot: &TargetSnapshot,
) -> io::Result<()> {
    write_chunks(file, content)?;
    *identity = FileIdentity::from_metadata(&file.metadata()?);
    file.sync_all()?;
    verify_content(file, content, stage_path)?;
    snapshot.revalidate(parent)?;
    revalidate_open_stage(parent, stage_name, stage_path, *identity, file)?;
    verify_content(file, content, stage_path)?;
    revalidate_open_stage(parent, stage_name, stage_path, *identity, file)?;
    Ok(())
}

fn verify_content(file: &mut File, content: &[u8], path: &Path) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let actual = sha256_reader(file).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("failed to read back '{}': {error}", path.display()),
        )
    })?;
    if actual != sha256_bytes(content) {
        return Err(stage_changed(path));
    }
    Ok(())
}

fn revalidate_open_stage(
    parent: &ParentDirectory,
    stage_name: &str,
    path: &Path,
    expected: FileIdentity,
    file: &File,
) -> io::Result<()> {
    let entry = parent.stat_entry(stage_name).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "failed to revalidate temporary replacement '{}': {error}",
                path.display()
            ),
        )
    })?;
    if !entry.is_file() || !expected.matches_entry(&entry) {
        return Err(stage_changed(path));
    }

    let handle_metadata = file.metadata()?;
    if !expected.matches(&handle_metadata) || hard_link_count(&handle_metadata) != 1 {
        return Err(stage_changed(path));
    }
    Ok(())
}

fn existing_target_snapshot(
    parent: &ParentDirectory,
    stat: &EntryStat,
) -> Result<TargetSnapshot, String> {
    let target = parent.target_path();
    if stat.is_symlink() {
        return Err(format!(
            "Cannot replace '{}': the final path component is a symlink.",
            target.display()
        ));
    }
    if !stat.is_file() {
        return Err(format!(
            "Cannot replace '{}': the path is not a regular file.",
            target.display()
        ));
    }

    let links = stat.hard_link_count();
    if links > 1 {
        return Err(format!(
            "Cannot replace '{}': the file has {links} hard links. Replacing it would leave the other links pointing at the old contents.",
            target.display()
        ));
    }

    ensure_writable_mode(target, stat.permissions_mode())?;
    let opened = open_for_replacement(parent, stat)?;
    Ok(TargetSnapshot::existing(&opened))
}

fn ensure_writable_mode(target: &Path, mode: u32) -> Result<(), String> {
    if mode & 0o222 == 0 {
        return Err(format!(
            "Cannot replace '{}': the file has no write permission bits.",
            target.display()
        ));
    }
    Ok(())
}

fn open_for_replacement(
    parent: &ParentDirectory,
    stat: &EntryStat,
) -> Result<fs::Metadata, String> {
    let target = parent.target_path();
    let expected = FileIdentity::from_entry(stat);
    let opened = parent
        .open_regular_file_for_write()
        .map_err(|error| format!("Cannot replace '{}': {error}", target.display()))?;
    if !expected.matches(&opened.metadata) {
        return Err(target_changed(target));
    }
    Ok(opened.metadata)
}

fn create_stage(parent: &ParentDirectory) -> Result<(String, File), String> {
    let parent_display = target_parent_display(parent);
    for _ in 0..STAGE_ATTEMPTS {
        let stage_name = format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4().simple());
        match parent.create_new_file(&stage_name) {
            Ok(file) => return Ok((stage_name, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
            Err(error) => {
                return Err(format!(
                    "Cannot create a temporary replacement in '{}': {error}. The parent directory must be writable.",
                    parent_display.display()
                ));
            },
        }
    }

    Err(format!(
        "Cannot create a unique temporary replacement in '{}' after {STAGE_ATTEMPTS} attempts.",
        parent_display.display()
    ))
}

fn target_parent_display(parent: &ParentDirectory) -> &Path {
    parent
        .target_path()
        .parent()
        .unwrap_or_else(|| Path::new(""))
}

fn write_chunks(file: &mut File, content: &[u8]) -> io::Result<()> {
    let mut chunks = content.chunks(WRITE_CHUNK_BYTES);
    if let Some(first) = chunks.next() {
        file.write_all(first)?;
    }
    for chunk in chunks {
        file.write_all(chunk)?;
    }
    Ok(())
}

fn sha256_reader(file: &mut File) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; HASH_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    Ok(output)
}

fn sha256_bytes(content: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(content);
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn cleanup_stage(
    parent: &ParentDirectory,
    stage_name: &str,
    path: &Path,
    expected: FileIdentity,
) -> Option<String> {
    match parent.stat_entry(stage_name) {
        Ok(stat) if stat.is_file() && expected.matches_entry(&stat) => {
            remove_stage(parent, stage_name, path)
        },
        Ok(_) => Some(format!(
            "temporary replacement file '{}' was replaced and was left in place",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "temporary replacement file '{}' could not be inspected for cleanup: {error}",
            path.display()
        )),
    }
}

fn remove_stage(parent: &ParentDirectory, stage_name: &str, path: &Path) -> Option<String> {
    match parent.unlink_entry(stage_name) {
        Ok(()) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "temporary replacement file '{}' could not be removed: {error}",
            path.display()
        )),
    }
}

fn stage_changed(path: &Path) -> io::Error {
    io::Error::other(format!(
        "Temporary replacement file '{}' changed before publication; the target was left unchanged.",
        path.display()
    ))
}

fn target_changed(path: &Path) -> String {
    format!(
        "Target '{}' changed while the replacement was being prepared; retry the write.",
        path.display()
    )
}

fn target_appeared(path: &Path) -> io::Error {
    io::Error::other(format!(
        "Target '{}' appeared while the replacement was being prepared; retry the write.",
        path.display()
    ))
}

fn hard_link_count(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink()
}

fn stage_permissions(metadata: &fs::Metadata) -> Permissions {
    use std::os::unix::fs::PermissionsExt;
    Permissions::from_mode(metadata.permissions().mode() & 0o777)
}
