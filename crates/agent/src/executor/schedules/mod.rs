//! `schedule.*`: a Schedule is a systemd timer and a oneshot service in its Instance's container.
//!
//! - `schedule.create` writes the Schedule's script, service and timer and sets the timer to
//!   its desired state, restoring what it replaced on failure.
//! - `schedule.enable` and `schedule.disable` set the timer's state.
//! - `schedule.run` starts one run now; the timer keeps its state.
//! - `schedule.destroy` disables the timer and deletes the Schedule's files.
//! - `schedule.logs` reads the service's newest journal entries.
//! - Each run's end is written in the container by the service's `ExecStopPost`; the container's [`reporter`] sends it
//!   to the agent's socket as it lands, and [`runs`] queues it for the Hub's run record (Orbit's
//!   `schedule:complete`).
//! - `schedule.install_instance_definitions` installs a new Instance's Schedules (the Project's
//!   definitions) and removes any other Schedule its container holds, such as a seed's.
//!
//! Each call acts only on files that carry the Schedule's own marker.
//!
//! A production Instance's call (`"flavor": "production"`) acts in its live release container, under the release lock;
//! each release installs the Instance's Schedules with their timers disabled ([`install_release_definitions`]) and the
//! release switch hands the enabled timers over to the release that serves.
//!
//! Ported from the old Orbit agent, `apps/agent/src/commands/schedules.rs` (`install_at`,
//! `restore`, `settle`, `run_at`, `remove_at`, `owned`, `shared_orbit_directory`). The old
//! agent acted on its own node; here every step runs in the container through [`Guest`]. The
//! purge of other Schedules follows `apps/agent/crates/instance/src/prepare.rs`, which removes
//! every Schedule of a seed from its copy.

mod guest;
pub(crate) mod host;
pub mod reporter;
pub mod runs;
pub mod spec;

#[cfg(test)]
mod tests;

use orbit_proto::{
    ActionError, ScheduleDefinition as Definition, ScheduleTimerState as Desired,
    rpc::{ScheduleLogs, ScheduleLogsReply},
};

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use super::instance::{self, incus, render::APP_HOME, render::APP_USER};
use super::roles::instances;
use guest::{Container, Guest, Publication};
use spec::{ExecutionContext, Intent};

/// The most lines and bytes one `schedule.logs` read returns, as for `process.logs`.
pub const MAX_LOG_LINES: u32 = 1000;
pub const MAX_LOG_BYTES: usize = super::processes::MAX_LOG_BYTES;
/// The shell that runs a Schedule's command, as a login shell (Orbit's container Schedules).
const SHELL: &str = "/bin/bash";

/// Why a Schedule call failed. [`ScheduleError::code`] is stable.
#[derive(Debug, Clone, PartialEq)]
pub enum ScheduleError {
    Invalid {
        check: String,
    },
    TargetUnavailable {},
    /// The Instance's container exists but is not running (frozen asleep, or stopped).
    TargetInactive {
        status: String,
    },
    ArtifactConflict {},
    CalendarInvalid {},
    RollbackFailed {},
    NotFound {},
    Busy {},
    Failed {
        step: String,
    },
}

impl ScheduleError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "schedule.invalid",
            Self::TargetUnavailable {} => "schedule.target_unavailable",
            Self::TargetInactive { .. } => "schedule.target_inactive",
            Self::ArtifactConflict {} => "schedule.artifact_conflict",
            Self::CalendarInvalid {} => "schedule.calendar_invalid",
            Self::RollbackFailed {} => "schedule.rollback_failed",
            Self::NotFound {} => "schedule.not_found",
            Self::Busy {} => "schedule.run_active",
            Self::Failed { .. } => "schedule.failed",
        }
    }

    fn summary(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => "the Schedule request does not pass its checks",
            Self::TargetUnavailable {} => "the Schedule's user cannot enter its working directory",
            Self::TargetInactive { .. } => "the Instance container is not running",
            Self::ArtifactConflict {} => "a Schedule file exists that Orbit did not write",
            Self::CalendarInvalid {} => "systemd does not accept the Schedule calendar",
            Self::RollbackFailed {} => {
                "the step failed and restoring the previous state failed too"
            }
            Self::NotFound {} => "the Schedule has no units in the container",
            Self::Busy {} => "a run of the Schedule is still active",
            Self::Failed { .. } => "a Schedule step failed in the container",
        }
    }
}

