use std::io;

use orbit_command::{BoundedCommand, Error, Overflow};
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

/// Runs `command` to its end within its time limit, keeping at most `output_limit` bytes of standard output (none when 0)
/// and no standard error. Input and output are secret: the runner wipes its copies, and the caller gets standard output
/// in a buffer that wipes itself. A stopped run has its process group killed and its child reaped before this returns, so
/// a failed invocation never races logout or the removal of its folder.
pub(super) fn run(
    mut command: BoundedCommand,
    output_limit: usize,
) -> Result<Zeroizing<Vec<u8>>, Failure> {
    command
        .sensitive()
        .discard_stderr()
        .on_overflow(Overflow::Kill);
    if output_limit == 0 {
        command.discard_stdout();
    } else {
        command.stdout_limit(output_limit);
    }
    match command.run() {
        Ok(output) => {
            let stdout = Zeroizing::new(output.stdout);
            let mut stderr = Zeroizing::new(output.stderr);
            stderr.clear();
            if !output.status.success() {
                return Err(Failure::Exit(
                    output
                        .status
                        .code()
                        .and_then(|code| u32::try_from(code).ok()),
                ));
            }
            Ok(stdout)
        }
        Err(error) => Err(failure(error)),
    }
}

fn failure(error: Error) -> Failure {
    let wiped = |partial: orbit_command::Partial| {
        drop(Zeroizing::new(partial.stdout));
        drop(Zeroizing::new(partial.stderr));
    };
    match error {
        Error::Spawn(error) | Error::Wait(error) => Failure::from(error),
        Error::TimedOut(partial) | Error::Cancelled(partial) => {
            wiped(partial);
            Failure::Timeout
        }
        Error::OutputLimit(partial) => {
            wiped(partial);
            Failure::OutputLimit
        }
        _ => Failure::Io(io::ErrorKind::Other),
    }
}
