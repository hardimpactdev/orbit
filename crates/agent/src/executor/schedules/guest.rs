//! The typed file and command calls that install Schedule units in an Instance container.

use std::io;
use std::process::Command;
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
        let calendar_valid = self.analyze(&["calendar", &input.calendar]);
        Ok(Prepare {
            calendar_valid,
            group,
            enabled: self.unit_state("is-enabled", unit) == "enabled",
            active: self.unit_state("is-active", unit) == "active",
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

    fn publish(&mut self, p: Publication<'_>) -> Result<(), ScheduleError> {
        self.systemctl(&["disable", "--now", &p.paths.timer_unit]);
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

    /// The unit's newest journal entries, cut as `process.logs` cuts them.
    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>>;
}

/// An Instance container.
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
                deadline(),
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
        let directory = format!("{path}.orbit-new-{}", uuid::Uuid::new_v4());
        // Incus sets a new file's mode after transferring its contents.
        Local::default()
            .make_dir(
                self.file(&directory)?,
                FileOwner {
                    uid,
                    gid: 0,
                    mode: 0o700,
                },
                deadline(),
            )
            .map_err(file_error)?;
        let staged = format!("{directory}/content");
        let result = self
            .stage(&staged, content, uid, gid, mode)
            .and_then(|()| self.rename(&staged, path));
        if result.is_err() {
            let _ = self.remove(&staged);
        }
        let _ = self.remove(&directory);
        result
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
        let script = r#"
runuser -u "$1" -- test -d "$2" || exit 10
entry=$(getent group -- "$3") || exit 11
IFS=: read -r name pass gid members <<EOF
$entry
EOF
if systemd-analyze calendar "$4" >/dev/null; then calendar=valid; else calendar=invalid; fi
enabled=$(systemctl is-enabled -- "$5" 2>/dev/null)
active=$(systemctl is-active -- "$5" 2>/dev/null)
printf '%s\n%s\n%s\n%s\n' "$gid" "$enabled" "$active" "$calendar"
"#;
        let result = self
            .run(&[
                "sh",
                "-c",
                script,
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
                Ok(Prepare {
                    group,
                    enabled: lines.next() == Some("enabled"),
                    active: lines.next() == Some("active"),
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

    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        let mut command = Command::new("incus");
        command.args([
            "exec",
            "--project",
            &self.project,
            &self.name,
            "--",
            "journalctl",
        ]);
        crate::executor::processes::journal::read_newest_with(command, unit, lines, max_bytes)
    }
}
