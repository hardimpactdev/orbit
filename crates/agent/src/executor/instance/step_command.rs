//! Run lifecycle steps as the workspace owner with private input and output.

use std::time::{Duration, Instant};

use orbit_incus::{FilePath, Local, LocalCommand};
use orbit_proto::ActionError;
use zeroize::Zeroizing;

use super::{dev_env, incus::incus_error, phases::StepFailure};
use crate::executor::roles::instances;

pub(super) struct StepCommand<'a> {
    pub id: u64,
    pub instance_name: Option<&'a str>,
    pub application: &'a str,
    /// The prefix of the development environment file, when the step exports it.
    pub dev_env: Option<&'a str>,
    /// Export the shared package cache environment variables (`/srv/orbit-cache/*`).
    /// True for development instances and production preparation builds; false for live production
    /// release containers and teardown.
    pub pkg_cache: bool,
    /// The root-only file in the container that takes the step's output ([`log_path`]); none drops it. Output may hold
    /// secrets, so it never reaches an answer or an error: a failure names only this file.
    pub log: Option<String>,
}

/// Where a development Instance's setup step `step` of `prefix` leaves its output: `/var/log/<prefix>-step-<step>.log`,
/// `root:root 0600`, replaced by each run. Step names are `[a-z0-9-]{1,63}`.
pub(super) fn log_path(prefix: &str, step: &str) -> String {
    format!("/var/log/{}{step}.log", log_prefix(prefix))
}

/// The name every step log of `prefix` starts with in `/var/log`.
fn log_prefix(prefix: &str) -> String {
    format!("{prefix}-step-")
}

/// Whether `name` in `/var/log` is a step log of `prefix`: exactly [`log_path`]'s name for a valid step name, so no
/// other file there, such as `<prefix>-step-build.debug.log`, is ever taken for one.
pub(super) fn is_log_name(prefix: &str, name: &str) -> bool {
    name.strip_prefix(&log_prefix(prefix))
        .and_then(|step| step.strip_suffix(".log"))
        .is_some_and(super::machine::valid_step_name)
}

// Runs as root before `runuser` drops to `agent`: a new file only root can open takes the output, so the step's
// processes write to it through the inherited descriptor but cannot open, read, or replace it. The step itself runs with
// the caller's umask. A log that cannot be made stops the step before it runs, with only [`LOG_UNAVAILABLE`] on the
// captured standard error: the step's own output never reaches it.
const OUTPUT: &str = r#"
log=$1
shift
if [ "$log" = /dev/null ]; then
    exec "$@" >/dev/null 2>&1
fi
unavailable() {
    printf '%s\n' orbit-step-log-unavailable >&2
    exit 125
}
mask=$(umask)
umask 077
rm -f -- "$log" || unavailable
set -C
command exec 3>"$log" || unavailable
set +C
umask "$mask"
exec "$@" >&3 2>&3 3>&-
"#;

/// The line [`OUTPUT`] writes when it cannot make the step's log.
const LOG_UNAVAILABLE: &str = "orbit-step-log-unavailable";

// Read the entire script before starting it so its commands see EOF on stdin.
const LAUNCH: &str = r#"
IFS= read -r -d '' script || :
if [ ! -d /srv/orbit-cache ]; then
    unset COMPOSER_CACHE_DIR NPM_CONFIG_CACHE BUN_INSTALL_CACHE_DIR pnpm_config_store_dir
fi
if [ "$#" -gt 0 ] && [ -r "$1" ]; then
    set -a
    . "$1"
    set +a
fi
exec /bin/bash -eu /dev/fd/3 3< <(printf '%s' "$script")
"#;

