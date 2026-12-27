//! Ported from the old agent's `apps/agent/src/commands/schedules/tests.rs`. The guest is a
//! folder that stands for the container's `/`; `systemctl`, `systemd-analyze` and `journalctl`
//! are the old fake programs, so every file, render, rollback and inspection step is real.

use super::guest::{Guest, Meta};
use super::*;
use orbit_proto::ScheduleRunTrigger;
use std::{
    fs, io,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) const ID: &str = "123e4567-e89b-42d3-a456-426614174000";
const OTHER: &str = "223e4567-e89b-42d3-a456-426614174000";

/// The folder `root` is the guest's `/`.
pub(super) struct Local {
    root: PathBuf,
    gid: u32,
    group: String,
}

impl Local {
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    /// Runs fake program `name` through [`Local::stub`].
    fn program(&self, name: &str, arguments: &[&str]) -> Option<std::process::Output> {
        self.stub(name)
            .args(arguments)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
    }

    /// `/bin/sh` reading stub `name`. The stub is read, never executed: another test thread that forks while a stub
    /// is open for writing holds it open until its child execs, and executing the stub in that window fails with
    /// ETXTBSY.
    fn stub(&self, name: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg(self.root.join("bin").join(name));
        command
    }
}

impl Guest for Local {
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>> {
        match fs::symlink_metadata(self.at(path)) {
            Ok(m) => Ok(Some(Meta {
                regular: m.is_file(),
                directory: m.is_dir(),
                uid: m.uid(),
                gid: m.gid(),
                mode: m.mode(),
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        fs::read_to_string(self.at(path))
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let target = self.at(path);
        let staged = target.with_extension("orbit-new");
        fs::write(&staged, content)?;
        std::os::unix::fs::chown(&staged, Some(uid), Some(gid))?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(mode))?;
        fs::rename(&staged, target)
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.at(from), self.at(to))
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        match fs::remove_file(self.at(path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        fs::create_dir_all(self.at(path))
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        fs::create_dir(self.at(path))
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        fs::set_permissions(self.at(path), fs::Permissions::from_mode(mode))
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        match fs::read_dir(self.at(path)) {
            Ok(entries) => entries
                .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        (name == self.group || name == APP_USER).then_some(self.gid)
    }

    fn runnable(&mut self, _user: &str, directory: &str) -> bool {
        self.at(directory).is_dir()
    }

    fn systemctl(&mut self, arguments: &[&str]) -> bool {
        self.program("systemctl", arguments)
            .is_some_and(|o| o.status.success())
    }

    fn unit_state(&mut self, query: &str, unit: &str) -> String {
        self.program("systemctl", &[query, unit])
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        self.program("systemd-analyze", arguments)
            .is_some_and(|o| o.status.success())
    }

    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        let command = self.stub("journalctl");
        crate::executor::processes::journal::read_newest_with(command, unit, lines, max_bytes)
    }
}

/// Writes a fake program for [`Local::stub`]. It stays non-executable: the fixture reads it with `/bin/sh`.
fn stub(path: &Path, content: String) {
    fs::write(path, content).unwrap();
}

fn current_user() -> (u32, u32, String, String) {
    // SAFETY: getuid and getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let user = crate::executor::accounts::user_name(uid)
        .unwrap()
        .expect("my user");
    let group = crate::executor::accounts::group_name(gid)
        .unwrap()
        .expect("my group");
    (uid, gid, user, group)
}

pub(super) struct Fixture {
    pub(super) t: Target<Local>,
    pub(super) input: Intent,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let root = std::env::temp_dir().join(format!("orbit-schedules-{}", uuid::Uuid::new_v4()));
        for dir in ["etc/systemd/system", "bin", "srv/workspace"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let (uid, gid, user, group) = current_user();
        assert_ne!(uid, 0, "Schedule tests run as a normal user");
        // External systemd is stateful, but all filesystem, rendering, rollback, and inspection
        // logic is real.
        let state = root.to_str().unwrap();
        stub(
            &root.join("bin/systemctl"),
            format!(
                r#"#!/bin/sh
state='{state}'
# The run reporter's path unit has its own state: `enable` links it as systemd does.
case "$*" in
  *-schedule-reports.path)
    [ "$1" != enable ] || {{ mkdir -p "$state/etc/systemd/system/paths.target.wants" && : > "$state/etc/systemd/system/paths.target.wants/$3"; }}
    exit 0 ;;
esac
case "$1" in
  is-enabled) cat "$state/enabled" 2>/dev/null || echo disabled ;;
  is-active) case "$2" in *.service) cat "$state/service-active" 2>/dev/null || echo inactive;; *) cat "$state/active" 2>/dev/null || echo inactive;; esac ;;
  enable) [ ! -f "$state/fail-enable" ] || exit 1; echo enabled > "$state/enabled"; [ "$2" != --now ] || echo active > "$state/active" ;;
  disable) [ ! -f "$state/fail-disable" ] || exit 1; echo disabled > "$state/enabled"; [ "$2" != --now ] || echo inactive > "$state/active" ;;
  start) [ ! -f "$state/fail-start" ] || exit 1; case "$2" in --no-block) echo "$*" >> "$state/started";; *) echo active > "$state/active";; esac ;;
  stop) echo inactive > "$state/active" ;;
  daemon-reload) [ ! -f "$state/fail-reload" ] ;;
  reset-failed) exit 0 ;;
  *) exit 1 ;;
