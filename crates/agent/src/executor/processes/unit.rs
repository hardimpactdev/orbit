//! A Process's systemd unit on its node or in an Instance container. Each call acts only on a
//! unit that carries the Process's own marker, the line `X-Orbit-Process-ID=<id>`.
//!
//! The calls reach their system through two traits: [`Programs`] runs `systemctl`,
//! `systemd-analyze` and `journalctl`, and [`Files`] reads and writes the unit files. [`System`]
//! and [`Local`] are the node itself; `container.rs` is an Instance container through Incus.
//!
//! A unit change writes a candidate that `systemd-analyze verify` accepts ([`stage`]), then
//! publishes it with a backup of the unit it replaces, reloads systemd, sets the desired state,
//! and restores the previous unit when that fails ([`activate`]).
//!
//! Ported from the old Orbit agent, `apps/agent/src/commands/processes.rs` (systemd part).

use std::{
    fmt, fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// What a program printed. A failed step keeps it in its error.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    fn ok(&self) -> bool {
        self.exit_code == 0
    }

    pub fn io(error: &io::Error) -> Self {
        Self {
            exit_code: 1,
            stdout: String::new(),
            stderr: error.to_string(),
        }
    }
}

/// Why a Process call failed. [`ProcessError::code`] is stable; the Display text adds the
/// failed step and the end of what the program wrote to standard error.
#[derive(Debug, Clone, PartialEq)]
pub enum ProcessError {
    Invalid {
        check: String,
    },
    /// A unit with the Process's name is not the Process's own.
    NameCollision {
        step: String,
        artifact: String,
    },
    NotFound {
        step: String,
    },
    /// The Instance named has no container on this node.
    TargetUnavailable {},
    /// The Instance's container exists on this node, but is not running (e.g., frozen or stopped).
    TargetInactive {
        status: String,
    },
    StartFailed {
        step: String,
        restored: bool,
        output: Output,
    },
    StopFailed {
        step: String,
        restored: bool,
        output: Output,
    },
    RestartFailed {
        step: String,
        output: Output,
    },
    RemoveFailed {
        step: String,
        output: Output,
    },
    StatusFailed {
        step: String,
        output: Output,
    },
    LogsFailed {
        step: String,
        output: Output,
    },
    ConvergeFailed {
        step: String,
        output: Output,
    },
    CandidateInvalid {
        step: String,
        artifact: String,
        output: Output,
    },
    ActivationFailed {
        step: String,
        output: Output,
    },
    RollbackFailed {
        step: String,
        output: Output,
    },
    RecoveryRequired {
        step: String,
        output: Output,
    },
    /// An upgrade failed its check and the previous version runs again.
    UpgradeRolledBack {
        detail: String,
    },
}

/// The most of standard error an error message keeps.
const MAX_ERROR_STDERR: usize = 2048;

