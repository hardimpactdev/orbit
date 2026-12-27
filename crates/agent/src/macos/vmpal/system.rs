//! The real [`Host`]: runs the bundled `vmpal` CLI with bounded time and output.

use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use orbit_agent_tools::agent_install::runtime;

use super::cli::{VmpalCommand, argv};
use super::lifecycle::{CmdOutput, Host, NOT_SIGNED_APP};

const HOST_CONN_APP: &str = "/Applications/Conn Server.app";

/// A `start --wait` boots the guest and waits for it to answer.
const START_LIMIT: Duration = Duration::from_secs(15 * 60);
/// A clone copies a VM's disk, copy-on-write when the volume is APFS.
const CLONE_LIMIT: Duration = Duration::from_secs(10 * 60);
const QUICK_LIMIT: Duration = Duration::from_secs(2 * 60);
/// VMPal's own `--timeout` for copying the model environment into a guest.
const COPY_IN_TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// Runs `vmpal` as `run_as` (the `primary_user`'s uid under the root daemon) or as this user.
#[derive(Debug, Clone)]
pub(crate) struct SystemHost {
    run_as: Option<u32>,
    cancel: Option<Arc<AtomicBool>>,
    /// A cap on every run's time limit, below the command's own.
    cap: Option<Duration>,
}

impl SystemHost {
    pub(crate) fn new(run_as: Option<u32>) -> Self {
        Self::with_cancel(run_as, None)
    }

    pub(crate) fn with_cancel(run_as: Option<u32>, cancel: Option<Arc<AtomicBool>>) -> Self {
        Self {
            run_as,
            cancel,
            cap: None,
        }
    }

    /// Caps every run at `cap`: a run still going then has its process group killed.
    pub(crate) fn capped(mut self, cap: Duration) -> Self {
        self.cap = Some(cap);
        self
    }

    /// How long `command` may run on this host.
    pub(super) fn limit(&self, command: &VmpalCommand) -> Duration {
        let limit = limit(command);
        self.cap.map_or(limit, |cap| cap.min(limit))
    }

