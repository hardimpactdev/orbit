//! The typed file and command calls that install Schedule units in an Instance container.

use std::io;
use std::time::{Duration, Instant};

use orbit_incus::{Executed, FileKind, FileOwner, FilePath, Local, LocalCommand};

use super::{Paths, ScheduleError, failed, spec::Intent};

/// What `lstat` tells about a path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Meta {
    pub regular: bool,
    pub directory: bool,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

pub struct Prepare {
    pub group: u32,
    pub enabled: bool,
    pub active: bool,
    pub disabled: bool,
    pub calendar_valid: bool,
}

pub struct Publication<'a> {
    pub paths: &'a Paths,
    pub script: &'a str,
    pub service: &'a str,
    pub timer: &'a str,
    pub enabled: bool,
}

pub trait Guest {
    fn container_reporter(&self) -> bool {
        true
    }
    /// The path's own metadata (a link is not followed), or `None` when it does not exist.
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>>;
    fn read(&mut self, path: &str) -> io::Result<String>;
    /// Writes a staged copy with the owner and mode, then renames it over `path`.
    fn write(&mut self, path: &str, content: &str, uid: u32, gid: u32, mode: u32)
    -> io::Result<()>;
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    /// Removes a file; a missing one is fine.
    fn remove(&mut self, path: &str) -> io::Result<()>;
    /// Makes the folder and its parents.
    fn make_dirs(&mut self, path: &str) -> io::Result<()>;
    fn make_dir(&mut self, path: &str) -> io::Result<()>;
    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()>;
    /// The names in a folder; none when the folder does not exist.
    fn list(&mut self, path: &str) -> io::Result<Vec<String>>;
    fn group_id(&mut self, name: &str) -> Option<u32>;
    /// Whether `user` can enter `directory`.
    fn runnable(&mut self, user: &str, directory: &str) -> bool;
    fn systemctl(&mut self, arguments: &[&str]) -> bool;
    /// `systemctl is-enabled` or `is-active` of a unit, as it prints it.
    fn unit_state(&mut self, query: &str, unit: &str) -> String;
    fn analyze(&mut self, arguments: &[&str]) -> bool;
    fn stage(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        self.write(path, content, uid, gid, mode)
    }

    fn prepare(&mut self, input: &Intent, unit: &str) -> Result<Prepare, ScheduleError> {
        if !self.runnable(&input.context.user, &input.context.working_directory) {
            return Err(ScheduleError::TargetUnavailable {});
        }
        let group = self
            .group_id(&input.context.group)
            .ok_or_else(|| failed("schedule-group"))?;
        // `--` ends the options: a calendar such as `--help` must be checked as an expression, never run as an option.
        let calendar_valid = self.analyze(&["calendar", "--", &input.calendar]);
        let installed = self.unit_state("is-enabled", unit);
        let running = self.unit_state("is-active", unit);
        Ok(Prepare {
            calendar_valid,
            group,
            enabled: installed == "enabled",
            active: running == "active",
            disabled: installed == "disabled" && matches!(running.as_str(), "inactive" | "failed"),
        })
    }

    fn settle(&mut self, timer: &str, enabled: bool) -> bool {
        let verb = if enabled { "enable" } else { "disable" };
        self.systemctl(&[verb, "--now", timer])
            && self.unit_state("is-enabled", timer) == if enabled { "enabled" } else { "disabled" }
            && if enabled {
                self.unit_state("is-active", timer) == "active"
            } else {
                matches!(
                    self.unit_state("is-active", timer).as_str(),
                    "inactive" | "failed"
                )
            }
    }

    fn handoff(&mut self, paths: &Paths) -> Result<(), ScheduleError> {
        self.systemctl(&["disable", "--now", &paths.timer_unit]);
        Ok(())
    }

    fn publish(&mut self, p: Publication<'_>) -> Result<(), ScheduleError> {
        self.handoff(p.paths)?;
        self.rename(p.script, &p.paths.script)
            .map_err(|_| failed("install"))?;
        if !self.analyze(&["verify", p.service, p.timer]) {
            return Err(failed("verify"));
        }
        self.rename(p.service, &p.paths.service)
            .map_err(|_| failed("install"))?;
        self.rename(p.timer, &p.paths.timer)
            .map_err(|_| failed("install"))?;
        if self.systemctl(&["daemon-reload"]) && self.settle(&p.paths.timer_unit, p.enabled) {
            Ok(())
        } else {
            Err(failed("install"))
        }
    }