impl ProcessError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "process.invalid",
            Self::NameCollision { .. } => "process.name_collision",
            Self::NotFound { .. } => "process.not_found",
            Self::TargetUnavailable {} => "process.target_unavailable",
            Self::TargetInactive { .. } => "process.target_inactive",
            Self::StartFailed { .. } => "process.start_failed",
            Self::StopFailed { .. } => "process.stop_failed",
            Self::RestartFailed { .. } => "process.restart_failed",
            Self::RemoveFailed { .. } => "process.remove_failed",
            Self::StatusFailed { .. } => "process.status_failed",
            Self::LogsFailed { .. } => "process.logs_failed",
            Self::ConvergeFailed { .. } => "process.converge_failed",
            Self::CandidateInvalid { .. } => "process.candidate_invalid",
            Self::ActivationFailed { .. } => "process.activation_failed",
            Self::RollbackFailed { .. } => "process.rollback_failed",
            Self::RecoveryRequired { .. } => "process.recovery_required",
            Self::UpgradeRolledBack { .. } => "process.upgrade_rolled_back",
        }
    }

    fn summary(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "the Process request does not pass its checks",
            Self::NameCollision { .. } => "a unit with the Process's name is not the Process's own",
            Self::NotFound { .. } => "the Process has no unit",
            Self::TargetUnavailable {} => "the Instance has no container on this node",
            Self::TargetInactive { .. } => "the Instance container is not running",
            Self::StartFailed { .. } => "the Process did not start",
            Self::StopFailed { .. } => "the Process did not stop",
            Self::RestartFailed { .. } => "the Process did not restart",
            Self::RemoveFailed { .. } => "the Process unit could not be removed",
            Self::StatusFailed { .. } => "the Process status could not be read",
            Self::LogsFailed { .. } => "the Process logs could not be read",
            Self::ConvergeFailed { .. } => "a Process unit step failed",
            Self::CandidateInvalid { .. } => "the new unit does not pass systemd-analyze verify",
            Self::ActivationFailed { .. } => {
                "the new unit did not take over, and the previous one is back"
            }
            Self::RollbackFailed { .. } => "restoring the previous unit failed",
            Self::RecoveryRequired { .. } => "the unit needs an operator to recover it",
            Self::UpgradeRolledBack { .. } => {
                "the new version failed its check, and the previous one runs again"
            }
        }
    }
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.summary())?;
        let (step, output) = match self {
            Self::Invalid { check } => return write!(f, " ({check})"),
            Self::NameCollision { step, artifact } => {
                return write!(f, " (step {step}, {artifact})");
            }
            Self::NotFound { step } => return write!(f, " (step {step})"),
            Self::UpgradeRolledBack { detail } => return write!(f, " ({detail})"),
            Self::TargetUnavailable {} => return Ok(()),
            Self::TargetInactive { status } => return write!(f, " ({status})"),
            Self::StartFailed {
                step,
                restored,
                output,
            }
            | Self::StopFailed {
                step,
                restored,
                output,
            } => {
                if *restored {
                    write!(f, "; the previous state is restored")?;
                }
                (step, output)
            }
            Self::RestartFailed { step, output }
            | Self::RemoveFailed { step, output }
            | Self::StatusFailed { step, output }
            | Self::LogsFailed { step, output }
            | Self::ConvergeFailed { step, output }
            | Self::CandidateInvalid { step, output, .. }
            | Self::ActivationFailed { step, output }
            | Self::RollbackFailed { step, output }
            | Self::RecoveryRequired { step, output } => (step, output),
        };
        write!(f, " (step {step}, exit {})", output.exit_code)?;
        let stderr = orbit_redact::redact_tail_bytes(&output.stderr, MAX_ERROR_STDERR);
        if !stderr.is_empty() {
            write!(f, ": {stderr}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProcessError {}

pub fn invalid(check: &str) -> ProcessError {
    ProcessError::Invalid {
        check: check.into(),
    }
}

/// The error of a failed step, by the call it fails.
pub type Fail = fn(String, Output) -> ProcessError;

pub fn start_failed(step: String, output: Output) -> ProcessError {
    ProcessError::StartFailed {
        step,
        restored: false,
        output,
    }
}
pub fn stop_failed(step: String, output: Output) -> ProcessError {
    ProcessError::StopFailed {
        step,
        restored: false,
        output,
    }
}
pub fn restart_failed(step: String, output: Output) -> ProcessError {
    ProcessError::RestartFailed { step, output }
}
pub fn remove_failed(step: String, output: Output) -> ProcessError {
    ProcessError::RemoveFailed { step, output }
}
fn status_failed(step: String, output: Output) -> ProcessError {
    ProcessError::StatusFailed { step, output }
}
pub fn logs_failed(step: String, output: Output) -> ProcessError {
    ProcessError::LogsFailed { step, output }
}
pub fn converge_failed(step: String, output: Output) -> ProcessError {
    ProcessError::ConvergeFailed { step, output }
}
fn activation_failed(step: String, output: Output) -> ProcessError {
    ProcessError::ActivationFailed { step, output }
}
fn rollback_failed(step: String, output: Output) -> ProcessError {
    ProcessError::RollbackFailed { step, output }
}
fn recovery_required(step: String, output: Output) -> ProcessError {
    ProcessError::RecoveryRequired { step, output }
}

/// The programs a call runs: `systemctl`, `systemd-analyze`, `getent` and `journalctl`. Tests
/// answer for them.
pub trait Programs {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output;
    fn check_account(&mut self, user: &str) -> Result<(), ProcessError> {
        let output = self.run("getent", &["passwd", "--", user]);
        match output.exit_code {
            0 => Ok(()),
            2 => Err(invalid(&format!("no account {user} on the system"))),
            _ => Err(converge_failed("check-account".into(), output)),
        }
    }

    fn converge<F: Files>(
        node: &mut Node<Self, F>,
        spec: &super::render::Spec,
        files: &super::render::Files,
        desired: Desired,
    ) -> Result<Converged, ProcessError>
    where
        Self: Sized,
    {
        let staged = stage(node, spec.id, &files.unit, &files.content)?;
        let (state, backup_left) = if staged.in_desired_state(desired) {
            (staged.state.unwrap_or_else(|| "unknown".into()), false)
        } else {
            let activated = activate(node, &files.unit, Change::after(&staged), desired)?;
            (status(node, spec.id, &files.unit)?, activated.backup_left)
        };
        Ok(Converged {
            changed: staged.staged,
            state,
            backup_left,
        })
    }

    fn control_unit<F: Files>(
        node: &mut Node<Self, F>,
        change: Control,
        process_id: u64,
        unit: &str,
    ) -> Result<String, ProcessError>
    where
        Self: Sized,
    {
        control(node, change, process_id, unit)?;
        status(node, process_id, unit)
    }

    /// Optional fast path to create multiple brand-new stopped units with a single `systemd-analyze verify` and a
    /// single `systemctl daemon-reload`. Returns `None` to fall back to per-unit [`Programs::converge`].
    fn create_stopped_batch<F: Files>(
        _node: &mut Node<Self, F>,
        _batch: &[(&super::render::Spec, &super::render::Files)],
    ) -> Option<Result<Vec<Converged>, ProcessError>>
    where
        Self: Sized,
    {
        None
    }

    /// Reads the unit journal at this placement within the entry, byte and time limits.
    fn read_journal(&self, unit: &str, lines: usize, max_bytes: usize) -> std::io::Result<Vec<u8>>;
}

pub struct Converged {
    pub changed: bool,
    pub state: String,
    pub backup_left: bool,
}

/// The files a call reads and writes: units, candidates, backups and environment files. Every
/// file and folder it makes belongs to root.
pub trait Files {
    /// The file's text, or `None` when it does not exist.
    fn read(&mut self, path: &Path) -> io::Result<Option<String>>;
    /// Writes the file with `mode`, replacing its content.
    fn write_root(&mut self, path: &Path, content: &str, mode: u32) -> io::Result<()>;
    /// Makes the folder and its parents, and sets the folder's `mode`.
    fn make_dir(&mut self, path: &Path, mode: u32) -> io::Result<()>;
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    /// Removes a file; answers whether it existed.
    fn remove(&mut self, path: &Path) -> io::Result<bool>;
    /// Removes an empty folder; answers whether it existed.
    fn remove_dir(&mut self, path: &Path) -> io::Result<bool>;
    /// `cp --preserve=mode,ownership,timestamps`.
    fn copy_preserving(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    /// The names in a folder; none when the folder does not exist.
    fn list(&mut self, path: &Path) -> io::Result<Vec<String>>;
}

/// The most of each stream a failed step keeps.
const MAX_STREAM_BYTES: usize = 64 * 1024;

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(MAX_STREAM_BYTES)..]).into_owned()
}

