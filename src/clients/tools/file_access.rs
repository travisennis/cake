//! Shared filesystem object validation and descriptor-relative safe operations.

use std::fs::{File, Metadata};
use std::io;
#[cfg(unix)]
use std::io::Read as _;
use std::path::Path;

#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::{
    ffi::{CString, OsStr, OsString},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
    os::unix::fs::MetadataExt,
};

/// A descriptor whose opened object passed an `fstat` regular-file check.
pub(super) struct RegularFile {
    pub(super) file: File,
    pub(super) metadata: Metadata,
}

#[cfg(unix)]
impl RegularFile {
    pub(super) fn read_utf8_bounded(&self, max_bytes: u64) -> Result<String, String> {
        if self.metadata.len() > max_bytes {
            return Err(format!("file exceeds {max_bytes} bytes"));
        }
        let capacity = usize::try_from(self.metadata.len()).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        let mut reader = (&self.file).take(max_bytes.saturating_add(1));
        reader
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read failed: {error}"))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
            return Err(format!("file exceeds {max_bytes} bytes"));
        }
        if bytes.contains(&0) {
            return Err("file contains a NUL byte".to_string());
        }
        String::from_utf8(bytes)
            .map_err(|error| format!("file is not valid UTF-8: {}", error.utf8_error()))
    }
}

/// A real directory held open by descriptor for named metadata reads.
#[cfg(unix)]
pub(super) struct RealDirectory {
    directory: File,
}

#[cfg(unix)]
impl RealDirectory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let directory = open_directory_without_symlinks(path, false)?;
        Ok(Self { directory })
    }

    pub(super) fn open_subdirectory(&self, name: &str) -> io::Result<Self> {
        let name = str_cstring(name)?;
        let directory = open_directory_at(&self.directory, &name)?;
        Ok(Self { directory })
    }

    pub(super) fn require_regular_file(&self, name: &str) -> io::Result<()> {
        self.open_regular_file(name).map(|_| ())
    }

    pub(super) fn read_utf8_bounded(&self, name: &str, max_bytes: u64) -> Result<String, String> {
        let file = self
            .open_regular_file(name)
            .map_err(|error| format!("{name} could not be opened as a regular file: {error}"))?;
        file.read_utf8_bounded(max_bytes)
    }

    fn open_regular_file(&self, name: &str) -> io::Result<RegularFile> {
        let name = str_cstring(name)?;
        let file = open_at_no_follow(&self.directory, &name, libc::O_RDONLY)?;
        let metadata = file.metadata()?;
        if metadata.is_file() {
            Ok(RegularFile { file, metadata })
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "entry is not a regular file",
            ))
        }
    }
}

/// Open an existing regular file by walking its canonical absolute path one
/// component at a time with `openat`, rejecting symlinks and non-blocking
/// special files before returning the descriptor and its `fstat` metadata.
///
/// `Read`, `ReadImage`, `Edit`, script observation, and prompt image sources
/// read only from the returned descriptor, so replacing a validated path with
/// a FIFO cannot block the open and replacing an ancestor with a symlink
/// cannot redirect the read.
pub(super) fn open_regular_file(path: &Path) -> Result<RegularFile, String> {
    let file = open_without_symlinks(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            format!("Path not found: {}", path.display())
        } else {
            format!("Failed to access file '{}': {error}", path.display())
        }
    })?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("Failed to access file '{}': {error}", path.display()))?;

    if metadata.is_file() {
        Ok(RegularFile { file, metadata })
    } else if metadata.is_dir() {
        Err(format!(
            "Path is a directory, not a file: {}",
            path.display()
        ))
    } else {
        Err(format!(
            "Path is not a regular file: {} (only regular files can be read)",
            path.display()
        ))
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Regular,
    Symlink,
    Directory,
    Other,
}