    fn start_service(
        &mut self,
        user: &str,
        directory: &str,
        unit: &str,
    ) -> Result<(), ScheduleError> {
        if !self.runnable(user, directory) {
            return Err(ScheduleError::TargetUnavailable {});
        }
        if self.systemctl(&["start", "--no-block", unit]) {
            Ok(())
        } else {
            Err(failed("run"))
        }
    }

    fn quiesce(
        &mut self,
        paths: &Paths,
        timer_present: bool,
        cascade: bool,
    ) -> Result<(), ScheduleError> {
        if !self.systemctl(&["disable", "--now", &paths.timer_unit]) && timer_present {
            return Err(failed("remove"));
        }
        if cascade {
            return Ok(());
        }
        match self.unit_state("is-active", &paths.service_unit).as_str() {
            "" => Err(failed("inspect-service")),
            "inactive" | "failed" | "unknown" => Ok(()),
            _ => Err(ScheduleError::Busy {}),
        }
    }

    fn finish_removal(&mut self, paths: &Paths) -> Result<(), ScheduleError> {
        if !self.systemctl(&["daemon-reload"]) {
            return Err(failed("remove"));
        }
        self.systemctl(&["reset-failed", &paths.service_unit]);
        self.systemctl(&["reset-failed", &paths.timer_unit]);
        Ok(())
    }

    fn restore_state(&mut self, timer: &str, state: Option<(bool, bool)>) -> bool {
        let reloaded = self.systemctl(&["daemon-reload"]);
        if let Some((enabled, active)) = state {
            let enabled = self.systemctl(&[if enabled { "enable" } else { "disable" }, timer]);
            let active = self.systemctl(&[if active { "start" } else { "stop" }, timer]);
            reloaded && enabled && active
        } else {
            self.systemctl(&["reset-failed", timer]);
            reloaded
        }
    }

    fn start_reporter(&mut self, unit: &str) -> bool {
        self.systemctl(&["daemon-reload"]) && self.systemctl(&["enable", "--now", unit])
    }

    /// The unit's newest journal entries, cut as `process.logs` cuts them.
    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>>;
}

/// An Instance container.
/// One exec for [`Guest::prepare`] in a container: the user and folder (`$1`, `$2`), the group's id (`$3`), the calendar
/// (`$4`, after `--` so it is never read as an option) and the timer's states (`$5`).
const PREPARE_SCRIPT: &str = r#"
runuser -u "$1" -- test -d "$2" || exit 10
entry=$(getent group -- "$3") || exit 11
IFS=: read -r name pass gid members <<EOF
$entry
EOF
if systemd-analyze calendar -- "$4" >/dev/null; then calendar=valid; else calendar=invalid; fi
enabled=$(systemctl is-enabled -- "$5" 2>/dev/null)
active=$(systemctl is-active -- "$5" 2>/dev/null)
printf '%s\n%s\n%s\n%s\n' "$gid" "$enabled" "$active" "$calendar"
"#;

pub struct Container {
    pub project: String,
    pub name: String,
}

const SECS: u64 = 60;
const MAX_OUTPUT: usize = 64 * 1024;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(SECS)
}

fn file_error(failure: orbit_incus::Failure) -> io::Error {
    io::Error::other(crate::executor::instance::incus::incus_error(failure))
}

impl Container {
    fn file<'a>(&'a self, path: &'a str) -> io::Result<FilePath<'a>> {
        FilePath::new(&self.project, &self.name, path).map_err(file_error)
    }

    fn run(&self, argv: &[&str]) -> io::Result<Executed> {
        self.run_until(argv, deadline())
    }

    /// Runs a command that must finish by `deadline`, which several commands may share.
    fn run_until(&self, argv: &[&str], deadline: Instant) -> io::Result<Executed> {
        let argv = argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
        Local::default()
            .exec(
                &self.project,
                &self.name,
                &LocalCommand {
                    argv: &argv,
                    uid: 0,
                    gid: 0,
                    cwd: "/",
                    stdin: None,
                    max_output: MAX_OUTPUT,
                },
                deadline,
            )
            .map_err(file_error)
    }

    /// Runs a command without disclosing the command's output on failure.
    fn ok(&self, argv: &[&str]) -> io::Result<Vec<u8>> {
        let ran = self.run(argv)?;
        if ran.code == 0 {
            Ok(ran.stdout)
        } else {
            Err(io::Error::other(format!(
                "{} in the container exited with {}",
                argv[0], ran.code
            )))
        }
    }

