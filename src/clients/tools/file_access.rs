//! Shared filesystem object validation and descriptor-based safe opens.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

#[cfg(unix)]
use std::{
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::ffi::OsStrExt,
};

/// A descriptor whose opened object passed an `fstat` regular-file check.
pub(super) struct RegularFile {
    pub(super) file: File,
    pub(super) metadata: Metadata,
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
    let file = open_without_symlinks(path, false).map_err(|error| {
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

/// Open an existing regular file for writing through the same no-follow,
/// non-blocking path walk used by read tools, validating the object from the
/// returned descriptor before replacement inspects its identity.
pub(super) fn open_regular_file_for_write(path: &Path) -> io::Result<RegularFile> {
    let file = open_without_symlinks(path, true)?;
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

#[cfg(unix)]
fn open_without_symlinks(path: &Path, write: bool) -> io::Result<File> {
    let relative = path.strip_prefix("/").map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("safe file opens require a canonical absolute path: {error}"),
        )
    })?;
    let mut directory = File::open("/")?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "safe file opens require a canonical absolute path",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("safe file path contains a NUL byte: {error}"),
            )
        })?;
        let access = if components.peek().is_some() {
            libc::O_RDONLY | libc::O_DIRECTORY
        } else if write {
            libc::O_WRONLY
        } else {
            libc::O_RDONLY
        };
        let flags = access | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        // SAFETY: `directory` owns a live descriptor, `name` is NUL-terminated,
        // and no creation flag is set, so openat does not require a mode.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful openat returns a new, uniquely owned descriptor.
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}

#[cfg(not(unix))]
fn open_without_symlinks(_path: &Path, _write: bool) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "safe file opens require a supported Unix platform",
    ))
}