/// Metadata for a directory entry read without following a final symlink.
#[cfg(unix)]
pub(super) struct EntryStat {
    kind: EntryKind,
    size_bytes: u64,
    nlink: u64,
    mode: u32,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl EntryStat {
    pub(super) const fn is_file(&self) -> bool {
        matches!(self.kind, EntryKind::Regular)
    }

    pub(super) const fn is_symlink(&self) -> bool {
        matches!(self.kind, EntryKind::Symlink)
    }

    pub(super) const fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub(super) const fn hard_link_count(&self) -> u64 {
        self.nlink
    }

    pub(super) const fn permissions_mode(&self) -> u32 {
        self.mode
    }

    pub(super) const fn device(&self) -> u64 {
        self.dev
    }

    pub(super) const fn inode(&self) -> u64 {
        self.ino
    }
}

/// A target's parent directory held open by descriptor, together with its
/// path and device/inode identity for revalidation.
#[cfg(unix)]
pub(super) struct ParentDirectory {
    target_path: PathBuf,
    parent_path: PathBuf,
    target_name: OsString,
    directory: File,
    identity: DirectoryIdentity,
}

#[cfg(unix)]
impl ParentDirectory {
    pub(super) fn open_for_target(target: &Path, create_parents: bool) -> Result<Self, String> {
        Self::open_for_target_unix(target, create_parents)
    }

    pub(super) fn target_path(&self) -> &Path {
        &self.target_path
    }

    pub(super) fn parent_path(&self) -> &Path {
        &self.parent_path
    }

    pub(super) fn revalidate(&self) -> io::Result<()> {
        self.revalidate_path()
    }

    pub(super) fn stat_target(&self) -> io::Result<EntryStat> {
        self.stat_entry_os(&self.target_name)
    }

    pub(super) fn stat_entry(&self, name: &str) -> io::Result<EntryStat> {
        self.stat_entry_os(OsStr::new(name))
    }

    pub(super) fn open_regular_file_for_write(&self) -> io::Result<RegularFile> {
        self.open_target_for_write()
    }

    pub(super) fn open_regular_file_for_read(&self) -> io::Result<RegularFile> {
        self.open_target_as_regular(libc::O_RDONLY)
    }

    pub(super) fn create_new_file(&self, name: &str) -> io::Result<File> {
        self.create_entry(name)
    }

    pub(super) fn rename_stage(&self, stage_name: &str) -> io::Result<()> {
        self.rename_entry(stage_name)
    }