esac
"#
            ),
        );
        stub(
            &root.join("bin/systemd-analyze"),
            format!(
                r#"#!/bin/sh
case "$1" in
  calendar)
    # As systemd-analyze's getopt: before `--`, `--help` succeeds and any other `-` word is an option.
    shift
    while [ $# -gt 0 ]; do
      case "$1" in
        --) shift; break ;;
        --help|-h) exit 0 ;;
        -*) exit 1 ;;
        *) break ;;
      esac
    done
    [ $# -eq 1 ] && case "$1" in -*|invalid) false ;; esac ;;
  verify) [ ! -f '{state}/fail-verify' ] ;;
  *) exit 1 ;;
esac
"#
            ),
        );
        let input = Intent {
            id: ID.into(),
            context: ExecutionContext {
                user,
                group: group.clone(),
                home: "/var/www".into(),
                working_directory: "/srv/workspace".into(),
                shell: "/bin/bash".into(),
                login_shell: true,
            },
            path: "/opt/rt/bin:/usr/bin:/bin".into(),
            desired: Desired::Enabled,
            calendar: "daily".into(),
            command: "printf '%s' \"$USER:$LOGNAME:$HOME\"".into(),
            timeout_seconds: 60,
        };
        Self {
            t: Target {
                guest: Local { root, gid, group },
                prefix: "orbit".into(),
                uid,
                gid,
            },
            input,
        }
    }

    fn root(&self) -> &Path {
        &self.t.guest.root
    }

    fn paths(&self) -> Paths {
        self.t.paths(ID).unwrap()
    }

    fn install(&mut self) -> Result<(), ScheduleError> {
        let input = self.input.clone();
        self.t.install(&input)
    }

    fn files(&self) -> Vec<Vec<u8>> {
        let p = self.paths();
        [&p.script, &p.service, &p.timer]
            .map(|p| fs::read(self.t.guest.at(p)).unwrap())
            .to_vec()
    }

    fn exists(&self, path: &str) -> bool {
        fs::symlink_metadata(self.t.guest.at(path)).is_ok()
    }

    fn fail(&self, step: &str) {
        fs::write(self.root().join(format!("fail-{step}")), "").unwrap();
    }

    fn pass(&self, step: &str) {
        fs::remove_file(self.root().join(format!("fail-{step}"))).unwrap();
    }

    fn state(&mut self, query: &str) -> String {
        let timer = self.paths().timer_unit;
        self.t.guest.unit_state(query, &timer)
    }

    fn group(&self) -> String {
        self.input.context.group.clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root());
    }
}

