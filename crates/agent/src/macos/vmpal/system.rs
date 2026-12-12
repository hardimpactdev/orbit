//! The real [`Host`]: runs the bundled `vmpal` CLI with bounded time and output, and deletes clone bundles.

use std::path::Path;
use std::time::Duration;

use super::cli::{CLONES_DIR, VmpalCommand, argv};
use super::lifecycle::{CmdOutput, Host};

/// A `start --wait` boots the guest and waits for it to answer.
const START_LIMIT: Duration = Duration::from_secs(15 * 60);
/// A clone copies a bundle, copy-on-write when the volume is APFS.
const CLONE_LIMIT: Duration = Duration::from_secs(10 * 60);
const QUICK_LIMIT: Duration = Duration::from_secs(2 * 60);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// Runs `vmpal` as `run_as` (the `primary_user`'s uid under the root daemon) or as this user.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SystemHost {
    run_as: Option<u32>,
}

impl SystemHost {
    pub(crate) fn new(run_as: Option<u32>) -> Self {
        Self { run_as }
    }
}

fn limit(command: &VmpalCommand) -> Duration {
    match command {
        VmpalCommand::Start { .. } => START_LIMIT,
        VmpalCommand::Clone { .. } => CLONE_LIMIT,
        _ => QUICK_LIMIT,
    }
}

impl Host for SystemHost {
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
        let argv = argv(self.run_as, command);
        let mut run = orbit_command::BoundedCommand::from_argv(&argv, limit(command))
            .ok_or("empty vmpal command")?;
        run.output_limit(OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Truncate);
        match run.run() {
            Ok(out) => Ok(CmdOutput {
                success: out.success(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::TimedOut(_)) => Err("timed out".into()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn bundle_exists(&self, path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }

    fn remove_bundle(&self, path: &Path) -> Result<(), String> {
        remove_clone_bundle(path)
    }
}

/// Deletes the clone bundle at `path`, which must be a `.vmpal` directly under [`CLONES_DIR`]. A bundle already gone
/// is `Ok`; a symlink is refused rather than followed.
fn remove_clone_bundle(path: &Path) -> Result<(), String> {
    let inside = path.parent() == Some(Path::new(CLONES_DIR))
        && path.extension().is_some_and(|e| e == "vmpal")
        && path.file_stem().is_some_and(|s| !s.is_empty());
    if !inside {
        return Err(format!("{} is not a clone bundle", path.display()));
    }
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    if !meta.is_dir() {
        return Err(format!("{} is not a bundle directory", path.display()));
    }
    std::fs::remove_dir_all(path).map_err(|e| e.to_string())
}

/// A clone bundle path that [`remove_clone_bundle`] accepts, for tests.
#[cfg(test)]
pub(crate) fn sample_clone_bundle() -> std::path::PathBuf {
    std::path::PathBuf::from(CLONES_DIR).join("orbit-task-1.vmpal")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_vmpal_bundles_directly_under_the_clones_folder_can_be_deleted() {
        for outside in [
            "/",
            "/Volumes/Data/mac-templates/mac-base.vmpal",
            "/Volumes/Data/mac-vms/orbit-task-1",
            "/Volumes/Data/mac-vms/sub/orbit-task-1.vmpal",
            "/Volumes/Data/mac-vms/.vmpal",
            "/tmp/orbit-task-1.vmpal",
        ] {
            assert!(
                remove_clone_bundle(Path::new(outside)).is_err(),
                "{outside}"
            );
        }
        // Inside the folder and absent: nothing to delete.
        assert!(remove_clone_bundle(&sample_clone_bundle()).is_ok());
    }
}
