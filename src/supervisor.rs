//! Ownership and termination of trusted child processes.
//!
//! Hooks, gates, toolbox executables, MCP servers, and Bash sessions run
//! outside the Bash tool's OS sandbox with Cake's ambient authority. They
//! share one spawn policy (an owned process group), one group-signal
//! implementation, one bounded termination sequence, and one capped stream
//! reader, so every trusted child is torn down the same way.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// Size of one read from a supervised child's pipe.
const STREAM_CHUNK_BYTES: usize = 8 * 1024;

/// Bound for reaping a direct child after a forceful group kill.
///
/// `SIGKILL` cannot be blocked, but a child parked in uninterruptible I/O
/// (a stuck network mount, a wedged block device) is not reaped until that
/// I/O returns, so the reap stays bounded and one stuck extension cannot
/// outlive its caller's deadline.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// One signal sent to a supervised child's process group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSignal {
    /// Cooperative termination, so a well-behaved child can clean up.
    Terminate,
    /// Unconditional termination of every group member.
    Kill,
}

/// Handle to the process group a supervised child leads.
///
/// On Unix the child is spawned with `process_group(0)`, so its process group
/// ID equals the PID captured while it was alive. A negative PID in `kill(2)`
/// targets that whole group, reaching descendants the direct child left
/// behind. On other platforms the handle is inert; callers terminate the
/// direct child through [`SupervisedChild`].
#[derive(Clone, Copy, Debug)]
pub struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    #[must_use]
    pub const fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    /// Signal every process in the group.
    ///
    /// On non-Unix platforms this is a no-op; callers terminate the direct
    /// child through [`SupervisedChild`] instead.
    pub fn signal(self, signal: GroupSignal) {
        #[cfg(unix)]
        {
            let Some(pid) = self.0 else {
                return;
            };
            let signal = match signal {
                GroupSignal::Terminate => libc::SIGTERM,
                GroupSignal::Kill => libc::SIGKILL,
            };
            #[expect(
                unsafe_code,
                reason = "libc::kill requires unsafe; see SAFETY comment below"
            )]
            // SAFETY: pid was obtained from `Child::id()` at a point when the
            // child was still alive, and the child's process group ID equals
            // its PID because `SupervisedChild::spawn` calls
            // `process_group(0)` on Unix. A negative PID in `kill(2)` targets
            // every process in the group |pid|, which is exactly what the
            // supervisor needs to reach descendant pipelines and background
            // jobs. The cast from u32 to i32 is safe because PIDs fit in i32
            // on all supported Unix targets.
            unsafe {
                libc::kill(-(pid as libc::pid_t), signal);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (self.0, signal);
        }
    }
}

/// RAII guard that kills a process group on drop unless defused.
///
/// Used when a caller must keep only a handle to the group, not the child
/// itself --- for example a registry that must kill a session's group when
/// the whole registry is dropped.
#[derive(Debug)]
pub struct GroupGuard {
    group: ProcessGroup,
    armed: bool,
}

impl GroupGuard {
    #[must_use]
    pub const fn new(group: ProcessGroup) -> Self {
        Self { group, armed: true }
    }

    /// Prevent the guard from killing the process group on drop.
    pub const fn defuse(&mut self) {
        self.armed = false;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.group.signal(GroupSignal::Kill);
        }
    }
}

/// A trusted child spawned in its own process group, killed on drop unless
/// defused or explicitly terminated.
///
/// Spawning sets `kill_on_drop(true)` and, on Unix, `process_group(0)`.
/// [`defuse`](Self::defuse) is for children that completed normally and whose
/// remaining group members should be left alone. A child left armed is killed
/// on drop; [`kill_now`](Self::kill_now) and
/// [`terminate`](Self::terminate) disarm it after signalling the group.
#[derive(Debug)]
pub struct SupervisedChild {
    child: Child,
    group: ProcessGroup,
    armed: bool,
}

impl SupervisedChild {
    /// Spawn `command` in its own process group with `kill_on_drop` set.
    ///
    /// # Errors
    ///
    /// Returns the spawn error from [`Command::spawn`].
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.as_std_mut().process_group(0);
        }
        let child = command.spawn()?;
        let group = ProcessGroup::new(child.id());
        Ok(Self {
            child,
            group,
            armed: true,
        })
    }

    /// Handle to the process group captured at spawn.
    #[must_use]
    pub const fn group(&self) -> ProcessGroup {
        self.group
    }

    #[must_use]
    pub const fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    #[must_use]
    pub const fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    #[must_use]
    pub const fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// Send `SIGKILL` to the direct child and wait for it to be reaped.
    pub async fn kill_and_wait(&mut self) -> io::Result<()> {
        self.child.kill().await
    }

    /// Prevent the drop guard from killing the process group.
    pub const fn defuse(&mut self) {
        self.armed = false;
    }

    /// Defuse only when the direct child completed.
    pub const fn defuse_if_completed(&mut self, completed: bool) {
        if completed {
            self.defuse();
        }
    }

    /// Kill the whole group now and start terminating the direct child.
    ///
    /// Asynchronous reaping is the caller's job; drop and
    /// [`terminate`](Self::terminate) both leave the direct child to their own
    /// bounded wait. The child is disarmed because the group has already been
    /// signalled.
    pub fn kill_now(&mut self) {
        self.group.signal(GroupSignal::Kill);
        drop(self.child.start_kill());
        self.armed = false;
    }

    /// Terminate the group cooperatively, then forcefully.
    ///
    /// On Unix `SIGTERM` is sent to the whole group so a well-behaved child
    /// can run its cleanup handler. After waiting up to `grace` for the direct
    /// child, `SIGKILL` reaches any descendant that ignored the cooperative
    /// signal --- including when the direct child itself exited during the
    /// grace window --- and the child is reaped under `reap`. Both phases are
    /// bounded. On other platforms the direct child is killed instead. The
    /// child is disarmed after the forceful phase.
    pub async fn terminate(&mut self, grace: Duration, reap: Duration) {
        #[cfg(unix)]
        self.group.signal(GroupSignal::Terminate);
        #[cfg(not(unix))]
        drop(self.child.start_kill());
        drop(timeout(grace, self.child.wait()).await);
        self.group.signal(GroupSignal::Kill);
        drop(timeout(reap, self.child.wait()).await);
        self.armed = false;
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        if self.armed {
            self.kill_now();
        }
    }
}