    pub(super) fn unlink_entry(&self, name: &str) -> io::Result<()> {
        self.unlink_entry_unix(name)
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirectoryIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl ParentDirectory {
    fn open_for_target_unix(target: &Path, create_parents: bool) -> Result<Self, String> {
        let (parent_path, target_name) = split_target_path(target)?;
        let directory =
            open_directory_without_symlinks(&parent_path, create_parents).map_err(|error| {
                if create_parents {
                    format!(
                        "Failed to prepare parent directory '{}': {error}",
                        parent_path.display()
                    )
                } else {
                    format!(
                        "Parent directory not found or inaccessible '{}': {error}",
                        parent_path.display()
                    )
                }
            })?;
        let identity = directory_identity(&directory).map_err(|error| {
            format!(
                "Failed to inspect parent directory '{}': {error}",
                parent_path.display()
            )
        })?;
        let parent = Self {
            target_path: target.to_path_buf(),
            parent_path,
            target_name,
            directory,
            identity,
        };
        parent
            .revalidate_path()
            .map_err(|error| error.to_string())?;
        Ok(parent)
    }

    fn revalidate_path(&self) -> io::Result<()> {
        let reopened =
            open_directory_without_symlinks(&self.parent_path, false).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Parent directory '{}' changed while the replacement was being prepared: {error}",
                        self.parent_path.display()
                    ),
                )
            })?;
        if directory_identity(&reopened)? != self.identity {
            return Err(io::Error::other(format!(
                "Parent directory '{}' changed while the replacement was being prepared; retry the write.",
                self.parent_path.display()
            )));
        }
        Ok(())
    }

    fn stat_entry_os(&self, name: &OsStr) -> io::Result<EntryStat> {
        let name = os_str_cstring(name)?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `self.directory` owns a live directory descriptor, `name` is
        // NUL-terminated, and successful `fstatat` initializes one `stat`.
        let result = unsafe {
            libc::fstatat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful `fstatat` above initialized `stat`.
        let stat = unsafe { stat.assume_init() };
        Ok(entry_stat(&stat))
    }

    fn open_target_for_write(&self) -> io::Result<RegularFile> {
        self.open_target_as_regular(libc::O_WRONLY)
    }

    fn open_target_as_regular(&self, access: libc::c_int) -> io::Result<RegularFile> {
        let name = os_str_cstring(&self.target_name)?;
        let file = open_at_no_follow(&self.directory, &name, access)?;
        let metadata = file.metadata()?;
        if metadata.is_file() {
            Ok(RegularFile { file, metadata })
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ))
        }
    }

    fn create_entry(&self, name: &str) -> io::Result<File> {
        let name = str_cstring(name)?;
        let flags = libc::O_RDWR
            | libc::O_CREAT
            | libc::O_EXCL
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK;
        // SAFETY: `self.directory` owns a live directory descriptor, `name` is
        // NUL-terminated, and `O_CREAT` supplies the required mode argument.
        let fd = unsafe { libc::openat(self.directory.as_raw_fd(), name.as_ptr(), flags, 0o666) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful `openat` returned a new, uniquely owned
        // descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn rename_entry(&self, stage_name: &str) -> io::Result<()> {
        let stage_name = str_cstring(stage_name)?;
        let target_name = os_str_cstring(&self.target_name)?;
        // SAFETY: `self.directory` owns a live directory descriptor and both
        // names are NUL-terminated.
        let result = unsafe {
            libc::renameat(
                self.directory.as_raw_fd(),
                stage_name.as_ptr(),
                self.directory.as_raw_fd(),
                target_name.as_ptr(),
            )
        };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlink_entry_unix(&self, name: &str) -> io::Result<()> {
        let name = str_cstring(name)?;
        // SAFETY: `self.directory` owns a live directory descriptor and `name`
        // is NUL-terminated.
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
fn split_target_path(target: &Path) -> Result<(PathBuf, OsString), String> {
    let absolute = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| format!("Cannot resolve '{}': {error}", target.display()))?
            .join(target)
    };
    let mut components = absolute.components();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return Err(format!(
            "Cannot replace '{}': the path is not absolute.",
            target.display()
        ));
    }
    let mut names = Vec::new();
    for component in components {
        let std::path::Component::Normal(name) = component else {
            return Err(format!(
                "Cannot replace '{}': the path is not canonical.",
                target.display()
            ));
        };
        names.push(name.to_os_string());
    }
    let Some(target_name) = names.pop() else {
        return Err(format!(
            "Cannot replace '{}': the path is not a regular file.",
            target.display()
        ));
    };
    let mut parent_path = PathBuf::from("/");
    for name in names {
        parent_path.push(name);
    }
    Ok((parent_path, target_name))
}

#[cfg(all(unix, target_os = "linux"))]
const SEARCH_DIRECTORY_ACCESS: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;
#[cfg(all(unix, target_os = "macos"))]
const SEARCH_DIRECTORY_ACCESS: libc::c_int = libc::O_SEARCH | libc::O_DIRECTORY;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const SEARCH_DIRECTORY_ACCESS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

/// Open a directory for searching without requiring directory listing access.
#[cfg(unix)]
fn open_directory_at(directory: &File, name: &CString) -> io::Result<File> {
    let next = open_at_no_follow(directory, name, SEARCH_DIRECTORY_ACCESS)?;
    ensure_directory(next)
}

/// Open `/` with the same search-only access used for walked components.
#[cfg(unix)]
fn open_root_directory() -> io::Result<File> {
    let root = os_str_cstring(OsStr::new("/"))?;
    let directory = open_at_fd(libc::AT_FDCWD, &root, SEARCH_DIRECTORY_ACCESS)?;
    ensure_directory(directory)
}