#[test]
fn rejects_invalid_intent_and_foreign_artifacts_before_mutation() {
    for change in [
        "id",
        "calendar",
        "calendar-text",
        "timeout",
        "shell",
        "command",
        "root",
        "directory",
        "group",
    ] {
        let mut fixture = Fixture::new();
        match change {
            "id" => fixture.input.id = "abcd-1".into(),
            "calendar" => fixture.input.calendar = "invalid".into(),
            "calendar-text" => fixture.input.calendar = "daily\nOnCalendar=x".into(),
            "timeout" => fixture.input.timeout_seconds = 0,
            "shell" => fixture.input.context.shell = "/bin/bash\nExecStart=/bad".into(),
            "command" => fixture.input.command = "echo first\necho second".into(),
            "root" => fixture.input.context.user = "root".into(),
            "directory" => fixture.input.context.working_directory = "/srv/missing".into(),
            _ => fixture.input.context.group = "orbit-missing-group".into(),
        }
        assert!(fixture.install().is_err(), "{change}");
        assert!(!fixture.exists("/etc/orbit"), "{change}");
        assert!(!fixture.root().join("enabled").exists(), "{change}");
    }
    let mut fixture = Fixture::new();
    fs::create_dir_all(fixture.t.guest.at("/etc/orbit/schedules")).unwrap();
    fs::set_permissions(
        fixture.t.guest.at("/etc/orbit"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(fixture.t.guest.at(&fixture.paths().script), "foreign").unwrap();
    assert_eq!(fixture.install(), Err(ScheduleError::ArtifactConflict {}));
    assert_eq!(
        fs::read_to_string(fixture.t.guest.at(&fixture.paths().script)).unwrap(),
        "foreign"
    );
    assert_eq!(
        fs::metadata(fixture.t.guest.at("/etc/orbit"))
            .unwrap()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn installs_repeatedly_without_changing_files() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    let before = fixture.files();
    let script_path = fixture.t.guest.at(&fixture.paths().script);
    let inode = fs::metadata(&script_path).unwrap().ino();
    fixture.install().unwrap();
    assert_eq!(fs::metadata(&script_path).unwrap().ino(), inode);
    assert_eq!(fixture.files(), before);
    assert_eq!(fixture.state("is-enabled"), "enabled");
    assert_eq!(fixture.state("is-active"), "active");
    // The script is the only file with the command; only root and its group read it.
    let script = fs::metadata(fixture.t.guest.at(&fixture.paths().script)).unwrap();
    assert_eq!(script.mode() & 0o7777, 0o750);
    assert_eq!(
        fs::metadata(fixture.t.guest.at("/etc/orbit"))
            .unwrap()
            .mode()
            & 0o777,
        0o711
    );
}

#[test]
fn a_disabled_install_leaves_the_timer_stopped() {
    let mut fixture = Fixture::new();
    fixture.input.desired = Desired::Disabled;
    fixture.install().unwrap();
    assert_eq!(fixture.state("is-enabled"), "disabled");
    assert_eq!(fixture.state("is-active"), "inactive");
}

#[test]
fn failed_install_restores_files_and_enabled_active_state() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    let before = fixture.files();
    fixture.input.command = "echo replacement".into();
    fixture.fail("verify");
    assert_eq!(fixture.install(), Err(failed("verify")));
    assert_eq!(fixture.files(), before);
    assert_eq!(fixture.state("is-enabled"), "enabled");
    assert_eq!(fixture.state("is-active"), "active");
}

#[test]
fn first_install_failure_removes_its_files_and_reports_failed_rollback() {
    let mut fixture = Fixture::new();
    fixture.fail("verify");
    assert_eq!(fixture.install(), Err(failed("verify")));
    let paths = fixture.paths();
    assert!(
        [paths.script, paths.service, paths.timer]
            .iter()
            .all(|p| !fixture.exists(p))
    );
    let candidates = fs::read_dir(fixture.t.guest.at("/etc/orbit/schedule-candidates")).unwrap();
    assert_eq!(candidates.count(), 0);
    fixture.fail("reload");
    assert_eq!(fixture.install(), Err(ScheduleError::RollbackFailed {}));
}

#[test]
fn enable_and_disable_set_the_timer_and_need_its_units() {
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.t.set_enabled(ID, true),
        Err(ScheduleError::NotFound {})
    );
    fixture.install().unwrap();
    fixture.t.set_enabled(ID, false).unwrap();
    assert_eq!(fixture.state("is-enabled"), "disabled");
    assert_eq!(fixture.state("is-active"), "inactive");
    fixture.t.set_enabled(ID, true).unwrap();
    assert_eq!(fixture.state("is-enabled"), "enabled");
    assert_eq!(fixture.state("is-active"), "active");
    fixture.fail("disable");
    assert_eq!(fixture.t.set_enabled(ID, false), Err(failed("disable")));
    fs::write(fixture.t.guest.at(&fixture.paths().timer), "foreign").unwrap();
    assert_eq!(
        fixture.t.set_enabled(ID, true),
        Err(ScheduleError::ArtifactConflict {})
    );
}

#[test]
fn manual_runs_start_the_service_and_keep_the_disabled_timer() {
    let mut fixture = Fixture::new();
    let group = fixture.group();
    assert_eq!(fixture.t.run(ID, &group), Err(ScheduleError::NotFound {}));
    fixture.input.desired = Desired::Disabled;
    fixture.install().unwrap();
    fixture.t.run(ID, &group).unwrap();
    assert_eq!(
        fs::read_to_string(fixture.root().join("started")).unwrap(),
        format!("start --no-block orbit-schedule-{ID}.service\n")
    );
    assert_eq!(fixture.state("is-enabled"), "disabled");
    // A run needs the working directory it was installed with.
    fs::remove_dir(fixture.t.guest.at("/srv/workspace")).unwrap();
    assert_eq!(
        fixture.t.run(ID, &group),
        Err(ScheduleError::TargetUnavailable {})
    );
    fs::create_dir(fixture.t.guest.at("/srv/workspace")).unwrap();
    fixture.fail("start");
    assert_eq!(fixture.t.run(ID, &group), Err(failed("run")));
}

#[test]
fn removal_waits_for_active_runs_but_cascade_does_not_and_refuses_foreign_artifacts() {
    let mut fixture = Fixture::new();
    let group = fixture.group();
    fixture.install().unwrap();
    fs::write(fixture.root().join("service-active"), "active").unwrap();
    assert_eq!(
        fixture.t.remove(ID, &group, false),
        Err(ScheduleError::Busy {})
    );
    assert!(fixture.exists(&fixture.paths().script));
    assert_eq!(fixture.state("is-active"), "inactive");
    let run = fixture.t.guest.at(&fixture.paths().run);
    fs::create_dir_all(run.parent().unwrap()).unwrap();
    fs::write(&run, "1765000000 success exited 0\n").unwrap();
    assert_eq!(fixture.t.remove(ID, &group, true), Ok(true));
    assert!(
        !run.exists(),
        "a removed Schedule leaves no run record to report"
    );
    assert_eq!(fixture.t.remove(ID, &group, true), Ok(false));
    fixture.install().unwrap();
    fs::write(fixture.t.guest.at(&fixture.paths().script), "foreign").unwrap();
    assert_eq!(
        fixture.t.remove(ID, &group, true),
        Err(ScheduleError::ArtifactConflict {})
    );
    assert_eq!(fixture.state("is-active"), "active");
}

/// A fork in another test thread holds a just-written stub open for writing until its child execs. The stub still
/// runs then; executing it would fail with ETXTBSY and read as a refused calendar.
#[test]
fn a_stub_open_for_writing_still_runs() {
    let mut fixture = Fixture::new();
    let _held = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root().join("bin/systemd-analyze"))
        .unwrap();
    assert!(fixture.t.guest.analyze(&["calendar", "--", "daily"]));
    assert!(!fixture.t.guest.analyze(&["calendar", "--", "invalid"]));
}