    fn succeeds(&self, argv: &[&str]) -> bool {
        self.run(argv).is_ok_and(|r| r.code == 0)
    }
}

const SETTLE: &str = r#"
settle() {
    if [ "$2" = enabled ]; then
        systemctl enable --now -- "$1" &&
            [ "$(systemctl is-enabled -- "$1")" = enabled ] &&
            [ "$(systemctl is-active -- "$1")" = active ]
    else
        systemctl disable --now -- "$1" &&
            [ "$(systemctl is-enabled -- "$1")" = disabled ] || return 1
        case "$(systemctl is-active -- "$1")" in inactive|failed) ;; *) return 1 ;; esac
    fi
}
"#;

impl Guest for Container {
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>> {
        Ok(Local::default()
            .stat_file(self.file(path)?, deadline())
            .map_err(file_error)?
            .map(|info| Meta {
                regular: info.kind == FileKind::File,
                directory: info.kind == FileKind::Directory,
                uid: info.owner.uid,
                gid: info.owner.gid,
                mode: info.owner.mode,
            }))
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        let mut bytes = Vec::new();
        Local::default()
            .get_file(self.file(path)?, &mut bytes, deadline())
            .map_err(file_error)?
            .ok_or(io::ErrorKind::NotFound)?;
        String::from_utf8(bytes).map_err(|error| io::Error::other(error.utf8_error()))
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        Local::default()
            .publish_file(
                self.file(path)?,
                FileOwner { uid, gid, mode },
                content.as_bytes(),
                deadline(),
            )
            .map_err(file_error)
    }