/// Reject a search-only descriptor that resolved to a symlink or non-directory.
#[cfg(unix)]
fn ensure_directory(directory: File) -> io::Result<File> {
    if directory.metadata()?.is_dir() {
        Ok(directory)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component is not a directory",
        ))
    }
}

#[cfg(unix)]
fn open_directory_without_symlinks(path: &Path, create_missing: bool) -> io::Result<File> {
    let relative = path.strip_prefix("/").map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("safe directory opens require a canonical absolute path: {error}"),
        )
    })?;
    let mut directory = open_root_directory()?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "safe directory opens require a canonical absolute path",
            ));
        };
        let name = os_str_cstring(name)?;
        let next = match open_directory_at(&directory, &name) {
            Ok(next) => next,
            Err(error) if error.kind() == io::ErrorKind::NotFound && create_missing => {
                create_directory_at(&directory, &name)?
            },
            Err(error) => return Err(error),
        };
        directory = next;
    }
    Ok(directory)
}

#[cfg(unix)]
fn create_directory_at(directory: &File, name: &CString) -> io::Result<File> {
    // SAFETY: `directory` owns a live descriptor and `name` is NUL-terminated.
    let created = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o777) };
    if created < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    open_directory_at(directory, name)
}

#[cfg(unix)]
fn directory_identity(directory: &File) -> io::Result<DirectoryIdentity> {
    let metadata = directory.metadata()?;
    Ok(DirectoryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

#[cfg(unix)]
fn entry_stat(stat: &libc::stat) -> EntryStat {
    let mode = integer_to_u32(stat.st_mode);
    let file_type = mode & integer_to_u32(libc::S_IFMT);
    let kind = if file_type == integer_to_u32(libc::S_IFREG) {
        EntryKind::Regular
    } else if file_type == integer_to_u32(libc::S_IFLNK) {
        EntryKind::Symlink
    } else if file_type == integer_to_u32(libc::S_IFDIR) {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    EntryStat {
        kind,
        size_bytes: integer_to_u64(stat.st_size),
        nlink: integer_to_u64(stat.st_nlink),
        mode: mode & 0o777,
        dev: integer_to_u64(stat.st_dev),
        ino: integer_to_u64(stat.st_ino),
    }
}

#[cfg(unix)]
fn integer_to_u32<T: Into<u32>>(value: T) -> u32 {
    value.into()
}

#[cfg(unix)]
fn integer_to_u64<T: TryInto<u64>>(value: T) -> u64 {
    value.try_into().unwrap_or_default()
}

#[cfg(unix)]
fn open_without_symlinks(path: &Path) -> io::Result<File> {
    let relative = path.strip_prefix("/").map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("safe file opens require a canonical absolute path: {error}"),
        )
    })?;
    let mut directory = open_root_directory()?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "safe file opens require a canonical absolute path",
            ));
        };
        let name = os_str_cstring(name)?;
        directory = if components.peek().is_some() {
            open_directory_at(&directory, &name)?
        } else {
            open_at_no_follow(&directory, &name, libc::O_RDONLY)?
        };
    }
    Ok(directory)
}

#[cfg(unix)]
fn open_at_no_follow(directory: &File, name: &CString, access: libc::c_int) -> io::Result<File> {
    open_at_fd(directory.as_raw_fd(), name, access)
}

#[cfg(unix)]
fn open_at_fd(directory_fd: libc::c_int, name: &CString, access: libc::c_int) -> io::Result<File> {
    let flags = access | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: `directory_fd` is a live directory descriptor or `AT_FDCWD`,
    // `name` is NUL-terminated, and no creation flag is set, so openat does
    // not require a mode.
    let fd = unsafe { libc::openat(directory_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returns a new, uniquely owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn os_str_cstring(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("safe file path contains a NUL byte: {error}"),
        )
    })
}

#[cfg(unix)]
fn str_cstring(name: &str) -> io::Result<CString> {
    os_str_cstring(OsStr::new(name))
}

#[cfg(not(unix))]
fn open_without_symlinks(_path: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "safe file opens require a supported Unix platform",
    ))
}
