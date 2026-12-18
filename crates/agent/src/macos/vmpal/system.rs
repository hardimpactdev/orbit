//! The real [`Host`]: runs the bundled `vmpal` CLI with bounded time and output.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::cli::{VmpalCommand, argv};
use super::lifecycle::{CmdOutput, Host};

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
}

impl SystemHost {
    pub(crate) fn new(run_as: Option<u32>) -> Self {
        Self {
            run_as,
            cancel: None,
        }
    }

    pub(crate) fn with_cancel(run_as: Option<u32>, cancel: Option<Arc<AtomicBool>>) -> Self {
        Self { run_as, cancel }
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
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, chown};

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
        std::fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)?
            .write_all(contents)?;
        if let Some(uid) = self.run_as {
            // Keep the directory private to root until all writes and file ownership changes are done.
            chown(&file, Some(uid), None)?;
            chown(dir.path(), Some(uid), None)?;
        }
        Ok((dir, file))
    }
}

impl Host for SystemHost {
    fn copy_in(&self, name: &str, guest_path: &str, contents: &[u8]) -> Result<CmdOutput, String> {
        let (_dir, staged) = self
            .stage(contents)
            .map_err(|e| format!("cannot stage the file to copy: {e}"))?;
        let host_path = staged
            .to_str()
            .ok_or("the staged file path is not UTF-8")?
            .to_owned();
        self.run(&VmpalCommand::Copy {
            from: host_path,
            to: format!("{name}:{guest_path}"),
            timeout: COPY_IN_TIMEOUT,
        })
    }

    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
        let argv = argv(self.run_as, command);
        let mut run = orbit_command::BoundedCommand::from_argv(&argv, limit(command))
            .ok_or("empty vmpal command")?;
        run.output_limit(OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Truncate);
        if let Some(cancel) = &self.cancel {
            run.cancel_on(Arc::clone(cancel));
        }
        match run.run() {
            Ok(out) => Ok(CmdOutput {
                success: out.success(),
                code: out.code(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::Cancelled(_)) => Err("cancelled".into()),
            Err(orbit_command::Error::TimedOut(_)) => Err("timed out".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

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