/// Write `bytes` to a child's stdin from a detached task, then close it.
///
/// A child that never reads stdin cannot block the caller. Write errors are
/// ignored because the exit status is authoritative and the enclosing
/// deadline bounds the writer.
pub fn write_stdin_detached(stdin: Option<ChildStdin>, bytes: Vec<u8>) {
    let Some(mut stdin) = stdin else {
        return;
    };
    tokio::spawn(async move {
        _ = stdin.write_all(&bytes).await;
        _ = stdin.shutdown().await;
    });
}

/// How a capped reader treats bytes beyond its cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// Keep reading to EOF so the caller can report the omitted byte count.
    Drain,
    /// Return as soon as the cap is crossed.
    Stop,
}

/// One stream's captured prefix and total byte count.
#[derive(Debug, Default)]
pub struct CapturedStream {
    /// Bytes kept: the first `cap` bytes, or one read chunk past the cap in
    /// [`Overflow::Stop`] mode.
    pub bytes: Vec<u8>,
    /// Every byte read, including bytes beyond the cap.
    pub total: usize,
    /// True when the stream produced more bytes than the cap.
    pub capped: bool,
}

impl CapturedStream {
    /// Append one chunk. Returns true when the stream crossed its cap.
    ///
    /// `Overflow::Drain` keeps at most `cap` bytes and counts the rest;
    /// `Overflow::Stop` keeps the whole crossing chunk so the caller can
    /// distinguish "at the cap" from "over the cap", at most one read
    /// chunk beyond the bound.
    fn push(&mut self, chunk: &[u8], cap: Option<usize>, overflow: Overflow) -> bool {
        self.total = self.total.saturating_add(chunk.len());
        let Some(cap) = cap else {
            self.bytes.extend_from_slice(chunk);
            return false;
        };
        if overflow == Overflow::Stop {
            self.bytes.extend_from_slice(chunk);
            if self.bytes.len() > cap {
                self.capped = true;
                return true;
            }
            return false;
        }
        let room = cap.saturating_sub(self.bytes.len());
        let keep = chunk.len().min(room);
        self.bytes.extend_from_slice(&chunk[..keep]);
        if keep < chunk.len() {
            self.capped = true;
            return true;
        }
        false
    }
}

/// Both streams captured from one supervised child.
#[derive(Debug, Default)]
pub struct CapturedStreams {
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
}

/// Read a child's stdout and stderr concurrently with hard memory caps.
///
/// `stdout_overflow` decides whether crossing the stdout cap returns early or
/// keeps draining to EOF. stderr always drains to EOF so the child cannot
/// block on a full pipe, but only its first `stderr_cap` bytes are kept.
/// `None` caps leave a stream unbounded.
///
/// # Errors
///
/// Returns the first read error from either pipe.
pub async fn read_streams_capped<O, E>(
    stdout: Option<O>,
    stderr: Option<E>,
    stdout_cap: Option<usize>,
    stderr_cap: Option<usize>,
    stdout_overflow: Overflow,
) -> io::Result<CapturedStreams>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
{
    let mut stdout = stdout;
    let mut stderr = stderr;
    let mut captured = CapturedStreams::default();
    let mut stdout_open = stdout.is_some();
    let mut stderr_open = stderr.is_some();
    let mut stdout_buf = vec![0_u8; STREAM_CHUNK_BYTES];
    let mut stderr_buf = vec![0_u8; STREAM_CHUNK_BYTES];
    while stdout_open || stderr_open {
        tokio::select! {
            read = read_chunk(stdout.as_mut(), &mut stdout_buf), if stdout_open => {
                match read? {
                    None => stdout_open = false,
                    Some(read) => {
                        if captured.stdout.push(&stdout_buf[..read], stdout_cap, stdout_overflow)
                            && stdout_overflow == Overflow::Stop
                        {
                            return Ok(captured);
                        }
                    },
                }
            }
            read = read_chunk(stderr.as_mut(), &mut stderr_buf), if stderr_open => {
                match read? {
                    None => stderr_open = false,
                    Some(read) => {
                        captured
                            .stderr
                            .push(&stderr_buf[..read], stderr_cap, Overflow::Drain);
                    },
                }
            }
        }
    }
    Ok(captured)
}

async fn read_chunk<R: AsyncRead + Unpin>(
    stream: Option<&mut R>,
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    let Some(stream) = stream else {
        return Ok(None);
    };
    let read = stream.read(buffer).await?;
    Ok((read > 0).then_some(read))
}