    fn stage(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let owner = FileOwner { uid, gid, mode };
        if let Some(meta) = self.meta(path)? {
            if !meta.regular {
                return Err(io::Error::other("the candidate is not a regular file"));
            }
            if meta.uid != uid || meta.gid != gid || meta.mode != mode {
                self.remove(path)?;
            }
        }
        Local::default()
            .put_file(
                self.file(path)?,
                owner,
                u64::try_from(content.len()).map_err(io::Error::other)?,
                content.as_bytes(),
                deadline(),
            )
            .map_err(file_error)
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.ok(&["mv", "-f", "-T", "--", from, to]).map(drop)
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        Local::default()
            .delete_file(self.file(path)?, deadline())
            .map(drop)
            .map_err(file_error)
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        match self.meta(path)? {
            Some(meta) if meta.directory => Ok(()),
            Some(_) => Err(io::Error::other("the Schedule folder is not a directory")),
            None => self.make_dir(path),
        }
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        Local::default()
            .make_dir(
                self.file(path)?,
                FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                },
                deadline(),
            )
            .map_err(file_error)
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        if self.meta(path)?.is_some_and(|meta| meta.mode == mode) {
            return Ok(());
        }
        self.ok(&["chmod", &format!("{mode:o}"), "--", path])
            .map(drop)
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        Local::default()
            .list_files(self.file(path)?, deadline())
            .map_err(file_error)
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        let out = self.ok(&["getent", "group", "--", name]).ok()?;
        String::from_utf8_lossy(&out)
            .split(':')
            .nth(2)
            .and_then(|gid| gid.trim().parse().ok())
    }

    fn runnable(&mut self, user: &str, directory: &str) -> bool {
        self.succeeds(&["runuser", "-u", user, "--", "test", "-d", directory])
    }

    fn systemctl(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemctl"];
        argv.extend_from_slice(arguments);
        self.succeeds(&argv)
    }

    fn unit_state(&mut self, query: &str, unit: &str) -> String {
        self.run(&["systemctl", query, "--", unit])
            .map(|r| String::from_utf8_lossy(&r.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemd-analyze"];
        argv.extend_from_slice(arguments);
        self.succeeds(&argv)
    }

    fn prepare(&mut self, input: &Intent, unit: &str) -> Result<Prepare, ScheduleError> {
        let result = self
            .run(&[
                "sh",
                "-c",
                PREPARE_SCRIPT,
                "sh",
                &input.context.user,
                &input.context.working_directory,
                &input.context.group,
                &input.calendar,
                unit,
            ])
            .map_err(|_| failed("schedule-group"))?;
        match result.code {
            0 => {
                let text =
                    std::str::from_utf8(&result.stdout).map_err(|_| failed("schedule-group"))?;
                let mut lines = text.lines();
                let group = lines
                    .next()
                    .and_then(|line| line.parse().ok())
                    .ok_or_else(|| failed("schedule-group"))?;
                let installed = lines.next().unwrap_or_default();
                let running = lines.next().unwrap_or_default();
                Ok(Prepare {
                    group,
                    enabled: installed == "enabled",
                    active: running == "active",
                    disabled: installed == "disabled" && matches!(running, "inactive" | "failed"),
                    calendar_valid: lines.next() == Some("valid"),
                })
            }
            10 => Err(ScheduleError::TargetUnavailable {}),
            _ => Err(failed("schedule-group")),
        }
    }

    fn settle(&mut self, timer: &str, enabled: bool) -> bool {
        let script = format!("{SETTLE}\nsettle \"$1\" \"$2\"");
        self.succeeds(&[
            "sh",
            "-c",
            &script,
            "sh",
            timer,
            if enabled { "enabled" } else { "disabled" },
        ])
    }

    fn publish(&mut self, p: Publication<'_>) -> Result<(), ScheduleError> {
        let script = format!(
            "{SETTLE}{}",
            r#"
systemctl disable --now -- "$1" >/dev/null 2>&1 || true
mv -f -T -- "$2" "$3" || exit 1
systemd-analyze verify "$4" "$6" || exit 2
mv -f -T -- "$4" "$5" && mv -f -T -- "$6" "$7" && systemctl daemon-reload && settle "$1" "$8"
"#
        );
        let result = self.run(&[
            "sh",
            "-c",
            &script,
            "sh",
            &p.paths.timer_unit,
            p.script,
            &p.paths.script,
            p.service,
            &p.paths.service,
            p.timer,
            &p.paths.timer,
            if p.enabled { "enabled" } else { "disabled" },
        ]);
        match result.map(|r| r.code) {
            Ok(0) => Ok(()),
            Ok(2) => Err(failed("verify")),
            _ => Err(failed("install")),
        }
    }

    fn start_service(
        &mut self,
        user: &str,
        directory: &str,
        unit: &str,
    ) -> Result<(), ScheduleError> {
        let script = r#"
runuser -u "$1" -- test -d "$2" || exit 10
systemctl start --no-block -- "$3"
"#;
        match self
            .run(&["sh", "-c", script, "sh", user, directory, unit])
            .map(|out| out.code)
        {
            Ok(0) => Ok(()),
            Ok(10) => Err(ScheduleError::TargetUnavailable {}),
            _ => Err(failed("run")),
        }
    }

    fn quiesce(
        &mut self,
        paths: &Paths,
        timer_present: bool,
        cascade: bool,
    ) -> Result<(), ScheduleError> {
        let script = r#"
systemctl disable --now -- "$1" || [ "$3" = absent ] || exit 10
[ "$4" = cascade ] && exit 0
case "$(systemctl is-active -- "$2")" in
    inactive|failed|unknown) exit 0 ;;
    "") exit 11 ;;
    *) exit 12 ;;
esac
"#;
        let result = self.run(&[
            "sh",
            "-c",
            script,
            "sh",
            &paths.timer_unit,
            &paths.service_unit,
            if timer_present { "present" } else { "absent" },
            if cascade { "cascade" } else { "standalone" },
        ]);
        match result.map(|out| out.code) {
            Ok(0) => Ok(()),
            Ok(11) => Err(failed("inspect-service")),
            Ok(12) => Err(ScheduleError::Busy {}),
            _ => Err(failed("remove")),
        }
    }

    fn finish_removal(&mut self, paths: &Paths) -> Result<(), ScheduleError> {
        let script = r#"
systemctl daemon-reload || exit 1
systemctl reset-failed -- "$1" "$2" || :
"#;
        self.ok(&[
            "sh",
            "-c",
            script,
            "sh",
            &paths.service_unit,
            &paths.timer_unit,
        ])
        .map(drop)
        .map_err(|_| failed("remove"))
    }

    fn restore_state(&mut self, timer: &str, state: Option<(bool, bool)>) -> bool {
        let script = r#"
status=0
systemctl daemon-reload || status=1
if [ "$2" = missing ]; then
    systemctl reset-failed -- "$1" || :
else
    systemctl "$2" -- "$1" || status=1
    systemctl "$3" -- "$1" || status=1
fi
exit "$status"
"#;
        let (enable, start) = state.map_or(("missing", ""), |(enabled, active)| {
            (
                if enabled { "enable" } else { "disable" },
                if active { "start" } else { "stop" },
            )
        });
        self.succeeds(&["sh", "-c", script, "sh", timer, enable, start])
    }

    fn start_reporter(&mut self, unit: &str) -> bool {
        activate_reporter(unit, deadline(), |argv, deadline| {
            self.run_until(argv, deadline).is_ok_and(|r| r.code == 0)
        })
    }

    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        use crate::executor::processes::journal;
        let argv = std::iter::once(journal::JOURNALCTL.to_owned())
            .chain(journal::newest_args(unit, lines))
            .collect::<Vec<_>>();
        let output = Local::default()
            .exec_read_stdout(
                &self.project,
                &self.name,
                &LocalCommand {
                    argv: &argv,
                    uid: 0,
                    gid: 0,
                    cwd: "/",
                    stdin: None,
                    max_output: max_bytes,
                },
                Instant::now() + journal::READ_TIMEOUT,
                move |reader| journal::newest_cut(reader, max_bytes),
            )
            .map_err(file_error)?;
        if output.code == 0 {
            Ok(output.stdout)
        } else {
            Err(io::Error::other(format!(
                "journalctl exited with {}",
                output.code
            )))
        }
    }
}

