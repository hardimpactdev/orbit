//! Disabled-by-default admission policy for trusted headless ARM64 macOS root controller +
//! `ci-runner` (UID 503) jobs.

use std::path::PathBuf;

use super::types::{RUNNER_UID, RUNNER_USER, ScalesetError, TimeoutBounds};

/// Explicit opt-in switch for native macOS CI Scale Set execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NativeExecution {
    /// Disabled (the safe default): every native macOS Scale Set job is refused.
    #[default]
    Disabled,
    /// Explicitly enabled by operator/host configuration on a dedicated CI Mac.
    Enabled,
}

/// Whether the host is explicitly classified as trusted for bare-host native CI execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostTrust {
    /// Untrusted (the safe default): bare-host execution is refused.
    #[default]
    Untrusted,
    /// Explicitly trusted dedicated CI host.
    Trusted,
}

/// Observed host operating system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOs {
    MacOs,
    Other(String),
}

/// Observed host CPU architecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostArch {
    Arm64,
    Other(String),
}

/// Observed macOS console session state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMode {
    /// Headless host with no interactive console login session (`/dev/console` owned by root).
    Headless,
    /// An interactive console user is logged in.
    Interactive { console_uid: u32 },
    /// Console session state could not be determined safely.
    Unknown(String),
}

/// Observed host hardware and runtime identity returned by [`super::host::Host::probe_host`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProfile {
    pub os: HostOs,
    pub arch: HostArch,
    pub session: SessionMode,
    /// Current effective UID of the Technician controller process (must be `0`, root LaunchDaemon).
    pub effective_uid: u32,
    /// Stable per-boot identifier (e.g. `kern.bootsessionuuid` on macOS) used during crash
    /// recovery to distinguish live same-boot PGIDs from dead previous-boot PGIDs.
    pub boot_id: String,
}

/// Observed properties of the dedicated local macOS CI runner account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerAccount {
    pub username: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    /// True if the account is a member of privileged administrative groups (`wheel`/`admin`).
    pub is_privileged_group_member: bool,
}

/// Configuration for the native macOS Scale Set executor.
///
/// Defaults to [`NativeExecution::Disabled`] and [`HostTrust::Untrusted`] so native execution is
/// strictly opt-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRunnerConfig {
    /// Opt-in execution flag (`Disabled` by default).
    pub execution: NativeExecution,
    /// Explicit host trust classification (`Untrusted` by default).
    pub trust: HostTrust,
    /// Configured `primary_user` of the Mac, if any; `ci-runner` must never alias it.
    pub primary_user: Option<String>,
    /// Verified root-owned bootstrap entrypoint that reads the one-use JIT config from stdin and
    /// execs the job's privately staged absolute runner executable.
    pub runner_entrypoint: PathBuf,
    /// Pinned, read-only, root-owned runner bundle directory (containing `run.sh`) copied into a
    /// private per-job directory before each run. Never executed directly as a shared writable
    /// install.
    pub runner_source_dir: PathBuf,
    /// Root directory under which per-slot, per-job `work`/`home`/`tmp`/`cache`/`runner` folders
    /// are created and removed.
    pub jobs_root: PathBuf,
    /// Admissible execution and cleanup timeout bounds.
    pub timeout_bounds: TimeoutBounds,
}

impl Default for NativeRunnerConfig {
    fn default() -> Self {
        Self {
            execution: NativeExecution::Disabled,
            trust: HostTrust::Untrusted,
            primary_user: None,
            runner_entrypoint: PathBuf::from("/usr/local/libexec/orbit-ci-macos-bootstrap"),
            runner_source_dir: PathBuf::from("/usr/local/share/orbit-ci-macos-runner/2.339.0"),
            jobs_root: PathBuf::from("/Library/Application Support/Orbit/agent/scaleset-jobs"),
            timeout_bounds: TimeoutBounds::default(),
        }
    }
}

