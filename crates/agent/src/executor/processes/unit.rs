//! A Process's systemd unit on its node. Each call acts only on a unit that carries the
//! Process's own marker, the line `X-Orbit-Process-ID=<id>`.
//!
//! A unit change writes a candidate that `systemd-analyze verify` accepts ([`stage`]), then
//! publishes it with a backup of the unit it replaces, reloads systemd, sets the desired state,
//! and restores the previous unit when that fails ([`activate`]).
//!
//! Ported from the old Orbit agent, `apps/agent/src/commands/processes.rs` (systemd part).

use std::{
    fmt, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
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
}

/// The most of standard error an error message keeps.
const MAX_ERROR_STDERR: usize = 2048;

impl ProcessError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "process.invalid",
            Self::NameCollision { .. } => "process.name_collision",
            Self::NotFound { .. } => "process.not_found",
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
        }
    }

    fn summary(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "the Process request does not pass its checks",
            Self::NameCollision { .. } => "a unit with the Process's name is not the Process's own",
            Self::NotFound { .. } => "the Process has no unit",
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
        let stderr = output.stderr.trim();
        if !stderr.is_empty() {
            let start = stderr.len().saturating_sub(MAX_ERROR_STDERR);
            let start = (start..=stderr.len())
                .find(|i| stderr.is_char_boundary(*i))
                .unwrap_or(stderr.len());
            write!(f, ": {}", &stderr[start..])?;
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

fn start_failed(step: String, output: Output) -> ProcessError {
    ProcessError::StartFailed {
        step,
        restored: false,
        output,
    }
}
fn stop_failed(step: String, output: Output) -> ProcessError {
    ProcessError::StopFailed {
        step,
        restored: false,
        output,
    }
}
fn restart_failed(step: String, output: Output) -> ProcessError {
    ProcessError::RestartFailed { step, output }
}
fn remove_failed(step: String, output: Output) -> ProcessError {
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

/// The programs a call runs: `systemctl` and `systemd-analyze`. Tests answer for them.
pub trait Programs {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output;
}

/// The most of each stream a failed step keeps.
const MAX_STREAM_BYTES: usize = 64 * 1024;

fn tail(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(MAX_STREAM_BYTES)..]).into_owned()
}

pub struct System;

impl Programs for System {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        match Process::new(program)
            .args(arguments)
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => Output {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: tail(&output.stdout),
                stderr: tail(&output.stderr),
            },
            Err(error) => Output {
                exit_code: 127,
                stdout: String::new(),
                stderr: format!("{program}: {error}"),
            },
        }
    }
}

/// Where the calls find units and candidates, how unit names start, and how they run
/// programs. Tests point the folders at a sandbox.
pub struct Node<P> {
    /// The name prefix (`ORBIT_NAME_PREFIX`): units are `<prefix>-process-<id>-<name>.service`.
    pub prefix: String,
    pub units: PathBuf,
    pub candidates: PathBuf,
    pub programs: P,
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

/// Whether `name` is a Process name: 1 to 63 lowercase letters, digits or inner hyphens.
pub fn valid_process_name(name: &str) -> bool {
    let lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=63).contains(&name.len())
        && name.bytes().next().is_some_and(lower)
        && name.bytes().last().is_some_and(lower)
        && name.bytes().all(|b| lower(b) || b == b'-')
}

/// The Process's unit, `<prefix>-process-<id>-<name>.service`, when the id and name are valid.
pub fn unit_name(prefix: &str, process_id: u64, name: &str) -> Result<String, ProcessError> {
    if process_id == 0 || !valid_process_name(name) {
        return Err(invalid("the unit name belongs to the Process"));
    }
    Ok(format!("{prefix}-process-{process_id}-{name}.service"))
}