#[test]
fn a_calendar_that_reads_as_an_option_is_refused_before_mutation() {
    for injected in ["--help", "-h"] {
        let mut fixture = Fixture::new();
        fixture.input.calendar = injected.into();
        assert_eq!(
            fixture.install(),
            Err(ScheduleError::CalendarInvalid {}),
            "{injected}"
        );
        assert!(!fixture.exists("/etc/orbit"), "{injected}");
    }
}

#[test]
fn removal_keeps_artifacts_when_disabling_fails_and_reports_reload_failure() {
    let mut fixture = Fixture::new();
    let group = fixture.group();
    fixture.install().unwrap();
    let before = fixture.files();
    fixture.fail("disable");
    assert_eq!(fixture.t.remove(ID, &group, false), Err(failed("remove")));
    assert_eq!(fixture.files(), before);
    fixture.pass("disable");
    fixture.fail("reload");
    assert_eq!(fixture.t.remove(ID, &group, false), Err(failed("remove")));
    fixture.pass("reload");
    fixture.t.remove(ID, &group, false).unwrap();
}

#[test]
fn renders_only_project_code_in_the_protected_file_and_quotes_systemd_values() {
    let mut fixture = Fixture::new();
    fixture.input.context.home = "/home/a b%h\\\"$X".into();
    fixture.input.command = "printf '%s' 'secret; $HOME'".into();
    let paths = fixture.paths();
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    assert!(!rendered.service.contains("secret") && !rendered.timer.contains("secret"));
    assert!(
        rendered
            .service
            .contains(" \"HOME=/home/a b%%h\\\\\\\"$$X\" "),
        "{}",
        rendered.service
    );
    assert!(rendered.service.contains(&format!(
        "\"/bin/bash\" --login /etc/orbit/schedules/{ID}.sh\n"
    )));
    assert!(rendered.service.contains("User="));
    assert!(rendered.timer.contains(&format!(
        "OnCalendar=daily\nPersistent=false\nDeferReactivation=true\nUnit=orbit-schedule-{ID}.service\n"
    )));
    let (context, command) = spec::execution(&rendered.script, ID).unwrap();
    assert_eq!(context.home, fixture.input.context.home);
    assert_eq!(command, fixture.input.command);
    assert!(context.login_shell);
    fixture.input.context.login_shell = false;
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    assert!(!spec::execution(&rendered.script, ID).unwrap().0.login_shell);
    assert!(!rendered.service.contains("--login"));
    for id in [
        "",
        "abcd-1",
        "../id",
        "123e4567-e89b-02d3-a456-426614174000",
        "123e4567-e89b-42d3-f456-426614174000",
    ] {
        assert!(fixture.t.paths(id).is_err());
    }
}