impl StepCommand<'_> {
    fn argv(&self, seconds: u64) -> Vec<String> {
        let mut argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            OUTPUT.into(),
            "orbit-step-output".into(),
            self.log.clone().unwrap_or_else(|| "/dev/null".into()),
            "/usr/sbin/runuser".into(),
            "-u".into(),
            "agent".into(),
            "--".into(),
            "/usr/bin/env".into(),
            format!("ORBIT_INSTANCE_ID={}", self.id),
        ];
        if let Some(name) = self.instance_name {
            argv.push(format!("ORBIT_INSTANCE_NAME={name}"));
        }
        if self.pkg_cache {
            for (key, value) in instances::PKG_CACHE_ENV {
                argv.push(format!("{key}={value}"));
            }
        }
        argv.extend([
            "/usr/bin/timeout".into(),
            "--kill-after=10".into(),
            seconds.to_string(),
            "/bin/bash".into(),
            "-eu".into(),
            "-c".into(),
            LAUNCH.into(),
            "orbit-step".into(),
        ]);
        if let Some(prefix) = self.dev_env {
            argv.push(dev_env::path(prefix));
        }
        argv
    }

    fn command<'a>(&'a self, argv: &'a [String], script: &'a str) -> LocalCommand<'a> {
        LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd: self.application,
            stdin: Some(script.as_bytes()),
            max_output: 4096,
        }
    }

    /// The script travels over Incus's stdin websocket. Output may also contain secrets.
    pub(super) fn run(
        &self,
        project: &str,
        container: &str,
        seconds: u64,
        script: &str,
    ) -> Result<(), StepFailure> {
        let argv = self.argv(seconds);
        let command = self.command(&argv, script);
        let deadline = Instant::now() + Duration::from_secs(seconds + 30);
        let done = Local::default()
            .exec(project, container, &command, deadline)
            .map_err(|error| StepFailure::Execution(error.code.into()))?;
        self.outcome(done.code, &done.stderr)
    }

    /// The step's outcome from its exit `code` and the wrapper's captured standard error, which never holds the step's
    /// own output.
    fn outcome(&self, code: i64, stderr: &[u8]) -> Result<(), StepFailure> {
        if let Some(log) = &self.log
            && String::from_utf8_lossy(stderr)
                .lines()
                .any(|line| line == LOG_UNAVAILABLE)
        {
            return Err(StepFailure::Execution(format!(
                "step.log_unavailable: could not make the step log {log}; the step did not run"
            )));
        }
        StepFailure::check_status(code, self.log.as_deref())
    }
}

/// Step logs held aside while a seed snapshot is taken: a copy of the seed must not hold what the default's steps
/// printed.
pub(super) trait LogFiles {
    /// The names in folder `dir`.
    fn list(&mut self, dir: &str) -> Result<Vec<String>, String>;
    /// The regular file `path`, or `None` when it is absent; any other kind fails.
    fn read(&mut self, path: &str) -> Result<Option<Zeroizing<Vec<u8>>>, String>;
    fn remove(&mut self, path: &str) -> Result<(), String>;
    /// Whether the regular file `path` is there, read with a deadline of its own after a failed [`LogFiles::remove`].
    fn present(&mut self, path: &str) -> Result<bool, String>;
    /// Writes `bytes` to `path` as `root:root 0600`, replacing a file there.
    fn write(&mut self, path: &str, bytes: &[u8]) -> Result<(), String>;
}

/// Runs `take` with every step log of `prefix` out of the container, then puts each back, also when `take` fails. Every
/// log is read before any goes; a failed removal puts back those already gone, and the one it failed on unless it is
/// read back as still there, since a removal cut off by a timeout may have taken it anyway. [`Logs`] holds at most the last
/// [`LOG_HELD_MAX`] bytes of a log, so a longer one comes back as its tail.
pub(super) fn without_logs<T>(
    fs: &mut impl LogFiles,
    prefix: &str,
    take: impl FnOnce() -> Result<T, ActionError>,
) -> Result<T, ActionError> {
    let mut held = Vec::new();
    for name in fs.list(LOG_DIR)? {
        if is_log_name(prefix, &name) {
            let path = format!("{LOG_DIR}/{name}");
            if let Some(bytes) = fs.read(&path)? {
                held.push((path, bytes));
            }
        }
    }
    for (gone, (path, _)) in held.iter().enumerate() {
        if let Err(error) = fs.remove(path) {
            let gone = if matches!(fs.present(path), Ok(true)) {
                gone
            } else {
                gone + 1
            };
            return Err(match put_back(fs, &held[..gone]) {
                Ok(()) => error,
                Err(again) => format!("{error}; {again}"),
            }
            .into());
        }
    }
    let taken = take();
    match (taken, put_back(fs, &held)) {
        (taken, Ok(())) => taken,
        (Ok(_), Err(again)) => Err(again.into()),
        (Err(error), Err(again)) => Err(ActionError::from_parts(
            format!("{}; {again}", error.message()),
            Some(error.code().into()),
            error.phase().map(str::to_owned),
        )),
    }
}