impl std::fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.summary())?;
        match self {
            Self::Invalid { check } => write!(f, " ({check})"),
            Self::Failed { step } => write!(f, " (step {step})"),
            Self::TargetInactive { status } => write!(f, " ({status})"),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for ScheduleError {}
impl From<ScheduleError> for ActionError {
    fn from(error: ScheduleError) -> Self {
        Self::from_parts(
            error.to_string(),
            Some(error.code().into()),
            match &error {
                ScheduleError::Failed { step } => Some(step.clone()),
                _ => None,
            },
        )
    }
}

pub(crate) fn failed(step: &str) -> ScheduleError {
    ScheduleError::Failed { step: step.into() }
}

fn invalid(check: impl Into<String>) -> ScheduleError {
    ScheduleError::Invalid {
        check: check.into(),
    }
}

/// Where a Schedule's files are, by the agent's prefix.
pub struct Paths {
    pub script: String,
    pub service: String,
    pub timer: String,
    pub service_unit: String,
    pub timer_unit: String,
    /// The folder each ended run's record goes in, and this Schedule's record.
    pub runs: String,
    pub run: String,
    /// The folder a run that goes on keeps its start in ([`runs::starts_folder`]).
    pub starts: String,
    /// This Schedule's record once the reporter took it ([`runs::held_folder`]).
    pub held: String,
}

/// The system a Schedule lives on: its guest, the prefix of its names, and the ids of root.
pub struct Target<G> {
    pub guest: G,
    pub prefix: String,
    /// The owner of the units: root.
    pub uid: u32,
    pub gid: u32,
}

const UNITS: &str = "/etc/systemd/system";

pub(super) fn scripts_dir(prefix: &str) -> String {
    format!("/etc/{prefix}/schedules")
}

pub(super) fn candidates_dir(prefix: &str) -> String {
    format!("/etc/{prefix}/schedule-candidates")
}

pub(super) fn unit_prefix(prefix: &str) -> String {
    format!("{prefix}-schedule-")
}

impl<G: Guest> Target<G> {
    fn etc(&self) -> String {
        format!("/etc/{}", self.prefix)
    }

    fn scripts(&self) -> String {
        scripts_dir(&self.prefix)
    }

    /// Root's folder for the records of ended runs, one file per Schedule.
    fn runs(&self) -> String {
        runs::folder(&self.prefix)
    }

    fn candidates(&self) -> String {
        candidates_dir(&self.prefix)
    }

    /// Every Schedule unit starts with this.
    fn unit_prefix(&self) -> String {
        unit_prefix(&self.prefix)
    }

    pub fn paths(&self, id: &str) -> Result<Paths, ScheduleError> {
        if !spec::valid_id(id) {
            return Err(invalid("the Schedule id is a UUID"));
        }
        let service_unit = format!("{}{id}.service", self.unit_prefix());
        let timer_unit = format!("{}{id}.timer", self.unit_prefix());
        Ok(Paths {
            script: format!("{}/{id}.sh", self.scripts()),
            service: format!("{UNITS}/{service_unit}"),
            timer: format!("{UNITS}/{timer_unit}"),
            service_unit,
            timer_unit,
            runs: self.runs(),
            run: format!("{}/{id}", self.runs()),
            starts: runs::starts_folder(&self.prefix),
            held: format!("{}/{id}", runs::held_folder(&self.prefix)),
        })
    }

    /// Whether the file is Orbit's: absent is fine; present must be a regular file with the
    /// mode, owner and marker.
    fn owned(
        &mut self,
        path: &str,
        group: u32,
        mode: u32,
        marker: &str,
    ) -> Result<bool, ScheduleError> {
        self.previous_file(path, group, mode, marker)
            .map(|file| file.is_some())
    }

    /// `/etc/<prefix>` is root's, passable by every account, and nothing else.
    fn shared_orbit_directory(&mut self) -> Result<(), ScheduleError> {
        let directory = self.etc();
        match self.guest.meta(&directory) {
            Ok(Some(meta)) if !meta.directory || meta.uid != self.uid || meta.gid != self.gid => {
                return Err(ScheduleError::ArtifactConflict {});
            }
            Ok(Some(_)) => {}
            Ok(None) => self
                .guest
                .make_dir(&directory)
                .map_err(|_| ScheduleError::ArtifactConflict {})?,
            Err(_) => return Err(failed("inspect-artifacts")),
        }
        self.guest
            .chmod(&directory, 0o711)
            .map_err(|_| ScheduleError::ArtifactConflict {})
    }

    /// Installs the container's run [`reporter`] and starts its path unit. A repeat with the files in place changes
    /// nothing and runs no command in the container. Answers whether anything changed.
    pub fn ensure_reporter(&mut self) -> Result<bool, ScheduleError> {
        self.shared_orbit_directory()?;
        let (uid, gid) = (self.uid, self.gid);
        let mut changed = false;
        for file in reporter::files(&self.prefix) {
            let current = match self.guest.meta(&file.path) {
                Ok(Some(meta))
                    if meta.regular
                        && meta.uid == uid
                        && meta.gid == gid
                        && meta.mode & 0o7777 == file.mode =>
                {
                    self.guest.read(&file.path).ok()
                }
                Ok(_) => None,
                Err(_) => return Err(failed("reporter")),
            };
            if current.as_deref() != Some(file.content.as_str()) {
                self.guest
                    .write(&file.path, &file.content, uid, gid, file.mode)
                    .map_err(|_| failed("reporter"))?;
                changed = true;
            }
        }
        let unit = reporter::path_unit(&self.prefix);
        let wanted = format!("{UNITS}/paths.target.wants/{unit}");
        let enabled = matches!(self.guest.meta(&wanted), Ok(Some(_)));
        if !(changed || !enabled) {
            return Ok(false);
        }
        if self.guest.start_reporter(&unit) {
            Ok(true)
        } else {
            Err(failed("reporter"))
        }
    }

    /// Gives every installed service the current run hooks, so its runs report their start and what started them. The
    /// command, the timer and a run that goes on stay as they are. Answers whether anything changed.
    pub fn refresh_hooks(&mut self) -> Result<bool, ScheduleError> {
        let (uid, gid) = (self.uid, self.gid);
        let mut replaced = Vec::new();
        for id in self.installed_ids()? {
            let paths = self.paths(&id)?;
            // `schedule.create` refuses a file Orbit did not write; here it stays as it is.
            let Ok(Some(service)) =
                self.previous_file(&paths.service, gid, 0o644, &spec::unit_marker(&id))
            else {
                continue;
            };
            let current = spec::with_current_hooks(&service, &paths, &id);
            if current != service {
                self.guest
                    .write(&paths.service, &current, uid, gid, 0o644)
                    .map_err(|_| failed("run-hooks"))?;
                replaced.push((paths.service, service));
            }
        }
        if replaced.is_empty() {
            return Ok(false);
        }
        if self.guest.systemctl(&["daemon-reload"]) {
            return Ok(true);
        }
        // The next converge finds them old, and so reloads.
        for (path, service) in &replaced {
            let _ = self.guest.write(path, service, uid, gid, 0o644);
        }
        Err(failed("run-hooks"))
    }

    fn previous_file(
        &mut self,
        path: &str,
        group: u32,
        mode: u32,
        marker: &str,
    ) -> Result<Option<String>, ScheduleError> {
        let Some(meta) = self
            .guest
            .meta(path)
            .map_err(|_| failed("inspect-artifacts"))?
        else {
            return Ok(None);
        };
        if meta.regular
            && meta.uid == self.uid
            && meta.gid == group
            && meta.mode & 0o7777 == mode
            && let Ok(text) = self.guest.read(path)
            && text.lines().any(|line| line == marker)
        {
            return Ok(Some(text));
        }
        Err(ScheduleError::ArtifactConflict {})
    }

    fn restore(&mut self, paths: &Paths, previous: &Previous, group: u32) -> bool {
        self.guest
            .systemctl(&["disable", "--now", &paths.timer_unit]);
        let mut restored = true;
        let (uid, gid) = (self.uid, self.gid);
        for (path, content, file_group, mode) in [
            (&paths.script, &previous.script, group, 0o750),
            (&paths.service, &previous.service, gid, 0o644),
            (&paths.timer, &previous.timer, gid, 0o644),
        ] {
            restored &= match content {
                Some(content) => self
                    .guest
                    .write(path, content, uid, file_group, mode)
                    .is_ok(),
                None => self.guest.remove(path).is_ok(),
            };
        }
        let state = previous
            .timer
            .as_ref()
            .map(|_| (previous.enabled, previous.active));
        restored & self.guest.restore_state(&paths.timer_unit, state)
    }

    /// Writes the Schedule's units and sets its timer; a repeat with the same intent changes no
    /// file.
    pub fn install(&mut self, input: &Intent) -> Result<(), ScheduleError> {
        let paths = self.paths(&input.id)?;
        input.context.validate()?;
        let preparation = self.guest.prepare(input, &paths.timer_unit)?;
        let group = preparation.group;
        let artifacts = spec::render(input, &paths)?;
        let (unit_marker, script_marker) =
            (spec::unit_marker(&input.id), spec::script_marker(&input.id));
        let gid = self.gid;
        let previous = Previous {
            script: self.previous_file(&paths.script, group, 0o750, &script_marker)?,
            service: self.previous_file(&paths.service, gid, 0o644, &unit_marker)?,
            timer: self.previous_file(&paths.timer, gid, 0o644, &unit_marker)?,
            enabled: preparation.enabled,
            active: preparation.active,
        };
        if !preparation.calendar_valid {
            return Err(ScheduleError::CalendarInvalid {});
        }
        if self.guest.container_reporter() {
            self.ensure_reporter()?;
        } else {
            self.shared_orbit_directory()?;
        }
        let already_set = match input.desired {
            Desired::Enabled => preparation.enabled && preparation.active,
            Desired::Disabled => preparation.disabled,
        };
        if already_set
            && previous.script.as_deref() == Some(artifacts.script.as_str())
            && previous.service.as_deref() == Some(artifacts.service.as_str())
            && previous.timer.as_deref() == Some(artifacts.timer.as_str())
        {
            return Ok(());
        }
        let candidates = self.candidates();
        let script = format!("{candidates}/{}.sh", input.id);
        let service = format!("{candidates}/{}", paths.service_unit);
        let timer = format!("{candidates}/{}", paths.timer_unit);
        let result = (|| -> Result<(), ScheduleError> {
            for (directory, mode) in [(self.scripts(), 0o755), (candidates, 0o700)] {
                self.guest
                    .make_dirs(&directory)
                    .map_err(|_| failed("install"))?;
                self.guest
                    .chmod(&directory, mode)
                    .map_err(|_| failed("install"))?;
            }
            for (path, contents, gid, mode) in [
                (&script, &artifacts.script, group, 0o750),
                (&service, &artifacts.service, self.gid, 0o644),
                (&timer, &artifacts.timer, self.gid, 0o644),
            ] {
                self.guest
                    .stage(path, contents, self.uid, gid, mode)
                    .map_err(|_| failed("install"))?;
            }
            self.guest.publish(Publication {
                paths: &paths,
                script: &script,
                service: &service,
                timer: &timer,
                enabled: input.desired == Desired::Enabled,
            })
        })();
        if result.is_err() {
            for candidate in [&script, &service, &timer] {
                let _ = self.guest.remove(candidate);
            }
            if !self.restore(&paths, &previous, group) {
                return Err(ScheduleError::RollbackFailed {});
            }
        }
        result
    }

    /// The timer must be the Schedule's own.
    fn require_timer(&mut self, paths: &Paths, id: &str) -> Result<(), ScheduleError> {
        let gid = self.gid;
        if self.owned(&paths.timer, gid, 0o644, &spec::unit_marker(id))? {
            Ok(())
        } else {
            Err(ScheduleError::NotFound {})
        }
    }

    /// Enables and starts the timer, or stops and disables it.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), ScheduleError> {
        let paths = self.paths(id)?;
        self.require_timer(&paths, id)?;
        if self.guest.settle(&paths.timer_unit, enabled) {
            Ok(())
        } else {
            Err(failed(if enabled { "enable" } else { "disable" }))
        }
    }

    /// The context of the installed script, which must be the Schedule's own.
    fn installed_context(
        &mut self,
        id: &str,
        group: &str,
    ) -> Result<(Paths, ExecutionContext), ScheduleError> {
        let paths = self.paths(id)?;
        let group = self
            .guest
            .group_id(group)
            .ok_or_else(|| failed("schedule-group"))?;
        let script = self
            .previous_file(&paths.script, group, 0o750, &spec::script_marker(id))?
            .ok_or(ScheduleError::NotFound {})?;
        let (context, _) = spec::execution(&script, id)?;
        Ok((paths, context))
    }

    /// Starts one run without waiting for it.
    pub fn run(&mut self, id: &str, group: &str) -> Result<(), ScheduleError> {
        let (paths, context) = self.installed_context(id, group)?;
        self.guest.start_service(
            &context.user,
            &context.working_directory,
            &paths.service_unit,
        )
    }

    /// Disables the timer and deletes the files. A cascade removes the Schedule while a run is
    /// active; a standalone removal waits for it. Answers whether any file was there.
    pub fn remove(&mut self, id: &str, group: &str, cascade: bool) -> Result<bool, ScheduleError> {
        let paths = self.paths(id)?;
        let group = self.guest.group_id(group).unwrap_or(u32::MAX);
        let (unit_marker, gid) = (spec::unit_marker(id), self.gid);
        let script = self.owned(&paths.script, group, 0o750, &spec::script_marker(id))?;
        let service = self.owned(&paths.service, gid, 0o644, &unit_marker)?;
        let timer_present = self.owned(&paths.timer, gid, 0o644, &unit_marker)?;
        self.guest.quiesce(&paths, timer_present, cascade)?;
        for path in [
            &paths.timer,
            &paths.service,
            &paths.script,
            &paths.run,
            &paths.held,
        ] {
            if self.guest.remove(path).is_err() {
                return Err(failed("remove"));
            }
        }
        self.guest.finish_removal(&paths)?;
        Ok(script || service || timer_present)
    }

    /// The service's newest `lines` journal entries, newest first, and whether a limit left out older entries.
    pub fn logs(&mut self, id: &str, lines: u32) -> Result<ScheduleLogsReply, ScheduleError> {
        let paths = self.paths(id)?;
        if !(1..=MAX_LOG_LINES).contains(&lines) {
            return Err(invalid("the line count is 1 to 1,000"));
        }
        let gid = self.gid;
        if !self.owned(&paths.service, gid, 0o644, &spec::unit_marker(id))? {
            return Err(ScheduleError::NotFound {});
        }
        // One entry more than asked shows whether older entries were left out.
        let bytes = self
            .guest
            .journal(&paths.service_unit, lines as usize + 1, MAX_LOG_BYTES)
            .map_err(|_| failed("logs"))?;
        let (output, truncated) = newest_entries(&bytes, lines as usize, MAX_LOG_BYTES);
        Ok(ScheduleLogsReply {
            unit: paths.service_unit,
            output,
            truncated,
        })
    }

    /// The ids of every Schedule with a file in the container.
    pub fn installed_ids(&mut self) -> Result<Vec<String>, ScheduleError> {
        let unit_prefix = self.unit_prefix();
        let mut ids = Vec::new();
        let units = self
            .guest
            .list(UNITS)
            .map_err(|_| failed("inspect-artifacts"))?;
        let scripts = self
            .guest
            .list(&self.scripts())
            .map_err(|_| failed("inspect-artifacts"))?;
        let unit_ids = units.iter().filter_map(|name| {
            let rest = name.strip_prefix(&unit_prefix)?;
            rest.strip_suffix(".service")
                .or_else(|| rest.strip_suffix(".timer"))
        });
        let script_ids = scripts.iter().filter_map(|name| name.strip_suffix(".sh"));
        for id in unit_ids.chain(script_ids) {
            if spec::valid_id(id) && !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }
}

/// The first `entries` journal entries of `bytes` (newest first; a line that starts with a space continues its
/// entry), and whether more were there or the read stopped at `max_bytes`.
fn newest_entries(bytes: &[u8], entries: usize, max_bytes: usize) -> (String, bool) {
    let mut seen = 0;
    let mut at = 0;
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        if line.first() != Some(&b' ') {
            seen += 1;
            if seen > entries {
                return (String::from_utf8_lossy(&bytes[..at]).into_owned(), true);
            }
        }
        at += line.len();
    }
    let truncated = bytes.len() >= max_bytes;
    let end = if truncated {
        bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
    } else {
        bytes.len()
    };
    (
        String::from_utf8_lossy(&bytes[..end]).into_owned(),
        truncated,
    )
}

