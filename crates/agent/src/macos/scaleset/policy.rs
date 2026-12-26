//! Disabled-by-default admission policy for trusted ARM64 macOS root controller +
//! headless `ci-runner` (UID 503) jobs on explicitly opted-in macOS nodes.

use std::path::{Path, PathBuf};

use super::system::{DEFAULT_JOBS_ROOT, DEFAULT_RUNNER_ENTRYPOINT, DEFAULT_RUNNER_SOURCE_DIR};
use super::types::{RUNNER_UID, RUNNER_USER, ScalesetError, TimeoutBounds};

/// Environment variable that explicitly opts a macOS node into native CI Scale Set execution
/// alongside `config.json` `ci_scaleset` configuration.
pub const ENV_MACOS_NATIVE_SCALESET: &str = "ORBIT_MACOS_NATIVE_SCALESET";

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

/// Observed macOS console session state (`/dev/console`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMode {
    /// No interactive user at `/dev/console` (owned by root at loginwindow).
    Headless,
    /// An interactive console user is logged in at `/dev/console`.
    Interactive { console_uid: u32 },
    /// Console session state could not be determined safely.
    Unknown(String),
}

/// Observed headless state of the dedicated `ci-runner` (UID 503) account.
///
/// Headless enforcement applies strictly to `ci-runner` (no console login, no GUI/Aqua domain, no
/// Fast User Switching), while allowing the primary user's normal console login without interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerSessionState {
    /// Confirmed headless: `ci-runner` (UID 503) has no console or GUI / Fast User Switching
    /// bootstrap session.
    Headless,
    /// `ci-runner` (UID 503) holds an active console or GUI / Fast User Switching session.
    GuiActive(String),
    /// Runner GUI session state could not be determined safely (fail closed).
    Unknown(String),
}

/// Observed host hardware and runtime identity returned by [`super::host::Host::probe_host`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProfile {
    pub os: HostOs,
    pub arch: HostArch,
    pub session: SessionMode,
    /// Headless verification specifically for `ci-runner` (UID 503), catching console login or
    /// Fast User Switching GUI sessions even when another user owns `/dev/console`.
    pub runner_session: RunnerSessionState,
    /// Current effective UID of the Orbit Agent controller process (must be `0`, root LaunchDaemon).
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
/// Defaults to [`NativeExecution::Disabled`], [`HostTrust::Untrusted`], and `node: None` so native
/// execution is strictly opt-in on explicitly configured macOS nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRunnerConfig {
    /// Opt-in execution flag (`Disabled` by default).
    pub execution: NativeExecution,
    /// Explicit host trust classification (`Untrusted` by default).
    pub trust: HostTrust,
    /// Enrolled Orbit node name (required non-empty subject-safe token).
    pub node: Option<String>,
    /// Configured `primary_user` of the Mac, if any; `ci-runner` must never alias it.
    pub primary_user: Option<String>,
    /// Verified root-owned bootstrap entrypoint that reads the one-use JIT config from stdin and
    /// execs the job's privately staged absolute runner executable.
    pub runner_entrypoint: PathBuf,
    /// Pinned, read-only, root-owned pristine runner bundle directory (containing `run.sh`) copied
    /// into a private per-job directory before each run. Never executed directly as a shared
    /// writable install.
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
            node: None,
            primary_user: None,
            runner_entrypoint: PathBuf::from(DEFAULT_RUNNER_ENTRYPOINT),
            runner_source_dir: PathBuf::from(DEFAULT_RUNNER_SOURCE_DIR),
            jobs_root: PathBuf::from(DEFAULT_JOBS_ROOT),
            timeout_bounds: TimeoutBounds::default(),
        }
    }
}

fn is_personal_users_path(path: &Path) -> bool {
    path == Path::new("/Users") || path.starts_with("/Users")
}