/// How long one program on the node may take. systemd may wait out a unit's stop timeout (90 s by default) before a
/// restart. A program stopped at the limit has its process group killed and answers 124, as `timeout` did.
const PROGRAM_LIMIT: std::time::Duration = std::time::Duration::from_secs(150);

pub struct System;

impl Programs for System {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        let mut command = orbit_command::BoundedCommand::new(program, PROGRAM_LIMIT);
        command.args(arguments);
        match command.run() {
            Ok(output) => Output {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: tail(&output.stdout),
                stderr: orbit_redact::redact_tail_bytes(
                    &String::from_utf8_lossy(&output.stderr),
                    MAX_STREAM_BYTES,
                ),
            },
            Err(orbit_command::Error::TimedOut(partial)) => Output {
                exit_code: 124,
                stdout: tail(&partial.stdout),
                stderr: format!("{program}: timed out after {}s", PROGRAM_LIMIT.as_secs()),
            },
            Err(error) => Output {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("{program}: {error}"),
            },
        }
    }

    fn read_journal(&self, unit: &str, lines: usize, max_bytes: usize) -> std::io::Result<Vec<u8>> {
        let mut command = Command::new(super::journal::JOURNALCTL);
        command.env_clear();
        super::journal::read_newest_with(command, unit, lines, max_bytes)
    }
}