/// What an install replaces, so a failure can put it back.
struct Previous {
    script: Option<String>,
    service: Option<String>,
    timer: Option<String>,
    enabled: bool,
    active: bool,
}

// ---- actions ----

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, ActionError> {
    T::deserialize(params).map_err(|e| ActionError::from(invalid(format!("invalid params: {e}"))))
}

/// Where a Schedule call acts, and its params without `flavor`.
struct Placed {
    production: bool,
    params: Value,
}

fn placed(params: &Value) -> Result<Placed, ActionError> {
    let mut params = params.clone();
    let production = match params.as_object_mut().and_then(|o| o.remove("flavor")) {
        None => false,
        Some(f) if f == "production" => true,
        Some(_) => return Err(invalid("params.flavor must be production").into()),
    };
    Ok(Placed { production, params })
}

#[derive(Debug, Deserialize)]
struct CreateParams {
    instance_id: Option<u64>,
    user: Option<String>,
    #[serde(flatten)]
    definition: Definition,
}

#[derive(Debug, Deserialize)]
struct TargetParams {
    instance_id: Option<u64>,
    user: Option<String>,
    schedule_id: String,
}

#[derive(Debug, Deserialize)]
struct DestroyParams {
    instance_id: Option<u64>,
    user: Option<String>,
    schedule_id: String,
    /// Remove the Schedule while a run is active (the Instance goes too).
    #[serde(default)]
    cascade: bool,
}