/// Writes every held log back, trying each, and names those that failed.
fn put_back(fs: &mut impl LogFiles, held: &[(String, Zeroizing<Vec<u8>>)]) -> Result<(), String> {
    let failed: Vec<String> = held
        .iter()
        .filter_map(|(path, bytes)| {
            fs.write(path, bytes)
                .err()
                .map(|error| format!("{path}: {error}"))
        })
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("step.log_restore_failed: {}", failed.join("; ")))
    }
}

const LOG_DIR: &str = "/var/log";

/// The most of one step log held aside in memory: its last bytes, where a failure shows.
const LOG_HELD_MAX: usize = 4 * 1024 * 1024;

/// Keeps the last [`LOG_HELD_MAX`] bytes written to it.
struct Tail(Zeroizing<Vec<u8>>);

impl std::io::Write for Tail {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        if self.0.len() > 2 * LOG_HELD_MAX {
            let over = self.0.len() - LOG_HELD_MAX;
            self.0.drain(..over);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Tail {
    fn into_held(mut self) -> Zeroizing<Vec<u8>> {
        let len = self.0.len();
        if len > LOG_HELD_MAX {
            self.0.drain(..len - LOG_HELD_MAX);
        }
        self.0
    }
}

/// The step logs of a container through the Incus file API.
pub(super) struct Logs<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl Logs<'_> {
    fn path<'p>(&'p self, path: &'p str) -> Result<FilePath<'p>, String> {
        FilePath::new(self.project, self.name, path).map_err(incus_error)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }
}

impl LogFiles for Logs<'_> {
    fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
        Local::default()
            .list_files(self.path(dir)?, Self::soon())
            .map_err(incus_error)
    }

    fn read(&mut self, path: &str) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        let mut tail = Tail(Zeroizing::new(Vec::new()));
        let held = Local::default()
            .get_file(self.path(path)?, &mut tail, Self::soon())
            .map_err(incus_error)?;
        Ok(held.map(|_| tail.into_held()))
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        Local::default()
            .delete_file(self.path(path)?, Self::soon())
            .map(drop)
            .map_err(incus_error)
    }

    fn present(&mut self, path: &str) -> Result<bool, String> {
        let info = Local::default()
            .stat_file(self.path(path)?, Self::soon())
            .map_err(incus_error)?;
        Ok(info.is_some_and(|info| info.kind == orbit_incus::FileKind::File))
    }

    fn write(&mut self, path: &str, bytes: &[u8]) -> Result<(), String> {
        let owner = orbit_incus::FileOwner {
            uid: 0,
            gid: 0,
            mode: 0o600,
        };
        Local::default()
            .publish_file(self.path(path)?, owner, bytes, Self::soon())
            .map_err(incus_error)
    }
}

#[cfg(test)]
mod tests {
    use super::StepCommand;

    #[test]
    fn step_shell_runs_multiline_input_in_the_app_folder_with_stdin_closed() {
        let checkout = tempfile::tempdir().unwrap();
        let cwd = checkout.path().join("apps/web");
        std::fs::create_dir_all(&cwd).unwrap();
        let step = StepCommand {
            id: 12,
            instance_name: None,
            application: cwd.to_str().unwrap(),
            dev_env: None,
            pkg_cache: false,
            log: None,
        };
        let output = run_as_root_without_runuser(
            &step,
            b"if read unexpected; then exit 6; fi\nprintf '%s:%s' \"$PWD\" \"$#\" > where\necho private-output >&2\nexit 17\n",
        );
        assert_eq!(output.status.code(), Some(17));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(
            std::fs::read_to_string(cwd.join("where")).unwrap(),
            format!("{}:0", cwd.display())
        );
    }