/// The node's own files.
pub struct Local;

impl Files for Local {
    fn read(&mut self, path: &Path) -> io::Result<Option<String>> {
        match fs::read_to_string(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            other => other.map(Some),
        }
    }

    fn write_root(&mut self, path: &Path, content: &str, mode: u32) -> io::Result<()> {
        // A new file replaces the old whole: an `.env` is never readable before its mode is set.
        orbit_atomic_file::Publish::new(mode).write(path, content.as_bytes())
    }

    fn make_dir(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&mut self, path: &Path) -> io::Result<bool> {
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            other => other.map(|()| true),
        }
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<bool> {
        match fs::remove_dir(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            other => other.map(|()| true),
        }
    }

    fn copy_preserving(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        copy_preserving(from, to)
    }

    fn list(&mut self, path: &Path) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            other => other?,
        };
        entries
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect()
    }
}

/// Where the calls find units and candidates, how unit names start, and how they run
/// programs and reach files: on the node, or in an Instance container. Tests point the folders
/// at a sandbox.
pub struct Node<P, F = Local> {
    /// The name prefix (`ORBIT_NAME_PREFIX`): units are `<prefix>-process-<id>-<name>.service`.
    pub prefix: String,
    pub units: PathBuf,
    pub candidates: PathBuf,
    pub programs: P,
    pub files: F,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Desired {
    Running,
    Stopped,
}

fn systemd_not_found(output: &Output) -> bool {
    !output.ok()
        && (output.stderr.contains("No such file or directory")
            || output.stderr.contains("could not be found")
            || output.stderr.contains("not found"))
}

/// Whether the unit text has the Process's marker as a whole line.
pub fn marked(text: &str, process_id: u64) -> bool {
    let marker = format!("X-Orbit-Process-ID={process_id}");
    text.split('\n')
        .any(|line| line.strip_suffix('\r').unwrap_or(line) == marker)
}

/// The Process's unit, `<prefix>-process-<id>-<name>.service`, when the id and name are valid.
pub fn unit_name(prefix: &str, process_id: u64, name: &str) -> Result<String, ProcessError> {
    if process_id == 0 || !orbit_proto::is_process_name(name) {
        return Err(invalid("the unit name belongs to the Process"));
    }
    Ok(format!("{prefix}-process-{process_id}-{name}.service"))
}

impl<P: Programs, F: Files> Node<P, F> {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        self.programs.run(program, arguments)
    }

    fn must(
        &mut self,
        program: &str,
        arguments: &[&str],
        step: &str,
        fail: Fail,
    ) -> Result<Output, ProcessError> {
        let output = self.run(program, arguments);
        if output.ok() {
            Ok(output)
        } else {
            Err(fail(step.into(), output))
        }
    }

    /// The unit's text when it is the Process's own, `None` when it is absent.
    pub(super) fn owned_unit(
        &mut self,
        process_id: u64,
        unit: &str,
        step: &str,
        fail: Fail,
    ) -> Result<Option<String>, ProcessError> {
        let path = self.units.join(unit);
        match self.files.read(&path) {
            Ok(None) => Ok(None),
            Err(error) => Err(fail(step.into(), Output::io(&error))),
            Ok(Some(text)) if marked(&text, process_id) => Ok(Some(text)),
            Ok(Some(_)) => Err(ProcessError::NameCollision {
                step: step.into(),
                artifact: path.display().to_string(),
            }),
        }
    }

