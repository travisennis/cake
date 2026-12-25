//! Linux sandbox implementation using Landlock LSM
//!
//! Landlock is a Linux Security Module available since kernel 5.13 that
//! allows unprivileged processes to sandbox themselves.
//!
//! This implementation prepares a Landlock ruleset before spawning, then uses
//! `CommandExt::pre_exec` only to restrict the child process after `fork()` and
//! before `exec()`.

use crate::clients::tools::sandbox::{BoundPath, SandboxConfig, SandboxStrategy};
use std::os::fd::AsFd;
use std::path::PathBuf;

#[derive(Debug, PartialEq, Eq)]
enum EnforcementFailure {
    PartiallyEnforced,
    NotEnforced,
}

/// Device paths that receive read, write, and ioctl access in addition to the
/// read/execute `/dev` rule.
///
/// Landlock cannot express macOS's device and PTY pattern rules, so each
/// existing path gets a literal file or directory rule. `/dev/stdout`,
/// `/dev/stderr`, and `/dev/fd` resolve to descriptors the process already
/// holds; they are not separate filesystem grants here.
const WRITABLE_DEVICE_PATHS: &[&str] = &["/dev/null", "/dev/tty", "/dev/ptmx", "/dev/pts"];

/// Bind descriptors for the existing standard writable device paths.
pub(super) fn bound_writable_devices() -> Vec<BoundPath> {
    use std::os::unix::fs::FileTypeExt;

    let paths: Vec<PathBuf> = WRITABLE_DEVICE_PATHS
        .iter()
        .map(|path| PathBuf::from(*path))
        .filter(|path| {
            path.metadata().is_ok_and(|metadata| {
                let file_type = metadata.file_type();
                file_type.is_file()
                    || file_type.is_char_device()
                    || file_type.is_block_device()
                    || file_type.is_dir()
            })
        })
        .collect();
    super::bind_existing_paths(&paths)
}

/// Linux sandbox strategy using Landlock LSM
#[derive(Debug, Clone, Copy)]
pub struct LandlockSandbox;

impl LandlockSandbox {
    fn enforce_full_ruleset(status: &landlock::RulesetStatus) -> Result<(), EnforcementFailure> {
        match status {
            landlock::RulesetStatus::FullyEnforced => Ok(()),
            landlock::RulesetStatus::PartiallyEnforced => {
                Err(EnforcementFailure::PartiallyEnforced)
            },
            landlock::RulesetStatus::NotEnforced => Err(EnforcementFailure::NotEnforced),
        }
    }

    /// Create and populate the ruleset in the parent process from the grant
    /// descriptors retained when the grants were validated.
    fn prepare_ruleset(config: &SandboxConfig) -> Result<landlock::RulesetCreated, String> {
        use landlock::{ABI, Access, AccessFs, Ruleset, RulesetAttr};

        let abi = ABI::V5;

        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(|e| format!("Failed to configure ruleset access: {e}"))?
            .create()
            .map_err(|e| format!("Failed to create Landlock ruleset: {e}"))?;

        let rw_access = AccessFs::from_all(abi);
        for bound in &config.bound.writable {
            ruleset = Self::add_bound_rule(ruleset, bound, rw_access, abi, "rw")?;
        }

        let device_access = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev;
        for bound in &config.bound.writable_devices {
            ruleset = Self::add_bound_rule(ruleset, bound, device_access, abi, "device")?;
        }

        let read_execute_access = AccessFs::ReadFile | AccessFs::ReadDir | AccessFs::Execute;
        for bound in &config.bound.read_execute {
            ruleset =
                Self::add_bound_rule(ruleset, bound, read_execute_access, abi, "read-and-execute")?;
        }

        Ok(ruleset)
    }

    fn add_bound_rule(
        ruleset: landlock::RulesetCreated,
        bound: &BoundPath,
        access: landlock::BitFlags<landlock::AccessFs>,
        abi: landlock::ABI,
        kind: &str,
    ) -> Result<landlock::RulesetCreated, String> {
        use landlock::{AccessFs, RulesetCreatedAttr};

        let is_directory = bound
            .handle
            .metadata()
            .map_err(|error| {
                format!(
                    "Failed to inspect {kind} rule for {}: {error}",
                    bound.path.display()
                )
            })?
            .is_dir();
        let access = if is_directory {
            access
        } else {
            access & AccessFs::from_file(abi)
        };
        let rule = landlock::PathBeneath::new(bound.handle.as_fd(), access);
        ruleset.add_rule(rule).map_err(|error| {
            format!(
                "Failed to add {kind} rule for {}: {error}",
                bound.path.display()
            )
        })
    }

    /// Restrict the post-fork child without allocation or filesystem discovery.
    fn restrict_child(ruleset: landlock::RulesetCreated) -> Result<(), std::io::Error> {
        let status = ruleset.restrict_self().map_err(|error| {
            let errno = landlock::Errno::from(error);
            std::io::Error::from_raw_os_error(*errno)
        })?;

        Self::enforce_full_ruleset(&status.ruleset)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
    }
}

impl SandboxStrategy for LandlockSandbox {
    fn apply(
        &self,
        command: &mut tokio::process::Command,
        config: &SandboxConfig,
    ) -> Result<(), String> {
        let mut ruleset = Some(Self::prepare_ruleset(config)?);
        // SAFETY: all path lookup, allocation, error formatting, ruleset
        // creation, and rule insertion happened above in the parent. After
        // fork, this closure only moves the inherited ruleset value, performs
        // the Landlock crate's no_new_privs and restrict_self syscalls, maps
        // failures to errno-backed io::Errors, and closes the ruleset FD.
        // Those operations neither allocate nor acquire process-global locks.
        unsafe {
            command.pre_exec(move || {
                let Some(ruleset) = ruleset.take() else {
                    return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
                };
                Self::restrict_child(ruleset)
            });
        }

        Ok(())
    }
}