#[test]
fn systemd_accepts_the_rendered_service_and_timer() {
    let mut fixture = Fixture::new();
    fixture.input.context.working_directory = "/srv/workspace/with spaces".into();
    let paths = fixture.paths();
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    let units = fixture.t.guest.at("/etc/systemd/system");
    let (service, timer) = (
        units.join(&paths.service_unit),
        units.join(&paths.timer_unit),
    );
    fs::write(&service, rendered.service).unwrap();
    fs::write(&timer, rendered.timer).unwrap();
    let output = Command::new("systemd-analyze")
        .arg("verify")
        .args([&service, &timer])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The rendered `ExecStart` runs the script as Orbit's direct service does: a clean
/// environment, a login shell, and the command from the script.
#[test]
fn the_service_runs_the_script_in_a_clean_login_shell() {
    let mut fixture = Fixture::new();
    fixture.input.command =
        "shopt -q login_shell && printf '%s|%s|%s' \"$HOME\" \"$PATH\" \"${LEAK-}\"".into();
    let paths = fixture.paths();
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    let script = fixture.root().join("script.sh");
    fs::write(&script, &rendered.script).unwrap();
    let line = rendered
        .service
        .lines()
        .find_map(|l| l.strip_prefix("ExecStart="))
        .unwrap();
    // systemd's unquoting of these arguments: quoted values hold no quote or backslash here.
    let mut argv: Vec<String> = line
        .split(" \"")
        .flat_map(|part| {
            let part = part.trim_start_matches('"');
            match part.split_once('"') {
                Some((quoted, rest)) => std::iter::once(quoted.to_owned())
                    .chain(rest.split_whitespace().map(str::to_owned))
                    .collect::<Vec<_>>(),
                None => part.split_whitespace().map(str::to_owned).collect(),
            }
        })
        .collect();
    *argv.last_mut().unwrap() = script.display().to_string();
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .env("LEAK", "outer")
        .output()
        .unwrap();
    assert!(output.status.success(), "{argv:?}");
    let out = String::from_utf8(output.stdout).unwrap();
    let parts: Vec<&str> = out.split('|').collect();
    assert_eq!(parts[0], "/var/www");
    // A login shell reads the host's profiles, which may add folders before or after the given ones (an Orbit
    // Instance's runtime profile puts its own folders first): the given PATH stays, in its order.
    let mut entries = parts[1].split(':');
    for given in ["/opt/rt/bin", "/usr/bin", "/bin"] {
        assert!(
            entries.any(|entry| entry == given),
            "{given} is missing or out of order: {out}"
        );
    }
    assert_eq!(
        parts[2], "",
        "the outer environment does not reach the command"
    );
}

#[test]
fn ownership_read_errors_are_not_treated_as_absence_and_symlinks_are_refused() {
    let mut fixture = Fixture::new();
    let gid = fixture.t.gid;
    symlink("loop", fixture.t.guest.at("/loop")).unwrap();
    assert_eq!(
        fixture.t.owned("/loop/file", gid, 0o750, "marker"),
        Err(failed("inspect-artifacts"))
    );
    assert_eq!(
        fixture.t.owned("/loop", gid, 0o750, "marker"),
        Err(ScheduleError::ArtifactConflict {})
    );
}

#[test]
fn logs_read_the_service_journal_newest_first_and_need_its_unit() {
    let mut fixture = Fixture::new();
    let args = fixture.root().join("journal-args");
    stub(
        &fixture.root().join("bin/journalctl"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '2026-09-25T10:15:03+00:00 host job[1]: two' '                                      second stack frame' '2026-09-25T10:15:02+00:00 host job[1]: one'\n",
            args.display()
        ),
    );
    assert_eq!(fixture.t.logs(ID, 2), Err(ScheduleError::NotFound {}));
    fixture.install().unwrap();
    for lines in [0, 1001] {
        assert!(matches!(
            fixture.t.logs(ID, lines),
            Err(ScheduleError::Invalid { .. })
        ));
    }
    let logs = fixture.t.logs(ID, 2).unwrap();
    assert_eq!(logs.unit, format!("orbit-schedule-{ID}.service"));
    assert_eq!(
        logs.output,
        "2026-09-25T10:15:03+00:00 host job[1]: two\n                                      second stack frame\n2026-09-25T10:15:02+00:00 host job[1]: one\n"
    );
    assert!(!logs.truncated);
    // One entry more than asked shows whether older entries were left out.
    assert_eq!(
        fs::read_to_string(&args).unwrap(),
        format!(
            "--no-pager\n--quiet\n--unit=orbit-schedule-{ID}.service\n--reverse\n--lines=3\n--output=short-iso\n--utc\n"
        )
    );
    let logs = fixture.t.logs(ID, 1).unwrap();
    assert_eq!(
        logs.output,
        "2026-09-25T10:15:03+00:00 host job[1]: two\n                                      second stack frame\n"
    );
    assert!(logs.truncated);
}

#[test]
fn newest_entries_cut_at_the_entry_or_byte_limit() {
    let text = b"b: two\n  more\na: one\n";
    assert_eq!(
        newest_entries(text, 2, 1024),
        (String::from_utf8_lossy(text).into(), false)
    );
    assert_eq!(
        newest_entries(text, 1, 1024),
        ("b: two\n  more\n".into(), true)
    );
    assert_eq!(
        newest_entries(text, 5, text.len()),
        (String::from_utf8_lossy(text).into(), true)
    );
    assert_eq!(newest_entries(b"", 1, 1024), (String::new(), false));
}

/// The service's `ExecStopPost`, run as systemd runs it after a failed run, writes the record the agent reports.
#[test]
fn the_stop_hook_records_how_the_run_ended() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    let line = rendered
        .service
        .lines()
        .find_map(|l| l.strip_prefix("ExecStopPost=+"))
        .unwrap()
        .replace("$$", "$")
        .replace("%%", "%");
    // systemd's split: `/bin/sh -c '<script>' sh <runs> <id> <starts>`.
    let (head, rest) = line.split_once(" '").unwrap();
    let (script, tail) = rest.rsplit_once("' ").unwrap();
    let tail: Vec<&str> = tail.split(' ').collect();
    assert_eq!(head, "/bin/sh -c");
    assert_eq!(tail, ["sh", paths.runs.as_str(), ID, paths.starts.as_str()]);
    let runs = fixture.root().join("runs");
    let starts = fixture.root().join("starts");
    for (result, code, status, exit) in [
        ("exit-code", "exited", "3", Some(3)),
        ("timeout", "killed", "TERM", None),
    ] {
        let out = Command::new("/bin/sh")
            .args(["-c", script, "sh", runs.to_str().unwrap(), ID])
            .arg(&starts)
            .env("SERVICE_RESULT", result)
            .env("EXIT_CODE", code)
            .env("EXIT_STATUS", status)
            .output()
            .unwrap();
        assert!(out.status.success());
        let record = fs::read_to_string(runs.join(ID)).unwrap();
        let ended = runs::parse(1, &format!("{ID} {} enabled active", record.trim_end())).unwrap();
        assert_eq!(ended.run.result, result);
        assert_eq!(ended.run.exit_code, exit);
        assert!(!runs.join(format!(".{ID}")).exists());
    }
    // A value systemd did not set is `-`.
    let out = Command::new("/bin/sh")
        .args(["-c", script, "sh", runs.to_str().unwrap(), ID])
        .arg(&starts)
        .env("SERVICE_RESULT", "success")
        .output()
        .unwrap();
    assert!(out.status.success());
    let record = fs::read_to_string(runs.join(ID)).unwrap();
    assert!(record.ends_with(" success - - - -\n"), "{record}");
}