    /// `active`, `inactive`, another systemd state, `unknown` for an empty answer, or `absent`.
    fn status(&mut self, process_id: u64, unit: &str) -> Result<String, ProcessError> {
        if self
            .owned_unit(process_id, unit, "status", status_failed)?
            .is_none()
        {
            return Ok("absent".into());
        }
        process_state(self.run("systemctl", &["is-active", unit]))
    }

    fn daemon_reload(&mut self) -> Output {
        self.run("systemctl", &["daemon-reload"])
    }

    /// Whether the unit exists and is the Process's own; an error when it exists and is not.
    pub fn owns_unit(
        &mut self,
        process_id: u64,
        unit: &str,
        step: &str,
        fail: Fail,
    ) -> Result<bool, ProcessError> {
        Ok(self.owned_unit(process_id, unit, step, fail)?.is_some())
    }
}

pub(super) fn process_state(output: Output) -> Result<String, ProcessError> {
    let state = output.stdout.trim().to_string();
    if systemd_not_found(&output) {
        return Ok("absent".into());
    }
    if output.ok() {
        return Ok(if state.is_empty() {
            "unknown".into()
        } else {
            state
        });
    }
    let known = [
        "active",
        "reloading",
        "inactive",
        "failed",
        "activating",
        "deactivating",
        "maintenance",
    ];
    if known.contains(&state.as_str()) {
        return Ok(state);
    }
    Err(status_failed("status".into(), output))
}

/// The unit's state.
pub fn status<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    process_id: u64,
    unit: &str,
) -> Result<String, ProcessError> {
    node.status(process_id, unit)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Control {
    Start,
    Stop,
    Restart,
}

/// Starts (and enables), stops (and disables) or restarts the Process's unit.
pub fn control<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    control: Control,
    process_id: u64,
    unit: &str,
) -> Result<(), ProcessError> {
    let (step, fail): (&str, Fail) = match control {
        Control::Start => ("start", start_failed),
        Control::Stop => ("stop", stop_failed),
        Control::Restart => ("restart", restart_failed),
    };
    if node.owned_unit(process_id, unit, step, fail)?.is_none() {
        return Err(ProcessError::NotFound { step: step.into() });
    }
    match control {
        Control::Start => {
            node.clear_failures(unit);
            node.must("systemctl", &["enable", "--now", unit], step, fail)?
        }
        Control::Stop => node.must("systemctl", &["disable", "--now", unit], step, fail)?,
        Control::Restart => {
            node.must("systemctl", &["enable", unit], "restart-enable", fail)?;
            node.clear_failures(unit);
            node.must("systemctl", &["restart", unit], step, fail)?
        }
    };
    Ok(())
}

/// Stops, disables and deletes the Process's unit. A Process without a unit is already gone.
/// Returns whether a unit was removed.
pub fn remove<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    process_id: u64,
    unit: &str,
) -> Result<bool, ProcessError> {
    if node
        .owned_unit(process_id, unit, "inspect-unit", remove_failed)?
        .is_none()
    {
        return Ok(false);
    }
    node.must(
        "systemctl",
        &["disable", "--now", unit],
        "stop",
        remove_failed,
    )?;
    let path = node.units.join(unit);
    node.files
        .remove(&path)
        .map_err(|error| remove_failed("remove-unit".into(), Output::io(&error)))?;
    node.must(
        "systemctl",
        &["daemon-reload"],
        "daemon-reload",
        remove_failed,
    )?;
    // A unit that is not failed or no longer loaded has no record to clear.
    node.run("systemctl", &["reset-failed", unit]);
    Ok(true)
}

#[derive(Debug, PartialEq)]
pub struct Staged {
    /// A candidate waits for [`activate`]; without one the unit already has this content.
    pub staged: bool,
    /// Whether the Process had a unit, which a publication replaces.
    pub previous: bool,
    /// The unit's state when nothing was staged; `None` when a candidate waits for [`activate`].
    pub state: Option<String>,
}