#[derive(Debug, Deserialize)]
struct DefinitionsParams {
    instance_id: u64,
    schedules: Vec<Definition>,
}

/// The intent of a Definition in an Instance container: the app account runs it, as it runs the
/// Processes, through a login shell with the container's `PATH`.
fn intent(path: &str, d: &Definition) -> Result<Intent, ScheduleError> {
    if !instance::in_workspace(&d.working_directory) {
        return Err(invalid("the working directory is inside the workspace"));
    }
    Ok(Intent {
        id: d.schedule_id.clone(),
        context: ExecutionContext {
            user: APP_USER.into(),
            group: APP_USER.into(),
            home: APP_HOME.into(),
            working_directory: d.working_directory.clone(),
            shell: SHELL.into(),
            login_shell: true,
        },
        path: path.into(),
        desired: d.desired,
        calendar: d.calendar.clone(),
        command: d.command.clone(),
        timeout_seconds: d.timeout_seconds,
    })
}

/// A Schedule's container: the development Instance's, or the production Instance's live release (held under its
/// release lock until the call ends). It must exist.
struct Held {
    target: Target<Container>,
    path: String,
    _live: Option<instance::Live>,
}

/// A missing container is `schedule.target_unavailable`; a frozen (asleep) or stopped one is
/// `schedule.target_inactive`, so no guest command waits on `incus exec` into it.
fn check_container_running(status: Option<&str>) -> Result<(), ScheduleError> {
    match status {
        None => Err(ScheduleError::TargetUnavailable {}),
        Some("Running") => Ok(()),
        Some(other) => Err(ScheduleError::TargetInactive {
            status: other.to_owned(),
        }),
    }
}