/// The start hook tells a run of the timer from one by hand, and the stop hook takes the start over once.
#[test]
fn the_start_hook_records_when_and_by_what_a_run_started() {
    let fixture = Fixture::new();
    let folder = |name: &str| fixture.root().join(name).display().to_string();
    let (runs, starts) = (folder("runs"), folder("starts"));
    let hook = |script: &str, args: &[&str], timer: Option<&str>| {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "sh"]).args(args);
        command.env_remove("TRIGGER_UNIT");
        if let Some(timer) = timer {
            command.env("TRIGGER_UNIT", timer);
        }
        assert!(command.status().unwrap().success());
    };
    let stop = || {
        hook(spec::STOP_POST, &[&runs, ID, &starts], None);
        let record = fs::read_to_string(format!("{runs}/{ID}")).unwrap();
        let line = format!("{ID} {} enabled active", record.trim_end());
        runs::parse(1, &line).unwrap().run
    };
    for (timer, trigger) in [
        (Some("orbit-schedule.timer"), ScheduleRunTrigger::Timer),
        (None, ScheduleRunTrigger::Manual),
    ] {
        hook(spec::START_PRE, &[&starts, ID], timer);
        let start = fs::read_to_string(format!("{starts}/{ID}")).unwrap();
        // As after a run of some minutes.
        let (at, by) = start.trim_end().split_once(' ').unwrap();
        let at = at.parse::<i64>().unwrap() - 300;
        fs::write(format!("{starts}/{ID}"), format!("{at} {by}\n")).unwrap();
        let run = stop();
        assert_eq!(run.trigger, Some(trigger));
        assert_eq!(run.started_at.unwrap().timestamp(), at);
        assert!((run.finished_at - run.started_at.unwrap()).num_seconds() >= 300);
    }
    let unknown = stop();
    assert_eq!((unknown.started_at, unknown.trigger), (None, None));
}

/// A converge gives a service installed by an earlier agent the current hooks and changes nothing else. A failed reload
/// leaves it to the next converge.
#[test]
fn a_converge_refreshes_the_run_hooks_of_installed_services() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    let current = fixture.files();
    let service = fixture.t.guest.at(&fixture.paths().service);
    assert_eq!(fixture.t.refresh_hooks(), Ok(false));
    let text = fs::read_to_string(&service).unwrap();
    let earlier: String = text
        .lines()
        .filter(|line| !line.starts_with("ExecStartPre="))
        .map(|line| match line.strip_prefix("ExecStopPost=") {
            Some(_) => "ExecStopPost=+/bin/true\n".to_owned(),
            None => format!("{line}\n"),
        })
        .collect();
    fs::write(&service, &earlier).unwrap();
    fixture.fail("reload");
    assert_eq!(fixture.t.refresh_hooks(), Err(failed("run-hooks")));
    assert_eq!(fs::read_to_string(&service).unwrap(), earlier);
    fixture.pass("reload");
    assert_eq!(fixture.t.refresh_hooks(), Ok(true));
    assert_eq!(fixture.files(), current);
    assert_eq!(fixture.state("is-active"), "active");
    // A file that is not Orbit's stays.
    fs::write(&service, "foreign").unwrap();
    assert_eq!(fixture.t.refresh_hooks(), Ok(false));
    assert_eq!(fs::read_to_string(&service).unwrap(), "foreign");
}