    /// Runs `argv` within `limit`, killing its process group on timeout or cancellation.
    fn run_argv(
        &self,
        argv: &[String],
        limit: Duration,
        deadline: Option<Instant>,
    ) -> Result<CmdOutput, String> {
        let mut run =
            orbit_command::BoundedCommand::from_argv(argv, limit).ok_or("empty vmpal command")?;
        run.output_limit(OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Truncate);
        if let Some(deadline) = deadline {
            run.deadline(deadline).sensitive();
        }
        if let Some(cancel) = &self.cancel {
            run.cancel_on(Arc::clone(cancel));
        }
        match run.run() {
            Ok(out) => Ok(CmdOutput {
                success: out.success(),
                code: out.code(),
                signal: out.status.signal(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::Cancelled(_)) => Err("cancelled".into()),
            Err(orbit_command::Error::TimedOut(_)) => Err("timed out".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// How long past VMPal's own `--timeout` the host waits for the CLI to exit.
const GRACE: Duration = Duration::from_secs(30);

fn limit(command: &VmpalCommand) -> Duration {
    match command {
        VmpalCommand::Start { .. } => START_LIMIT,
        VmpalCommand::Clone { .. } => CLONE_LIMIT,
        VmpalCommand::Exec { timeout, .. } | VmpalCommand::Copy { timeout, .. } => *timeout + GRACE,
        _ => QUICK_LIMIT,
    }
}

impl SystemHost {
    /// A `0600` host file holding `contents`, owned by the user VMPal runs as, so the user's `vmpal cp` can read it.
    /// The directory owns the file and removes it on every return path.
    pub(super) fn stage(
        &self,
        contents: &[u8],
    ) -> std::io::Result<(tempfile::TempDir, std::path::PathBuf)> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        self.stage_file(|file| {
            std::fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(file)?
                .write_all(contents)
        })
    }

    fn stage_file(
        &self,
        write: impl FnOnce(&std::path::Path) -> std::io::Result<()>,
    ) -> std::io::Result<(tempfile::TempDir, std::path::PathBuf)> {
        use std::os::unix::fs::{PermissionsExt, chown};

        // The root daemon's own temp directory is not one the user can enter; `/tmp` is.
        let dir = if self.run_as.is_some() {
            std::path::PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = tempfile::Builder::new()
            .prefix("orbit-copy-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(dir)?;
        let file = dir.path().join("payload");
        write(&file)?;
        if let Some(uid) = self.run_as {
            // Keep the directory private to root until all writes and file ownership changes are done.
            chown(&file, Some(uid), None)?;
            chown(dir.path(), Some(uid), None)?;
        }
        Ok((dir, file))
    }

    fn copy_staged(
        &self,
        name: &str,
        guest_path: &str,
        contents: &[u8],
        deadline: Option<Instant>,
    ) -> Result<CmdOutput, String> {
        let (_dir, staged) = self
            .stage(contents)
            .map_err(|e| format!("cannot stage the file to copy: {e}"))?;
        let host_path = staged
            .to_str()
            .ok_or("the staged file path is not UTF-8")?
            .to_owned();
        let command = VmpalCommand::Copy {
            from: host_path,
            to: format!("{name}:{guest_path}"),
            timeout: COPY_IN_TIMEOUT,
        };
        self.run_argv(&argv(self.run_as, &command), self.limit(&command), deadline)
    }
}

/// The `Orbit Agent.app` whose main executable is `exe`, a resolved path.
pub(super) fn agent_app(exe: &Path) -> Option<PathBuf> {
    let folder = exe.ancestors().nth(4)?;
    (exe == folder.join(runtime::APP_BUNDLE_AGENT) && runtime::is_app_bundle_dir(folder))
        .then(|| folder.join(runtime::APP_BUNDLE_NAME))
}

impl SystemHost {
    /// A staged zip archive of the bundle `app`, with the bundle folder at its top.
    fn archive(&self, app: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
        self.stage_file(|file| {
            let (Some(app), Some(path)) = (app.to_str(), file.to_str()) else {
                return Err(std::io::Error::other("invalid archive path"));
            };
            let argv = ["/usr/bin/ditto", "-c", "-k", "--keepParent", app, path].map(str::to_owned);
            let output = self
                .run_argv(&argv, QUICK_LIMIT, None)
                .map_err(std::io::Error::other)?;
            if !output.success {
                return Err(std::io::Error::other("ditto failed"));
            }
            Ok(())
        })
    }
}

impl Host for SystemHost {
    fn conn_sha256(&self) -> Result<String, String> {
        let binary = std::path::Path::new(HOST_CONN_APP).join("Contents/MacOS/conn-server");
        runtime::sha256_file(&binary).map_err(|_| "cannot read the host Conn Server".into())
    }

    fn conn_archive(&self) -> Result<(tempfile::TempDir, std::path::PathBuf), String> {
        self.archive(Path::new(HOST_CONN_APP))
            .map_err(|_| "cannot archive the host Conn Server".into())
    }

    fn agent_archive(&self) -> Result<Vec<u8>, &'static str> {
        let app = std::env::current_exe()
            .and_then(std::fs::canonicalize)
            .ok()
            .and_then(|exe| agent_app(&exe))
            .ok_or(NOT_SIGNED_APP)?;
        let argv = [
            "/usr/bin/codesign",
            "--verify",
            "--deep",
            "--strict",
            app.to_str().ok_or(NOT_SIGNED_APP)?,
        ]
        .map(str::to_owned);
        if !self
            .run_argv(&argv, QUICK_LIMIT, None)
            .is_ok_and(|output| output.success)
        {
            return Err(NOT_SIGNED_APP);
        }
        self.archive(&app)
            .and_then(|(_dir, path)| std::fs::read(path))
            .map_err(|_| "cannot archive the agent app")
    }

    fn copy_in(&self, name: &str, guest_path: &str, contents: &[u8]) -> Result<CmdOutput, String> {
        self.copy_staged(name, guest_path, contents, None)
    }

    fn copy_in_until(
        &self,
        name: &str,
        guest_path: &str,
        contents: &[u8],
        deadline: Instant,
    ) -> Result<CmdOutput, String> {
        self.copy_staged(name, guest_path, contents, Some(deadline))
    }

    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
        self.run_argv(&argv(self.run_as, command), self.limit(command), None)
    }

    fn run_until(&self, command: &VmpalCommand, deadline: Instant) -> Result<CmdOutput, String> {
        self.run_argv(
            &argv(self.run_as, command),
            self.limit(command),
            Some(deadline),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use super::*;

    fn sleeper() -> Vec<String> {
        vec!["/bin/sleep".into(), "30".into()]
    }

    #[test]
    fn a_cap_lowers_every_limit_but_never_raises_one() {
        let host = SystemHost::new(None);
        assert_eq!(host.limit(&VmpalCommand::List), QUICK_LIMIT);
        let capped = host.capped(Duration::from_secs(5));
        assert_eq!(capped.limit(&VmpalCommand::List), Duration::from_secs(5));
        let exec = VmpalCommand::Exec {
            name: "x".into(),
            cwd: None,
            timeout: Duration::from_secs(1),
            command: vec!["/bin/true".into()],
        };
        assert_eq!(
            SystemHost::new(None)
                .capped(Duration::from_secs(60))
                .limit(&exec),
            Duration::from_secs(1) + GRACE
        );
    }

    #[test]
    fn an_expired_session_deadline_prevents_spawn_even_with_host_grace() {
        let command = VmpalCommand::Exec {
            name: "x".into(),
            cwd: None,
            timeout: Duration::from_secs(5),
            command: vec!["/bin/true".into()],
        };
        assert_eq!(
            SystemHost::new(None)
                .run_until(&command, Instant::now())
                .unwrap_err(),
            "timed out"
        );
    }

    #[test]
    fn a_run_past_its_limit_is_killed_promptly() {
        let started = Instant::now();
        let error = SystemHost::new(None)
            .run_argv(&sleeper(), Duration::from_millis(200), None)
            .unwrap_err();
        assert_eq!(error, "timed out");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancellation_kills_a_running_command_and_refuses_the_next() {
        let cancel = Arc::new(AtomicBool::new(false));
        let host = SystemHost::with_cancel(None, Some(Arc::clone(&cancel)));
        let signal = std::thread::spawn({
            let cancel = Arc::clone(&cancel);
            move || {
                std::thread::sleep(Duration::from_millis(200));
                cancel.store(true, Ordering::Release);
            }
        });
        let started = Instant::now();
        assert_eq!(
            host.run_argv(&sleeper(), QUICK_LIMIT, None).unwrap_err(),
            "cancelled"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        signal.join().unwrap();
        // Once cancelled, a VMPal run fails before anything spawns.
        assert_eq!(host.run(&VmpalCommand::List).unwrap_err(), "cancelled");
    }

    #[test]
    fn the_staged_file_is_private_and_gone_once_dropped() {
        let host = SystemHost::new(None);
        let (dir, path) = host.stage(b"token").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"token");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(dir);
        assert!(!path.exists());
    }
}