    /// Runs the step's argv without `runuser`, `env` and `timeout`, which need root: the output wrapper, then the launch
    /// shell reading `script` on stdin.
    fn run_as_root_without_runuser(step: &StepCommand<'_>, script: &[u8]) -> std::process::Output {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let argv = step.argv(30);
        assert_eq!(argv[5], "/usr/sbin/runuser");
        let bash = argv.iter().position(|arg| arg == "/bin/bash").unwrap();
        // The caller's umask, which the step must keep.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "umask 027; exec \"$@\"", "with-umask"])
            .args(&argv[..5])
            .args(&argv[bash..])
            .current_dir(step.application)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script).unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn a_failed_step_leaves_its_output_in_a_replaced_root_only_log_and_names_only_the_log() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("orbit-step-migrate.log");
        std::fs::write(&log, "earlier run\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        let step = StepCommand {
            id: 12,
            instance_name: None,
            application: dir.path().to_str().unwrap(),
            dev_env: None,
            pkg_cache: false,
            log: Some(log.to_str().unwrap().into()),
        };
        let output = run_as_root_without_runuser(
            &step,
            b"umask\n: > made\necho private-output >&2\nexit 3\n",
        );
        assert_eq!(output.status.code(), Some(3));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "0027\nprivate-output\n"
        );
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&log), 0o600);
        // The step's own files follow the caller's umask, not the log's.
        assert_eq!(mode(&dir.path().join("made")), 0o640);
        assert!(step.outcome(0, &output.stderr).is_ok());

        let failure = super::StepFailure::check_status(3, step.log.as_deref()).unwrap_err();
        let message = failure.to_string();
        assert_eq!(failure.exit_code(), Some(3));
        assert!(message.contains(log.to_str().unwrap()), "{message}");
        assert!(!message.contains("private-output"), "{message}");
        assert_eq!(
            super::log_path("orbit", "migrate"),
            "/var/log/orbit-step-migrate.log"
        );
    }

    #[test]
    fn a_log_that_cannot_be_made_stops_the_step_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let step = StepCommand {
            id: 12,
            instance_name: None,
            application: dir.path().to_str().unwrap(),
            dev_env: None,
            pkg_cache: false,
            log: Some(dir.path().join("missing/step.log").to_str().unwrap().into()),
        };
        let output = run_as_root_without_runuser(&step, b": > ran\nexit 0\n");
        assert!(!dir.path().join("ran").exists());
        let failure = step
            .outcome(output.status.code().unwrap().into(), &output.stderr)
            .unwrap_err();
        assert_eq!(failure.exit_code(), None);
        let message = failure.to_string();
        assert!(message.starts_with("step.log_unavailable: "), "{message}");
        assert!(!message.contains("its output is in"), "{message}");
        // Without a log, the marker is never looked for.
        let quiet = StepCommand { log: None, ..step };
        assert!(quiet.outcome(0, super::LOG_UNAVAILABLE.as_bytes()).is_ok());
    }

    #[derive(Default)]
    struct Logs {
        files: std::collections::BTreeMap<String, Vec<u8>>,
        fail_remove: Option<String>,
        /// A failing removal that has unlinked the file first, as one cut off by a timeout may have.
        unlink_then_fail: bool,
        written: Vec<String>,
    }

    impl super::LogFiles for Logs {
        fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
            Ok(self
                .files
                .keys()
                .filter_map(|path| path.strip_prefix(&format!("{dir}/")))
                .map(str::to_owned)
                .collect())
        }
        fn read(&mut self, path: &str) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, String> {
            Ok(self.files.get(path).cloned().map(zeroize::Zeroizing::new))
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            if self.fail_remove.as_deref() == Some(path) {
                if self.unlink_then_fail {
                    self.files.remove(path);
                }
                return Err(format!("cannot remove {path}"));
            }
            self.files.remove(path);
            Ok(())
        }
        fn present(&mut self, path: &str) -> Result<bool, String> {
            Ok(self.files.contains_key(path))
        }
        fn write(&mut self, path: &str, bytes: &[u8]) -> Result<(), String> {
            self.written.push(path.into());
            self.files.insert(path.into(), bytes.to_vec());
            Ok(())
        }
    }

    /// [`Logs`] the snapshot callback can also read.
    struct Shared<'a>(&'a std::cell::RefCell<Logs>);

    impl super::LogFiles for Shared<'_> {
        fn list(&mut self, dir: &str) -> Result<Vec<String>, String> {
            self.0.borrow_mut().list(dir)
        }
        fn read(&mut self, path: &str) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, String> {
            self.0.borrow_mut().read(path)
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(path)
        }
        fn present(&mut self, path: &str) -> Result<bool, String> {
            self.0.borrow_mut().present(path)
        }
        fn write(&mut self, path: &str, bytes: &[u8]) -> Result<(), String> {
            self.0.borrow_mut().write(path, bytes)
        }
    }

    fn logs() -> Logs {
        let mut logs = Logs::default();
        for (path, text) in [
            ("/var/log/orbit-step-migrate.log", "token=secret"),
            ("/var/log/orbit-step-build.log", "built"),
            ("/var/log/syslog", "kept"),
            ("/var/log/alt-step-migrate.log", "other prefix"),
            ("/var/log/orbit-step-build.debug.log", "not a step log"),
        ] {
            logs.files.insert(path.into(), text.as_bytes().to_vec());
        }
        logs
    }

    #[test]
    fn a_seed_snapshot_holds_no_step_log_and_the_default_gets_each_back() {
        let fs = logs();
        let before = fs.files.clone();
        // What the container holds while the snapshot runs.
        let during = std::cell::RefCell::new(None);
        let files = std::cell::RefCell::new(fs);
        super::without_logs(&mut Shared(&files), "orbit", || {
            *during.borrow_mut() = Some(files.borrow().files.clone());
            Ok(())
        })
        .unwrap();
        let fs = files.into_inner();
        let during = during.into_inner().expect("the snapshot ran");
        assert_eq!(
            during.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "/var/log/alt-step-migrate.log",
                "/var/log/orbit-step-build.debug.log",
                "/var/log/syslog"
            ]
        );
        assert_eq!(fs.files, before);
        assert_eq!(
            fs.written,
            [
                "/var/log/orbit-step-build.log",
                "/var/log/orbit-step-migrate.log"
            ]
        );
    }

    #[test]
    fn a_removal_that_failed_after_unlinking_puts_that_log_back_too() {
        let mut fs = logs();
        let before = fs.files.clone();
        fs.fail_remove = Some("/var/log/orbit-step-migrate.log".into());
        fs.unlink_then_fail = true;
        let error = super::without_logs(&mut fs, "orbit", || -> Result<(), _> {
            panic!("the snapshot must not be taken")
        })
        .unwrap_err();
        assert!(error.message().contains("cannot remove"), "{error:?}");
        assert_eq!(fs.files, before);
        assert_eq!(
            fs.written,
            [
                "/var/log/orbit-step-build.log",
                "/var/log/orbit-step-migrate.log"
            ]
        );
    }

    #[test]
    fn only_exact_step_log_names_are_step_logs() {
        for name in ["orbit-step-migrate.log", "orbit-step-a1-b.log"] {
            assert!(super::is_log_name("orbit", name), "{name}");
        }
        for name in [
            "orbit-step-build.debug.log",
            "orbit-step-.log",
            "orbit-step-Build.log",
            "orbit-step-x.log.1",
            "alt-step-x.log",
            "orbit-alt-step-x.log",
        ] {
            assert!(!super::is_log_name("orbit", name), "{name}");
        }
    }

    #[test]
    fn a_long_step_log_is_held_as_its_tail() {
        use std::io::Write;

        let mut tail = super::Tail(zeroize::Zeroizing::new(Vec::new()));
        let chunk = vec![b'a'; super::LOG_HELD_MAX];
        for _ in 0..3 {
            tail.write_all(&chunk).unwrap();
        }
        tail.write_all(b"the failure").unwrap();
        let held = tail.into_held();
        assert_eq!(held.len(), super::LOG_HELD_MAX);
        assert!(held.ends_with(b"the failure"));
    }

    #[test]
    fn a_failed_snapshot_still_puts_every_step_log_back() {
        let mut fs = logs();
        let before = fs.files.clone();
        let error = super::without_logs(&mut fs, "orbit", || -> Result<(), _> {
            Err(orbit_proto::ActionError::coded(
                "incus.api_failed",
                "no snapshot",
            ))
        })
        .unwrap_err();
        assert_eq!(error.code(), "incus.api_failed");
        assert_eq!(fs.files, before);
    }

    #[test]
    fn a_failed_removal_puts_back_what_went_and_takes_no_snapshot() {
        let mut fs = logs();
        let before = fs.files.clone();
        fs.fail_remove = Some("/var/log/orbit-step-migrate.log".into());
        let error = super::without_logs(&mut fs, "orbit", || -> Result<(), _> {
            panic!("the snapshot must not be taken")
        })
        .unwrap_err();
        assert!(error.message().contains("cannot remove"), "{error:?}");
        assert_eq!(fs.files, before);
        assert_eq!(fs.written, ["/var/log/orbit-step-build.log"]);
    }

    #[test]
    fn step_command_uses_the_app_cwd_and_sends_the_script_only_on_stdin() {
        let step = StepCommand {
            id: 12,
            instance_name: Some("default"),
            application: "/srv/workspace/apps/web",
            dev_env: Some("orbit"),
            pkg_cache: true,
            log: None,
        };
        let script = "printf '%s' test-only-secret";
        let argv = step.argv(30);
        let command = step.command(&argv, script);
        assert_eq!(command.cwd, "/srv/workspace/apps/web");
        assert_eq!(command.stdin, Some(script.as_bytes()));
        assert!(
            command
                .argv
                .iter()
                .all(|arg| !arg.contains("test-only-secret"))
        );
        assert!(
            command
                .argv
                .iter()
                .any(|arg| arg == "ORBIT_INSTANCE_NAME=default")
        );
        for (key, value) in crate::executor::roles::instances::PKG_CACHE_ENV {
            let entry = format!("{key}={value}");
            assert!(command.argv.iter().any(|arg| arg == &entry), "{entry}");
        }
        assert!(
            command
                .argv
                .iter()
                .any(|arg| arg == "pnpm_config_store_dir=/srv/orbit-cache/pnpm")
        );
        assert!(
            command
                .argv
                .iter()
                .all(|arg| !arg.contains("PNPM_STORE_DIR"))
        );
        assert_eq!(command.argv.last().unwrap(), "/etc/orbit/instance.env");

        // Live production release steps must never export shared cache environment variables.
        let prod_live = StepCommand {
            pkg_cache: false,
            dev_env: None,
            ..step
        };
        let prod_argv = prod_live.argv(30);
        for (key, _) in crate::executor::roles::instances::PKG_CACHE_ENV {
            assert!(
                prod_argv
                    .iter()
                    .all(|arg| !arg.starts_with(&format!("{key}="))),
                "live production step must not export {key}: {prod_argv:?}"
            );
        }
    }

    #[test]
    fn step_shell_unsets_pkg_cache_env_including_pnpm_config_store_dir_when_mount_absent() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let checkout = tempfile::tempdir().unwrap();
        let step = StepCommand {
            id: 12,
            instance_name: Some("default"),
            application: checkout.path().to_str().unwrap(),
            dev_env: None,
            pkg_cache: true,
            log: None,
        };
        let argv = step.argv(30);
        let bash = argv.iter().position(|arg| arg == "/bin/bash").unwrap();
        let mut cmd = Command::new(&argv[bash]);
        cmd.args(&argv[bash + 1..])
            .current_dir(step.application)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in crate::executor::roles::instances::PKG_CACHE_ENV {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"printf '%s|%s|%s|%s' \"${COMPOSER_CACHE_DIR:-}\" \"${NPM_CONFIG_CACHE:-}\" \"${BUN_INSTALL_CACHE_DIR:-}\" \"${pnpm_config_store_dir:-}\" > env.out\n",
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let expected = if std::path::Path::new("/srv/orbit-cache").is_dir() {
            "/srv/orbit-cache/composer|/srv/orbit-cache/npm|/srv/orbit-cache/bun|/srv/orbit-cache/pnpm"
        } else {
            "|||"
        };
        assert_eq!(
            std::fs::read_to_string(checkout.path().join("env.out")).unwrap(),
            expected
        );
    }
}