/// Reloads systemd, then enables and starts the reporter's path `unit`, each as its own command under one shared
/// `deadline`. The enable runs only after the reload succeeded.
fn activate_reporter(
    unit: &str,
    deadline: Instant,
    mut succeeds: impl FnMut(&[&str], Instant) -> bool,
) -> bool {
    succeeds(&["systemctl", "daemon-reload"], deadline)
        && succeeds(&["systemctl", "enable", "--now", "--", unit], deadline)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{PREPARE_SCRIPT, activate_reporter};

    /// Activates with `outcomes` answering each command in turn; returns the result and the commands it ran.
    fn activate(outcomes: &[bool]) -> (bool, Vec<Vec<String>>) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut ran = Vec::new();
        let mut answers = outcomes.iter().copied();
        let started = activate_reporter("orbit-schedule-reports.path", deadline, |argv, until| {
            assert_eq!(until, deadline, "{argv:?} shares the one deadline");
            ran.push(argv.iter().map(|a| (*a).to_owned()).collect());
            answers.next().expect("no command beyond the answers")
        });
        (started, ran)
    }

    #[test]
    fn the_reporter_reloads_then_enables_its_unit_as_two_commands() {
        let (started, ran) = activate(&[true, true]);
        assert!(started);
        assert_eq!(
            ran,
            [
                vec!["systemctl", "daemon-reload"],
                vec![
                    "systemctl",
                    "enable",
                    "--now",
                    "--",
                    "orbit-schedule-reports.path"
                ],
            ]
        );
    }

    #[test]
    fn a_failed_reload_skips_the_enable_and_a_failed_enable_fails() {
        let (started, ran) = activate(&[false]);
        assert!(!started);
        assert_eq!(ran, [vec!["systemctl", "daemon-reload"]]);
        let (started, ran) = activate(&[true, false]);
        assert!(!started);
        assert_eq!(ran.len(), 2);
    }

    /// Shell functions standing in for the guest's programs; `systemd-analyze` parses options as getopt does, so an
    /// argument before `--` that starts with `-` is an option, and `--help` answers success.
    const STUBS: &str = r#"
runuser() { return 0; }
getent() { echo 'www-data:x:33:'; }
systemctl() { echo enabled; }
systemd-analyze() {
  [ "$1" = calendar ] || return 1
  shift
  while [ $# -gt 0 ]; do
    case "$1" in
      --) shift; break ;;
      --help|-h) echo usage; return 0 ;;
      -*) return 1 ;;
      *) break ;;
    esac
  done
  [ $# -eq 1 ] || return 1
  case "$1" in -*|invalid) return 1 ;; esac
}
"#;

    fn calendar(expression: &str) -> String {
        let out = std::process::Command::new("/bin/bash")
            .args([
                "-c",
                &format!("{STUBS}{PREPARE_SCRIPT}"),
                "sh",
                "agent",
                "/srv/workspace",
                "www-data",
                expression,
                "orbit-schedule.timer",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_calendar_that_reads_as_an_option_is_checked_as_an_expression() {
        assert_eq!(calendar("daily"), "valid");
        assert_eq!(calendar("invalid"), "invalid");
        for injected in ["--help", "-h", "--iterations=5"] {
            assert_eq!(calendar(injected), "invalid", "{injected}");
        }
    }
}