/// The Instance's container (or a production Instance's live release), which must exist and run.
fn container(ctx: &Context, instance_id: u64, production: bool) -> Result<Held, ActionError> {
    let (project, name, live) = if production {
        let live = instance::live(ctx, instance_id)?.ok_or(ScheduleError::TargetUnavailable {})?;
        instance::ensure_live_awake(ctx, instance_id, &live)?;
        (live.project.clone(), live.name.clone(), Some(live))
    } else {
        (
            instance::project_of(&ctx.roles, instance_id)?,
            instance::container_name(instance_id),
            None,
        )
    };
    let target = running_target(ctx, project, name)?;
    let rt = instance::runtime(&target.guest.project, &target.guest.name)?;
    Ok(Held {
        target,
        path: instances::path_for(&ctx.roles, &rt),
        _live: live,
    })
}

fn running_target(
    ctx: &Context,
    project: String,
    name: String,
) -> Result<Target<Container>, ActionError> {
    let found = incus::instance(&project, &name)?;
    check_container_running(found.as_ref().map(|c| c.status.as_str()))?;
    Ok(Target {
        guest: Container { project, name },
        prefix: ctx.roles.prefix.clone(),
        uid: 0,
        gid: 0,
    })
}

/// Puts the run [`reporter`] and the current run hooks in an existing running container that holds Schedules, as
/// `schedule.create` does (node converge, for containers whose Schedules came before them). Answers whether anything
/// changed.
pub fn converge_reporter(prefix: &str, project: &str, name: &str) -> Result<bool, String> {
    let mut target = Target {
        guest: Container {
            project: project.into(),
            name: name.into(),
        },
        prefix: prefix.into(),
        uid: 0,
        gid: 0,
    };
    let scripts = target.scripts();
    let has_schedules = target
        .guest
        .list(&scripts)
        .map_err(|error| format!("list {scripts}: {error}"))?
        .iter()
        .any(|name| name.ends_with(".sh"));
    if !has_schedules {
        return Ok(false);
    }
    let reporter = target.ensure_reporter().map_err(|e| e.to_string())?;
    let hooks = target.refresh_hooks().map_err(|e| e.to_string())?;
    Ok(reporter || hooks)
}