/// Validates static opt-in configuration before probing the host.
///
/// # Errors
///
/// Denies execution when disabled, untrusted, missing a valid enrolled node name,
/// when `primary_user` aliases [`RUNNER_USER`], or when required paths are not absolute or point
/// inside `/Users`.
pub fn verify_config(config: &NativeRunnerConfig) -> Result<(), ScalesetError> {
    if config.execution != NativeExecution::Enabled {
        return Err(ScalesetError::Disabled);
    }
    if config.trust != HostTrust::Trusted {
        return Err(ScalesetError::UntrustedHost);
    }
    match config.node.as_deref().map(str::trim) {
        Some(node)
            if !node.is_empty()
                && node.len() <= 64
                && node
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') => {}
        Some(other) => {
            return Err(ScalesetError::UntrustedNode(format!(
                "enrolled node name '{other}' is invalid for native macOS CI execution"
            )));
        }
        None => {
            return Err(ScalesetError::UntrustedNode(
                "enrolled node name is required for native macOS CI execution".into(),
            ));
        }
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
    for (label, path) in [
        ("jobs_root", &config.jobs_root),
        ("runner_entrypoint", &config.runner_entrypoint),
        ("runner_source_dir", &config.runner_source_dir),
    ] {
        if !path.is_absolute() {
            return Err(ScalesetError::UntrustedRunnerInstall(format!(
                "{label} must be an absolute path"
            )));
        }
        if is_personal_users_path(path) {
            return Err(ScalesetError::UntrustedRunnerInstall(format!(
                "{label} ({}) must not reside in personal /Users paths",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Verifies that the configured `primary_user` (when present) resolves to a distinct non-root,
/// non-`ci-runner` local account.
///
/// # Errors
///
/// Returns [`ScalesetError::InvalidRunnerAccount`] if a configured `primary_user` is missing,
/// root, aliases `ci-runner` / UID 503, or lacks an absolute home directory.
pub fn verify_primary_user(
    configured_name: Option<&str>,
    account: Option<RunnerAccount>,
) -> Result<Option<RunnerAccount>, ScalesetError> {
    let Some(expected_name) = configured_name else {
        return Ok(None);
    };
    let Some(account) = account else {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "configured primary_user '{expected_name}' does not exist"
        )));
    };
    if account.username != expected_name {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "expected primary_user '{expected_name}', found '{}'",
            account.username
        )));
    }
    if account.username == RUNNER_USER || account.uid == RUNNER_UID {
        return Err(ScalesetError::InvalidRunnerAccount(format!(
            "primary_user '{expected_name}' (uid {}) must be distinct from {RUNNER_USER} (uid {RUNNER_UID})",
            account.uid
        )));
    }
    if account.uid == 0 {
        return Err(ScalesetError::InvalidRunnerAccount(
            "primary_user must not be root (uid 0)".into(),
        ));
    }
    if !account.home.is_absolute() {
        return Err(ScalesetError::InvalidRunnerAccount(
            "primary_user home directory must be an absolute path".into(),
        ));
    }
    Ok(Some(account))
}

/// Verifies that controller/runner/jobs paths never reside inside personal or runner home
/// directories.
///
/// # Errors
///
/// Returns [`ScalesetError::UntrustedRunnerInstall`] if any configured path lies under
/// `runner.home` or `primary_user.home`.
pub fn verify_no_home_overlap(
    config: &NativeRunnerConfig,
    runner: &RunnerAccount,
    primary_user: Option<&RunnerAccount>,
) -> Result<(), ScalesetError> {
    for (label, path) in [
        ("jobs_root", &config.jobs_root),
        ("runner_entrypoint", &config.runner_entrypoint),
        ("runner_source_dir", &config.runner_source_dir),
    ] {
        if path.starts_with(&runner.home) {
            return Err(ScalesetError::UntrustedRunnerInstall(format!(
                "{label} ({}) must not reside inside {RUNNER_USER} home ({})",
                path.display(),
                runner.home.display()
            )));
        }
        if let Some(primary) = primary_user
            && path.starts_with(&primary.home)
        {
            return Err(ScalesetError::UntrustedRunnerInstall(format!(
                "{label} ({}) must not reside inside personal home ({})",
                path.display(),
                primary.home.display()
            )));
        }
    }
    Ok(())
}

/// Verifies that the probed host is an ARM64 macOS host running under a root (`euid 0`)
/// controller, with `ci-runner` (UID 503) strictly headless while allowing the configured distinct
/// `primary_user`'s normal console login without interaction.
///
/// # Errors
///
/// Denies any non-macOS OS, non-ARM64 architecture, active/unknown GUI session for `ci-runner`,
/// interactive console login by `ci-runner` or any user other than the configured distinct
/// `primary_user`, unknown console state, or non-root controller UID.
pub fn verify_host_profile(
    profile: &HostProfile,
    primary_user: Option<&RunnerAccount>,
) -> Result<(), ScalesetError> {
    match &profile.os {
        HostOs::MacOs => {}
        HostOs::Other(os) => return Err(ScalesetError::UnsupportedOs(os.clone())),
    }
    match &profile.arch {
        HostArch::Arm64 => {}
        HostArch::Other(arch) => return Err(ScalesetError::UnsupportedArch(arch.clone())),
    }
    match &profile.runner_session {
        RunnerSessionState::Headless => {}
        RunnerSessionState::GuiActive(detail) => {
            return Err(ScalesetError::NotHeadless(format!(
                "{RUNNER_USER} (uid {RUNNER_UID}) must remain headless (GUI/Fast User Switching session active: {detail})"
            )));
        }
        RunnerSessionState::Unknown(reason) => {
            return Err(ScalesetError::NotHeadless(format!(
                "{RUNNER_USER} (uid {RUNNER_UID}) headless session state unknown: {reason}"
            )));
        }
    }
    match &profile.session {
        SessionMode::Headless => {}
        SessionMode::Interactive { console_uid } if *console_uid == RUNNER_UID => {
            return Err(ScalesetError::NotHeadless(format!(
                "interactive console session active for {RUNNER_USER} uid {RUNNER_UID}; runner account must remain headless"
            )));
        }
        SessionMode::Interactive { console_uid } if *console_uid == 0 => {}
        SessionMode::Interactive { console_uid } => {
            let allowed_personal_desktop = primary_user.is_some_and(|primary| {
                primary.uid == *console_uid
                    && primary.uid != 0
                    && primary.uid != RUNNER_UID
                    && primary.username != RUNNER_USER
            });
            if !allowed_personal_desktop {
                return Err(ScalesetError::NotHeadless(format!(
                    "interactive console session active for uid {console_uid} (only headless or configured distinct primary_user console login is allowed)"
                )));
            }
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