/// Validates static opt-in configuration before probing the host.
///
/// # Errors
///
/// Denies execution when disabled, untrusted, when `primary_user` aliases [`RUNNER_USER`], or when
/// required paths are not absolute.
pub fn verify_config(config: &NativeRunnerConfig) -> Result<(), ScalesetError> {
    if config.execution != NativeExecution::Enabled {
        return Err(ScalesetError::Disabled);
    }
    if config.trust != HostTrust::Trusted {
        return Err(ScalesetError::UntrustedHost);
    }
    if config
        .primary_user
        .as_deref()
        .is_some_and(|user| user == RUNNER_USER)
    {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "{RUNNER_USER} cannot be the Mac's interactive primary_user"
        )));
    }
    if !config.jobs_root.is_absolute() {
        return Err(ScalesetError::UntrustedRunnerInstall(
            "jobs_root must be an absolute path".into(),
        ));
    }
    if !config.runner_entrypoint.is_absolute() {
        return Err(ScalesetError::UntrustedRunnerInstall(
            "runner_entrypoint must be an absolute path".into(),
        ));
    }
    if !config.runner_source_dir.is_absolute() {
        return Err(ScalesetError::UntrustedRunnerInstall(
            "runner_source_dir must be an absolute path".into(),
        ));
    }
    Ok(())
}

/// Verifies that the probed host is a headless ARM64 macOS host running under a root (`euid 0`)
/// controller so jobs can drop privileges to `ci-runner` (UID 503) without sharing the controller's
/// UID.
///
/// # Errors
///
/// Denies any non-macOS OS, non-ARM64 architecture, interactive/unknown console session, or
/// non-root controller UID (including UID 503).
pub fn verify_host_profile(profile: &HostProfile) -> Result<(), ScalesetError> {
    match &profile.os {
        HostOs::MacOs => {}
        HostOs::Other(os) => return Err(ScalesetError::UnsupportedOs(os.clone())),
    }
    match &profile.arch {
        HostArch::Arm64 => {}
        HostArch::Other(arch) => return Err(ScalesetError::UnsupportedArch(arch.clone())),
    }
    match &profile.session {
        SessionMode::Headless => {}
        SessionMode::Interactive { console_uid } => {
            return Err(ScalesetError::NotHeadless(format!(
                "interactive console session active for uid {console_uid}"
            )));
        }
        SessionMode::Unknown(reason) => {
            return Err(ScalesetError::NotHeadless(format!(
                "console session state unknown: {reason}"
            )));
        }
    }
    if profile.effective_uid != 0 {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "controller effective uid {} must be root (0) to isolate controller state from {RUNNER_USER} uid {RUNNER_UID}",
            profile.effective_uid
        )));
    }
    if profile.boot_id.trim().is_empty() {
        return Err(ScalesetError::StateError(
            "host boot_id is empty; cannot safely track process lifetimes".into(),
        ));
    }
    Ok(())
}

/// Verifies that the dedicated runner account is strictly `ci-runner` with UID 503 and no
/// administrative privileges.
///
/// # Errors
///
/// Denies missing accounts, mismatched usernames or UIDs, root/wheel primary GID, privileged
/// group memberships, or invalid home paths.
pub fn verify_runner_account(
    account: Option<RunnerAccount>,
) -> Result<RunnerAccount, ScalesetError> {
    let Some(account) = account else {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "account {RUNNER_USER} does not exist"
        )));
    };
    if account.username != RUNNER_USER {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "expected username {RUNNER_USER}, found {}",
            account.username
        )));
    }
    if account.uid != RUNNER_UID {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "expected uid {RUNNER_UID}, found {}",
            account.uid
        )));
    }
    if account.gid == 0 {
        return Err(ScalesetError::InvalidRunnerAccount(
            "runner primary gid must not be 0 (wheel/root)".into(),
        ));
    }
    if account.is_privileged_group_member {
        return Err(ScalesetError::InvalidRunnerAccount(
            "runner account must not belong to admin or wheel groups".into(),
        ));
    }
    if !account.home.is_absolute() {
        return Err(ScalesetError::InvalidRunnerAccount(
            "runner home directory must be an absolute path".into(),
        ));
    }
    Ok(account)
}
