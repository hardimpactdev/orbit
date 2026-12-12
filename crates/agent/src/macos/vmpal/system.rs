//! The real [`Host`]: runs the bundled `vmpal` CLI with bounded time and output.

use std::time::Duration;

use super::cli::{VmpalCommand, argv};
use super::lifecycle::{CmdOutput, Host};

/// A `start --wait` boots the guest and waits for it to answer.
const START_LIMIT: Duration = Duration::from_secs(15 * 60);
/// A clone copies a VM's disk, copy-on-write when the volume is APFS.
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
                code: out.code(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::TimedOut(_)) => Err("timed out".into()),
            Err(e) => Err(e.to_string()),
        }
    }
}