impl Staged {
    /// Whether the unit on disk is unchanged and already in `desired` state (Orbit's
    /// `RemoteProcessRuntimeManager::convergeAndActivateSystemd`), so [`activate`] can be skipped.
    pub fn in_desired_state(&self, desired: Desired) -> bool {
        !self.staged
            && match desired {
                Desired::Running => self.state.as_deref() == Some("active"),
                Desired::Stopped => self.state.as_deref() == Some("inactive"),
            }
    }
}

pub(super) fn candidate_path<P, F>(node: &Node<P, F>, unit: &str) -> PathBuf {
    node.candidates.join(unit)
}

pub(super) fn backup_path<P, F>(node: &Node<P, F>, unit: &str) -> PathBuf {
    node.candidates.join(format!(".{unit}.backup"))
}

/// A Process unit file's mode: root-only, so the app account cannot read where its environment files are.
pub const UNIT_MODE: u32 = 0o600;

/// Writes a candidate unit that `systemd-analyze verify` accepts, unless the Process's unit
/// already has `content`.
pub fn stage<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    process_id: u64,
    unit: &str,
    content: &str,
) -> Result<Staged, ProcessError> {
    let current = node.owned_unit(process_id, unit, "inspect-unit", converge_failed)?;
    if current.as_deref() == Some(content) {
        let state = node.status(process_id, unit)?;
        return Ok(Staged {
            staged: false,
            previous: true,
            state: Some(state),
        });
    }
    let io_fail = |step: &str, error: io::Error| converge_failed(step.into(), Output::io(&error));
    let candidates = node.candidates.clone();
    node.files
        .make_dir(&candidates, 0o755)
        .map_err(|error| io_fail("prepare-unit-candidate", error))?;
    let candidate = candidate_path(node, unit);
    node.files
        .write_root(&candidate, content, UNIT_MODE)
        .map_err(|error| io_fail("stage-unit", error))?;
    let candidate_text = candidate.display().to_string();
    let verified = node.run("systemd-analyze", &["verify", &candidate_text]);
    if !verified.ok() {
        let _ = node.files.remove(&candidate);
        return Err(ProcessError::CandidateInvalid {
            step: "verify-unit".into(),
            artifact: unit.into(),
            output: verified,
        });
    }
    Ok(Staged {
        staged: true,
        previous: current.is_some(),
        state: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Change {
    /// Publish the candidate over the Process's unit, keeping a backup.
    Replace,
    /// Publish the candidate where the Process had no unit.
    Create,
    /// The unit is published; reload systemd and set the desired state again.
    Reload,
}

impl Change {
    /// The change a [`stage`] result calls for.
    pub fn after(staged: &Staged) -> Self {
        match (staged.staged, staged.previous) {
            (false, _) => Self::Reload,
            (true, true) => Self::Replace,
            (true, false) => Self::Create,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Activated {
    /// The backup of a replaced unit could not be deleted.
    pub backup_left: bool,
}

/// `cp --preserve=mode,ownership,timestamps`.
fn copy_preserving(from: &Path, to: &Path) -> io::Result<()> {
    let metadata = fs::metadata(from)?;
    fs::copy(from, to)?;
    std::os::unix::fs::chown(to, Some(metadata.uid()), Some(metadata.gid()))?;
    fs::set_permissions(to, metadata.permissions())?;
    fs::File::options().write(true).open(to)?.set_times(
        fs::FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )
}

impl<P: Programs, F: Files> Node<P, F> {
    /// Puts back what a publication replaced: the backup over the unit, or no unit.
    fn restore_unit(&mut self, unit: &str, change: Change) -> Result<(), ProcessError> {
        let path = self.units.join(unit);
        let restored = match change {
            Change::Replace => {
                let backup = backup_path(self, unit);
                self.files.rename(&backup, &path)
            }
            _ => self.files.remove(&path).map(|_| ()),
        };
        restored.map_err(|error| rollback_failed("restore-unit".into(), Output::io(&error)))?;
        let reload = self.daemon_reload();
        if !reload.ok() {
            return Err(rollback_failed("rollback-daemon-reload".into(), reload));
        }
        Ok(())
    }

    /// Whether `unit` is enabled and whether it is active.
    fn service_state(&mut self, unit: &str) -> (bool, bool) {
        let enabled = self.run("systemctl", &["is-enabled", "--quiet", unit]).ok();
        let active = self.run("systemctl", &["is-active", "--quiet", unit]).ok();
        (enabled, active)
    }

    /// Lets a Process that kept dying, and so used up systemd's starts, start when it is asked for. systemd refuses this
    /// for a unit it has not loaded, which has no starts to forget.
    fn clear_failures(&mut self, unit: &str) {
        self.run("systemctl", &["reset-failed", unit]);
    }

    fn desired_state(&mut self, unit: &str, desired: Desired) -> Output {
        if desired == Desired::Stopped {
            return self.run("systemctl", &["disable", "--now", unit]);
        }
        let enable = self.run("systemctl", &["enable", unit]);
        if !enable.ok() {
            return enable;
        }
        self.clear_failures(unit);
        self.run("systemctl", &["restart", unit])
    }
}

/// Publishes the staged candidate (or reloads), sets the desired state, and puts the previous
/// unit and state back when that fails.
///
/// A replaced unit that is back with its previous state answers `process.activation_failed`, so a caller can tell it
/// from a Process left without its unit running. A new unit that does not reach its state is removed
/// (`process.start_failed` or `process.stop_failed`, `restored`); an unchanged unit that does not is left as it is
/// (not `restored`).
pub fn activate<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    unit: &str,
    change: Change,
    desired: Desired,
) -> Result<Activated, ProcessError> {
    let path = node.units.join(unit);
    // What a failed replacement puts back: the replaced unit's enablement and whether it ran.
    let mut previous = None;
    match change {
        Change::Reload => {
            node.must(
                "systemctl",
                &["daemon-reload"],
                "daemon-reload",
                activation_failed,
            )?;
        }
        Change::Replace | Change::Create => {
            if change == Change::Replace {
                previous = Some(node.service_state(unit));
                let backup = backup_path(node, unit);
                node.files
                    .copy_preserving(&path, &backup)
                    .map_err(|error| converge_failed("backup-unit".into(), Output::io(&error)))?;
            }
            let candidate = candidate_path(node, unit);
            node.files
                .rename(&candidate, &path)
                .map_err(|error| converge_failed("activate-unit".into(), Output::io(&error)))?;
            let reload = node.daemon_reload();
            if !reload.ok() {
                node.restore_unit(unit, change)?;
                return Err(activation_failed("daemon-reload".into(), reload));
            }
        }
    }
    let activation = node.desired_state(unit, desired);
    if !activation.ok() {
        if change != Change::Reload {
            let quiesce = node.run("systemctl", &["disable", "--now", unit]);
            if !quiesce.ok() {
                return Err(recovery_required("stop-replacement-unit".into(), quiesce));
            }
            node.restore_unit(unit, change)?;
        }
        if let Some((enabled, active)) = previous {
            let verb = if enabled { "enable" } else { "disable" };
            node.must(
                "systemctl",
                &[verb, unit],
                "restore-service-state",
                rollback_failed,
            )?;
            if active {
                node.must(
                    "systemctl",
                    &["start", unit],
                    "restore-service-state",
                    rollback_failed,
                )?;
            }
        }
        let step = match desired {
            Desired::Running => "start",
            Desired::Stopped => "stop",
        };
        let restored = change != Change::Reload;
        return Err(match (change, desired) {
            (Change::Replace, _) => activation_failed(step.into(), activation),
            (_, Desired::Running) => ProcessError::StartFailed {
                step: step.into(),
                restored,
                output: activation,
            },
            (_, Desired::Stopped) => ProcessError::StopFailed {
                step: step.into(),
                restored,
                output: activation,
            },
        });
    }
    let backup = backup_path(node, unit);
    let backup_left = change == Change::Replace && node.files.remove(&backup).is_err();
    Ok(Activated { backup_left })
}

#[cfg(test)]
#[path = "unit_tests.rs"]
mod tests;