impl<P: Programs> Node<P> {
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
    fn owned_unit(
        &self,
        process_id: u64,
        unit: &str,
        step: &str,
        fail: Fail,
    ) -> Result<Option<String>, ProcessError> {
        let path = self.units.join(unit);
        match fs::read_to_string(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(fail(step.into(), Output::io(&error))),
            Ok(text) if marked(&text, process_id) => Ok(Some(text)),
            Ok(_) => Err(ProcessError::NameCollision {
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
        let output = self.run("systemctl", &["is-active", unit]);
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

    fn daemon_reload(&mut self) -> Output {
        self.run("systemctl", &["daemon-reload"])
    }

    /// Whether the unit exists and is the Process's own; an error when it exists and is not.
    pub fn owns_unit(
        &self,
        process_id: u64,
        unit: &str,
        step: &str,
        fail: Fail,
    ) -> Result<bool, ProcessError> {
        Ok(self.owned_unit(process_id, unit, step, fail)?.is_some())
    }
}

/// The unit's state.
pub fn status<P: Programs>(
    node: &mut Node<P>,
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
pub fn control<P: Programs>(
    node: &mut Node<P>,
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
        Control::Start => node.must("systemctl", &["enable", "--now", unit], step, fail)?,
        Control::Stop => node.must("systemctl", &["disable", "--now", unit], step, fail)?,
        Control::Restart => {
            node.must("systemctl", &["enable", unit], "restart-enable", fail)?;
            node.must("systemctl", &["restart", unit], step, fail)?
        }
    };
    Ok(())
}

/// Stops, disables and deletes the Process's unit. A Process without a unit is already gone.
/// Returns whether a unit was removed.
pub fn remove<P: Programs>(
    node: &mut Node<P>,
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
    match fs::remove_file(node.units.join(unit)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(remove_failed("remove-unit".into(), Output::io(&error)));
        }
        _ => {}
    }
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
}

fn candidate_path<P>(node: &Node<P>, unit: &str) -> PathBuf {
    node.candidates.join(unit)
}

fn backup_path<P>(node: &Node<P>, unit: &str) -> PathBuf {
    node.candidates.join(format!(".{unit}.backup"))
}

/// Writes a root-owned file with `mode` and syncs it.
pub fn write_root_file(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Writes a candidate unit that `systemd-analyze verify` accepts, unless the Process's unit
/// already has `content`.
pub fn stage<P: Programs>(
    node: &mut Node<P>,
    process_id: u64,
    unit: &str,
    content: &str,
) -> Result<Staged, ProcessError> {
    let current = node.owned_unit(process_id, unit, "inspect-unit", converge_failed)?;
    if current.as_deref() == Some(content) {
        return Ok(Staged {
            staged: false,
            previous: true,
        });
    }
    let io_fail = |step: &str, error: io::Error| converge_failed(step.into(), Output::io(&error));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&node.candidates)
        .and_then(|()| fs::set_permissions(&node.candidates, fs::Permissions::from_mode(0o755)))
        .map_err(|error| io_fail("prepare-unit-candidate", error))?;
    let candidate = candidate_path(node, unit);
    write_root_file(&candidate, content, 0o644).map_err(|error| io_fail("stage-unit", error))?;
    let candidate_text = candidate.display().to_string();
    let verified = node.run("systemd-analyze", &["verify", &candidate_text]);
    if !verified.ok() {
        let _ = fs::remove_file(&candidate);
        return Err(ProcessError::CandidateInvalid {
            step: "verify-unit".into(),
            artifact: unit.into(),
            output: verified,
        });
    }
    Ok(Staged {
        staged: true,
        previous: current.is_some(),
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

impl<P: Programs> Node<P> {
    /// Puts back what a publication replaced: the backup over the unit, or no unit.
    fn restore_unit(&mut self, unit: &str, change: Change) -> Result<(), ProcessError> {
        let path = self.units.join(unit);
        let restored = match change {
            Change::Replace => fs::rename(backup_path(self, unit), &path),
            _ => match fs::remove_file(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        };
        restored.map_err(|error| rollback_failed("restore-unit".into(), Output::io(&error)))?;
        let reload = self.daemon_reload();
        if !reload.ok() {
            return Err(rollback_failed("rollback-daemon-reload".into(), reload));
        }
        Ok(())
    }

    fn desired_state(&mut self, unit: &str, desired: Desired) -> Output {
        if desired == Desired::Stopped {
            return self.run("systemctl", &["disable", "--now", unit]);
        }
        let enable = self.run("systemctl", &["enable", unit]);
        if !enable.ok() {
            return enable;
        }
        self.run("systemctl", &["restart", unit])
    }
}

/// Publishes the staged candidate (or reloads), sets the desired state, and puts the previous
/// unit and state back when that fails.
pub fn activate<P: Programs>(
    node: &mut Node<P>,
    unit: &str,
    change: Change,
    desired: Desired,
) -> Result<Activated, ProcessError> {
    let path = node.units.join(unit);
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
                copy_preserving(&path, &backup_path(node, unit))
                    .map_err(|error| converge_failed("backup-unit".into(), Output::io(&error)))?;
            }
            fs::rename(candidate_path(node, unit), &path)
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
        if change == Change::Replace {
            let arguments: &[&str] = match desired {
                Desired::Stopped => &["disable", "--now", unit],
                Desired::Running => &["enable", "--now", unit],
            };
            node.must(
                "systemctl",
                arguments,
                "restore-service-state",
                rollback_failed,
            )?;
        }
        return Err(match desired {
            Desired::Running => ProcessError::StartFailed {
                step: "start".into(),
                restored: true,
                output: activation,
            },
            Desired::Stopped => ProcessError::StopFailed {
                step: "stop".into(),
                restored: true,
                output: activation,
            },
        });
    }
    let backup_left = change == Change::Replace
        && match fs::remove_file(backup_path(node, unit)) {
            Err(error) => error.kind() != io::ErrorKind::NotFound,
            Ok(()) => false,
        };
    Ok(Activated { backup_left })
}

#[cfg(test)]
#[path = "unit_tests.rs"]
mod tests;