/// The timer state verified by the publication or enable operation.
fn timer_state(paths: &Paths, enabled: bool) -> Value {
    json!({"service": paths.service_unit, "timer": paths.timer_unit, "enabled": enabled, "active": enabled})
}

fn create<G: Guest>(t: &mut Target<G>, path: &str, d: &Definition) -> Result<Value, ScheduleError> {
    let input = intent(path, d)?;
    t.install(&input)?;
    let paths = t.paths(&d.schedule_id)?;
    Ok(timer_state(&paths, input.desired == Desired::Enabled))
}

/// Params [`CreateParams`]. Answers `{service, timer, enabled, active}`.
pub fn create_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let placed = placed(params)?;
    let p: CreateParams = parse(&placed.params)?;
    if let Some(id) = p.instance_id {
        let mut held = container(ctx, id, placed.production)?;
        return create(&mut held.target, &held.path, &p.definition).map_err(ActionError::from);
    }
    let _hold = host::hold();
    let mut target = host::target(&ctx.roles.prefix);
    let user = node_user(p.user.as_deref(), placed.production)?;
    let d = p.definition;
    let input = Intent {
        id: d.schedule_id,
        context: host::context(user, &d.working_directory)?,
        path: "/usr/local/bin:/usr/bin:/bin".into(),
        desired: d.desired,
        calendar: d.calendar,
        command: d.command,
        timeout_seconds: d.timeout_seconds,
    };
    target.install(&input)?;
    Ok(timer_state(
        &target.paths(&input.id)?,
        input.desired == Desired::Enabled,
    ))
}

