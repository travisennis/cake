//! Owner-only permissions for Cake's session storage.
//!
//! Session transcripts can contain prompts, tool output, and paths, so Cake
//! creates its data and sessions directories `0700` and session files `0600`.
//! Each mode is applied explicitly instead of inheriting the process umask.
//! Path checks still apply on every platform; mode enforcement is Unix-only.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// Owner-only mode for Cake's data and sessions directories.
pub const OWNER_ONLY_DIR_MODE: u32 = 0o700;

/// Owner-only mode for session files.
pub const OWNER_ONLY_FILE_MODE: u32 = 0o600;

/// Create `path` and its missing parents, leaving the final directory `0700`.
///
/// The explicit set-permissions call makes the final mode independent of the
/// process umask. A umask can only remove bits, so the required owner bits are
/// restored after creation.
pub fn create_dir_all_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;

        fs::DirBuilder::new()
            .recursive(true)
            .mode(OWNER_ONLY_DIR_MODE)
            .create(path)?;
        set_dir_owner_only(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

/// Set an owned directory to `0700`, including one just created under an
/// unusual umask.
pub fn set_dir_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(path, fs::Permissions::from_mode(OWNER_ONLY_DIR_MODE))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Remove group and other access from an existing directory.
///
/// A narrower mode is left alone rather than broadened: the store must never
/// grant access it did not already have, and a deliberately unreadable sessions
/// directory must stay unreadable so listing can report it.
pub fn tighten_dir_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        if fs::metadata(path)?.permissions().mode().trailing_zeros() >= 6 {
            return Ok(());
        }
        set_dir_owner_only(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Tighten an open session file to `0600` before it is written.
pub fn set_file_owner_only(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        if file.metadata()?.permissions().mode() & 0o777 == OWNER_ONLY_FILE_MODE {
            return Ok(());
        }
        file.set_permissions(fs::Permissions::from_mode(OWNER_ONLY_FILE_MODE))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically replace `path` with `bytes` through an owner-only sibling.
///
/// The write is durable and invisible under the destination name until it
/// completes: the temporary file is created `0600`, written, synced, and
/// renamed. A failure removes the temporary file and leaves an existing
/// destination untouched. The parent directory must already exist.
pub fn write_atomic_owner_only(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the destination path has no parent directory",
        )
    })?;
    let file_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("file");
    let temp = parent.join(format!(
        ".{file_name}.{}.{}.{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos()),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        apply_session_options(&mut options);
        let mut file = options.open(&temp)?;
        set_file_owner_only(&file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        drop(fs::remove_file(&temp));
    }
    result
}

/// Apply the session-file creation mode and refuse to follow a final symlink.
///
/// On Unix, `O_NOFOLLOW` rejects a substituted symlink and `O_NONBLOCK`
/// lets callers inspect a substituted FIFO without waiting for a peer.
pub fn apply_session_options(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options
            .mode(OWNER_ONLY_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        let _ = options;
    }
}