/// systemd itself: a run by hand stays one also when its timer fires meanwhile, and the timer's own run is the timer's.
#[test]
#[ignore = "requires ORBIT_TEST_SYSTEMD=1 and a systemd user manager"]
fn systemd_tells_a_timer_run_from_one_by_hand() {
    assert_eq!(std::env::var("ORBIT_TEST_SYSTEMD").as_deref(), Ok("1"));
    let mut fixture = Fixture::new();
    fixture.input.calendar = "*:*:0/5".into();
    fixture.input.command = "sleep 7".into();
    let paths = fixture.paths();
    let rendered = spec::render(&fixture.input, &paths).unwrap();
    let root = fixture.root().display().to_string();
    fs::write(fixture.root().join("script.sh"), &rendered.script).unwrap();
    // The user manager changes no account and has its own folders.
    let service: String = rendered
        .service
        .lines()
        .filter(|line| !line.starts_with("User=") && !line.starts_with("Group="))
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .replace(&paths.script, &format!("{root}/script.sh"))
        .replace(&paths.runs, &format!("{root}/runs"))
        .replace(&paths.starts, &format!("{root}/starts"))
        .replace("WorkingDirectory=/srv/workspace", "WorkingDirectory=/");
    let units = PathBuf::from(std::env::var("XDG_RUNTIME_DIR").unwrap()).join("systemd/user");
    fs::create_dir_all(&units).unwrap();
    let (service_unit, timer_unit) = (paths.service_unit.as_str(), paths.timer_unit.as_str());
    fs::write(units.join(service_unit), service).unwrap();
    let timer = rendered
        .timer
        .replace("[Timer]\n", "[Timer]\nAccuracySec=50ms\n");
    fs::write(units.join(timer_unit), timer).unwrap();
    let systemctl = |args: &[&str]| {
        let mut command = Command::new("systemctl");
        command.arg("--user").args(args).status().unwrap().success()
    };
    let record = fixture.root().join("runs").join(ID);
    let ended = || {
        for _ in 0..300 {
            if let Ok(text) = fs::read_to_string(&record) {
                fs::remove_file(&record).unwrap();
                let line = format!("{ID} {} enabled active", text.trim_end());
                return Some(runs::parse(1, &line).unwrap().run);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        None
    };
    let started = systemctl(&["daemon-reload"])
        && systemctl(&["start", "--no-block", service_unit])
        && systemctl(&["start", timer_unit]);
    let seen = [ended(), ended()];
    systemctl(&["stop", timer_unit, service_unit]);
    for unit in [service_unit, timer_unit] {
        fs::remove_file(units.join(unit)).unwrap();
    }
    systemctl(&["daemon-reload"]);
    assert!(started);
    let [by_hand, timed] = seen.map(|run| run.expect("the run ended"));
    assert_eq!(by_hand.trigger, Some(ScheduleRunTrigger::Manual));
    assert_eq!(timed.trigger, Some(ScheduleRunTrigger::Timer));
    for run in [&by_hand, &timed] {
        let took = run.finished_at - run.started_at.unwrap();
        assert!((6..=9).contains(&took.num_seconds()), "{run:?}");
    }
    assert!(timed.started_at.unwrap() >= by_hand.finished_at);
}

fn definition(id: &str, desired: Desired) -> Definition {
    Definition {
        schedule_id: id.into(),
        working_directory: "/srv/workspace".into(),
        calendar: "*:0/5".into(),
        command: "php artisan schedule:run".into(),
        timeout_seconds: 300,
        desired,
    }
}

/// A copy of a seed holds the seed's Schedules; only the new Instance's own stay.
#[test]
fn instance_definitions_replace_every_other_schedule() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    let path = "/opt/rt/bin:/usr/bin";
    let out = install_definitions(
        &mut fixture.t,
        path,
        &[definition(OTHER, Desired::Disabled)],
    )
    .unwrap();
    assert_eq!(out, json!({"installed": [OTHER], "removed": [ID]}));
    assert!(!fixture.exists(&fixture.paths().script));
    let other = fixture.t.paths(OTHER).unwrap();
    let script = fs::read_to_string(fixture.t.guest.at(&other.script)).unwrap();
    let (context, command) = spec::execution(&script, OTHER).unwrap();
    assert_eq!(context.user, APP_USER);
    assert_eq!(context.home, APP_HOME);
    assert_eq!(command, "php artisan schedule:run");
    assert_eq!(fixture.t.installed_ids().unwrap(), [OTHER]);

    // A repeat keeps it; a directory outside the workspace and a repeated id are refused.
    let out =
        install_definitions(&mut fixture.t, path, &[definition(OTHER, Desired::Enabled)]).unwrap();
    assert_eq!(out, json!({"installed": [OTHER], "removed": []}));
    let mut outside = definition(ID, Desired::Enabled);
    outside.working_directory = "/etc".into();
    assert!(matches!(
        install_definitions(&mut fixture.t, path, &[outside]),
        Err(ScheduleError::Invalid { .. })
    ));
    let twice = [
        definition(ID, Desired::Enabled),
        definition(ID, Desired::Enabled),
    ];
    assert!(matches!(
        install_definitions(&mut fixture.t, path, &twice),
        Err(ScheduleError::Invalid { .. })
    ));
    assert_eq!(fixture.t.installed_ids().unwrap(), [OTHER]);
}

#[test]
fn params_accept_additive_fields_and_validate_known_fields() {
    let base = json!({
        "instance_id": 1, "schedule_id": ID, "working_directory": "/srv/workspace",
        "calendar": "daily", "command": "true", "timeout_seconds": 60, "desired": "enabled"
    });
    assert!(parse::<CreateParams>(&base).is_ok());
    let mut extra = base.clone();
    extra["environment"] = json!({"A": "b"});
    assert!(parse::<CreateParams>(&extra).is_ok());
    let mut missing = base.clone();
    missing.as_object_mut().unwrap().remove("command");
    let err = parse::<CreateParams>(&missing).unwrap_err();
    assert!(err.message().starts_with("schedule.invalid"), "{err}");
    let mut desired = base;
    desired["desired"] = json!("running");
    assert!(parse::<CreateParams>(&desired).is_err());
    assert!(parse::<DestroyParams>(&json!({"instance_id": 1, "schedule_id": ID})).is_ok());
}

/// A release container gets every Schedule of the Instance with its timer stopped, also an enabled one: only the
/// release that serves runs timers, and the switch starts the ones the answer marks.
#[test]
fn release_definitions_install_every_timer_stopped() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    let out = release_definitions(
        &mut fixture.t,
        "/opt/rt/bin:/usr/bin",
        &[definition(OTHER, Desired::Enabled)],
    )
    .unwrap();
    let timer = fixture.t.paths(OTHER).unwrap().timer_unit;
    assert_eq!(out, [(timer, true)]);
    assert_eq!(fixture.state("is-enabled"), "disabled");
    assert_eq!(fixture.state("is-active"), "inactive");
    assert_eq!(fixture.t.installed_ids().unwrap(), [OTHER]);
}