fn node_user(user: Option<&str>, production: bool) -> Result<&str, ActionError> {
    user.filter(|_| !production)
        .ok_or_else(|| invalid("a Node schedule needs a user").into())
}

fn set_enabled_action(ctx: &Context, params: &Value, enabled: bool) -> Result<Value, ActionError> {
    let placed = placed(params)?;
    let p: TargetParams = parse(&placed.params)?;
    fn enable(t: &mut Target<impl Guest>, id: &str, enabled: bool) -> Result<Value, ScheduleError> {
        t.set_enabled(id, enabled)?;
        Ok(timer_state(&t.paths(id)?, enabled))
    }
    if let Some(id) = p.instance_id {
        let mut held = container(ctx, id, placed.production)?;
        Ok(enable(&mut held.target, &p.schedule_id, enabled)?)
    } else {
        node_user(p.user.as_deref(), placed.production)?;
        let _hold = host::hold();
        Ok(enable(
            &mut host::target(&ctx.roles.prefix),
            &p.schedule_id,
            enabled,
        )?)
    }
}

/// Params [`TargetParams`]. Enables and starts the timer. Answers `{service, timer, enabled, active}`.
pub fn enable_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    set_enabled_action(ctx, params, true)
}

/// Params [`TargetParams`]. Stops and disables the timer; a run that started finishes.
pub fn disable_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    set_enabled_action(ctx, params, false)
}

/// Params [`TargetParams`]. Starts one run now. Answers `{service}`.
pub fn run_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let placed = placed(params)?;
    let p: TargetParams = parse(&placed.params)?;
    let paths = if let Some(id) = p.instance_id {
        let mut held = container(ctx, id, placed.production)?;
        held.target.run(&p.schedule_id, APP_USER)?;
        held.target.paths(&p.schedule_id)?
    } else {
        let _hold = host::hold();
        let mut target = host::target(&ctx.roles.prefix);
        let user = node_user(p.user.as_deref(), placed.production)?;
        let group = host::context(user, "/")?.group;
        target.run(&p.schedule_id, &group)?;
        target.paths(&p.schedule_id)?
    };
    Ok(json!({"service": paths.service_unit}))
}

/// Params [`DestroyParams`]. Answers whether the Schedule had files.
pub fn destroy_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let placed = placed(params)?;
    let p: DestroyParams = parse(&placed.params)?;
    let removed = if let Some(id) = p.instance_id {
        let mut held = container(ctx, id, placed.production)?;
        held.target.remove(&p.schedule_id, APP_USER, p.cascade)?
    } else {
        let user = node_user(p.user.as_deref(), placed.production)?;
        let _hold = host::hold();
        let mut target = host::target(&ctx.roles.prefix);
        let group = host::context(user, "/")?.group;
        target.remove(&p.schedule_id, &group, false)?
    };
    Ok(json!({"removed": removed}))
}

