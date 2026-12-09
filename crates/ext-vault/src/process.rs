use std::io;
use std::time::{Duration, Instant};

use subprocess::{Exec, Job, Redirection};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy)]
pub(super) enum Failure {
    Io(io::ErrorKind),
    Timeout,
    OutputLimit,
    Exit(Option<u32>),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut => Self::Timeout,
            kind => Self::Io(kind),
        }
    }
}

// Reap the child before a failed invocation can start logout or remove its cwd.
struct Child(Job);

impl Drop for Child {
    fn drop(&mut self) {
        // kill skips children already reaped by wait_timeout.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(super) fn run(
    command: Exec,
    timeout: Duration,
    output_limit: usize,
) -> Result<Zeroizing<Vec<u8>>, Failure> {
    let stdout = if output_limit == 0 {
        Redirection::Null
    } else {
        Redirection::Pipe
    };
    let mut child = Child(command.stdout(stdout).stderr(Redirection::Null).start()?);
    let start = Instant::now();
    let mut output = Zeroizing::new(Vec::new());
    child
        .0
        .communicate()?
        .limit_time(timeout)
        .limit_size(output_limit + 1)
        .read_to(&mut *output, io::sink())?;
    if output.len() > output_limit {
        return Err(Failure::OutputLimit);
    }

    let status = child
        .0
        .wait_timeout(timeout.saturating_sub(start.elapsed()))?
        .ok_or(Failure::Timeout)?;
    if !status.success() {
        return Err(Failure::Exit(status.code()));
    }
    Ok(output)
}