#[test]
fn schedule_service_orders_after_network_target_without_network_online() {
    let f = Fixture::new();
    let rendered = spec::render(&f.input, &f.paths()).expect("render schedule");
    assert!(
        rendered.service.contains("After=network.target\n"),
        "{}",
        rendered.service
    );
    assert!(
        !rendered.service.contains("network-online.target"),
        "{}",
        rendered.service
    );
}

#[test]
fn a_schedule_container_must_exist_and_run() {
    assert_eq!(check_container_running(Some("Running")), Ok(()));
    assert_eq!(
        check_container_running(None),
        Err(ScheduleError::TargetUnavailable {})
    );
    for inactive in ["Frozen", "Stopped", "Error"] {
        let err = check_container_running(Some(inactive)).unwrap_err();
        assert_eq!(err.code(), "schedule.target_inactive", "{inactive}: {err}");
        assert!(err.to_string().contains(inactive), "{inactive}: {err}");
    }
}

/// The first install puts the container's run reporter in place and starts its path unit; a repeat changes no
/// reporter file and needs no `systemctl` call for it, so a failing reload is the Schedule's own.
#[test]
fn install_puts_the_run_reporter_in_place_once() {
    let mut fixture = Fixture::new();
    fixture.install().unwrap();
    for file in reporter::files("orbit") {
        let path = fixture.t.guest.at(&file.path);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            file.content,
            "{}",
            file.path
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            file.mode
        );
    }
    assert!(fixture.exists("/etc/systemd/system/paths.target.wants/orbit-schedule-reports.path"));
    // The timer's state is the Schedule's, not the reporter's.
    assert_eq!(fixture.state("is-enabled"), "enabled");
    fixture.fail("reload");
    fixture.t.ensure_reporter().unwrap();
    // A changed reporter file is written again and reloaded.
    fs::write(fixture.t.guest.at("/etc/orbit/schedule-reports.sh"), "old").unwrap();
    assert_eq!(fixture.t.ensure_reporter(), Err(failed("reporter")));
    fixture.pass("reload");
    fixture.t.ensure_reporter().unwrap();
    assert_eq!(
        fs::read_to_string(fixture.t.guest.at("/etc/orbit/schedule-reports.sh")).unwrap(),
        reporter::SCRIPT
    );
}

/// Removing a Schedule deletes its record in the runs folder and the one its reporter holds.
#[test]
fn removal_deletes_the_written_and_the_held_record() {
    let mut fixture = Fixture::new();
    let group = fixture.group();
    fixture.install().unwrap();
    let paths = fixture.paths();
    for (folder, record) in [
        (&paths.runs, &paths.run),
        (&runs::held_folder("orbit"), &paths.held),
    ] {
        fs::create_dir_all(fixture.t.guest.at(folder)).unwrap();
        fs::write(fixture.t.guest.at(record), "1765000000 success exited 0\n").unwrap();
    }
    fixture.t.remove(ID, &group, false).unwrap();
    assert!(!fixture.exists(&paths.run));
    assert!(!fixture.exists(&paths.held));
}