/// Reads a Schedule's log over Core NATS. Redact before replying so journal secrets stay off the bus.
pub fn logs_call(ctx: &Context, call: &ScheduleLogs) -> Result<ScheduleLogsReply, String> {
    let result = if let Some(id) = call.instance_id {
        let (project, name) = if call.production {
            instance::live_name(ctx, id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| ScheduleError::TargetUnavailable {}.to_string())?
        } else {
            (
                instance::project_of(&ctx.roles, id)?,
                instance::container_name(id),
            )
        };
        running_target(ctx, project, name)
            .map_err(|error| error.to_string())?
            .logs(&call.schedule_id, call.lines)
    } else if call.production {
        return Err(ScheduleError::TargetUnavailable {}.to_string());
    } else {
        host::target(&ctx.roles.prefix).logs(&call.schedule_id, call.lines)
    };
    let mut reply = result.map_err(|error| error.to_string())?;
    reply.output =
        orbit_redact::redact_credentials(&orbit_redact::redact_values(&reply.output, &call.redact));
    bound_log_reply(&mut reply);
    Ok(reply)
}

/// Keep the encoded reply within the standing NATS server's 1 MiB payload limit. Leave space
/// for the reply envelope, unit name and truncation flag.
fn bound_log_reply(reply: &mut ScheduleLogsReply) {
    let mut remaining = MAX_LOG_BYTES - 1024;
    for (offset, ch) in reply.output.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        let Some(left) = remaining.checked_sub(bytes) else {
            reply.output.truncate(offset);
            reply.truncated = true;
            return;
        };
        remaining = left;
    }
}

fn install_definitions<G: Guest>(
    t: &mut Target<G>,
    path: &str,
    definitions: &[Definition],
) -> Result<Value, ScheduleError> {
    let intents = definitions
        .iter()
        .map(|d| intent(path, d))
        .collect::<Result<Vec<_>, _>>()?;
    for (i, d) in definitions.iter().enumerate() {
        t.paths(&d.schedule_id)?;
        if definitions[..i]
            .iter()
            .any(|o| o.schedule_id == d.schedule_id)
        {
            return Err(invalid("each Schedule id appears once"));
        }
    }
    let mut removed = Vec::new();
    for id in t.installed_ids()? {
        if !definitions.iter().any(|d| d.schedule_id == id) {
            t.remove(&id, APP_USER, true)?;
            removed.push(id);
        }
    }
    let mut installed = Vec::new();
    for intent in &intents {
        t.install(intent)?;
        installed.push(intent.id.clone());
    }
    Ok(json!({"installed": installed, "removed": removed}))
}

/// Params [`DefinitionsParams`]. Removes every Schedule of the container that is not in the
/// list, then installs each one in order. Answers `{installed, removed}` (ids).
pub fn install_instance_definitions_action(
    ctx: &Context,
    params: &Value,
) -> Result<Value, ActionError> {
    let p: DefinitionsParams = parse(params)?;
    let mut held = container(ctx, p.instance_id, false)?;
    install_definitions(&mut held.target, &held.path, &p.schedules).map_err(ActionError::from)
}

/// Installs a production Instance's Schedules in release container `name`, as
/// [`install_instance_definitions_action`] does: every other Schedule goes. Each timer is installed disabled, whatever
/// its desired state, because only the release that serves runs timers. Answers each timer unit and whether the live
/// release runs it.
pub fn install_release_definitions(
    project: &str,
    name: &str,
    prefix: &str,
    path: &str,
    schedules: &[Definition],
) -> Result<Vec<(String, bool)>, ActionError> {
    let mut t = Target {
        guest: Container {
            project: project.to_owned(),
            name: name.to_owned(),
        },
        prefix: prefix.to_owned(),
        uid: 0,
        gid: 0,
    };
    release_definitions(&mut t, path, schedules).map_err(ActionError::from)
}

fn release_definitions<G: Guest>(
    t: &mut Target<G>,
    path: &str,
    definitions: &[Definition],
) -> Result<Vec<(String, bool)>, ScheduleError> {
    let stopped: Vec<Definition> = definitions
        .iter()
        .map(|d| Definition {
            desired: Desired::Disabled,
            ..d.clone()
        })
        .collect();
    install_definitions(t, path, &stopped)?;
    definitions
        .iter()
        .map(|d| {
            Ok((
                t.paths(&d.schedule_id)?.timer_unit,
                d.desired == Desired::Enabled,
            ))
        })
        .collect()
}
