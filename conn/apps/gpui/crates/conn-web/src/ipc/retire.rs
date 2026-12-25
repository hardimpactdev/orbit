//! Stopping a helper of another signing identity that no client of ours can talk to.
//!
//! A server admits only the client identity it was built for, so a helper that an app under an
//! older identity left running refuses our `HELLO` and cannot be asked to make way. What it
//! proves about itself does not depend on that: the kernel names the process behind the socket,
//! and [`PeerRequirement`] checks its signature exactly as for any peer. Only a process that
//! passes is signalled. Nothing here widens who a connection is accepted from.

use super::{IpcError, PeerRequirement, RunningCode, connect, process_incarnation};
use std::path::Path;
use std::time::{Duration, Instant};

/// What became of the helper serving a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retired {
    /// Nothing answers there.
    Absent,
    /// It proved the requirement, was sent `SIGTERM` and is gone.
    Stopped,
    /// It was sent `SIGTERM` and still runs at the deadline.
    StillRunning,
}

/// How often the exit is looked for.
const POLL: Duration = Duration::from_millis(20);

/// Sends `SIGTERM`, a helper's clean stop, to the server of the socket in `dir` when it proves
/// `requirement`, and waits until it is gone or `deadline` passes.
///
/// # Errors
///
/// [`IpcError::PeerRejected`] for a server that does not prove it, which is left alone, and the
/// other errors of [`connect`].
pub fn retire_server(
    dir: &Path,
    requirement: &PeerRequirement,
    deadline: Instant,
) -> Result<Retired, IpcError> {
    let connection = match connect(dir, requirement) {
        Ok(connection) => connection,
        Err(IpcError::Io(err))
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Retired::Absent);
        }
        Err(err) => return Err(err),
    };
    let pid = connection.peer().pid;
    let found = u32::try_from(pid).ok().and_then(process_incarnation);
    // The hash is read through the peer's audit token: it answers only while that very process
    // runs, so `found` is it and no process that reused its id.
    let Some(server) =
        found.filter(|_| matches!(connection.peer_running_code(), RunningCode::Cdhash(_)))
    else {
        return Ok(Retired::Stopped);
    };
    if pid <= 1 || server.pid == std::process::id() {
        return Err(IpcError::Io(std::io::Error::other(
            "the helper's process id is not one to signal",
        )));
    }
    // SAFETY: `kill` sends one signal to one process: `pid` is above 1, not this process, and was
    // just seen running the code that passed `requirement`.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    drop(connection);
    while process_incarnation(server.pid) == Some(server) {
        if Instant::now() >= deadline {
            return Ok(Retired::StillRunning);
        }
        std::thread::sleep(POLL);
    }
    Ok(Retired::Stopped)
}
