//! Process hygiene for the persistent CEF host, as safe calls (`conn-cef-host` holds no
//! `unsafe`).
//!
//! - **`SIGTERM`.** [`install_sigterm_flag`] replaces the default action (and any handler
//!   Chromium installed before it) with one that only sets a flag, which the host's loop polls
//!   through [`sigterm_received`] and answers with the same clean shutdown as `ShutdownHost`.
//! - **`SIGPIPE`.** [`ignore_sigpipe`]: a write to a closed pipe or socket fails with `EPIPE`
//!   instead of ending the process.
//! - **Pipe detach.** Commander reads the host's `stdout` up to `READY` and keeps a tail of its
//!   `stderr`, then may close both or exit. [`detach_stdio_pipes`], called right after `READY` is
//!   flushed, points a `stdout` or `stderr` that is a pipe at `/dev/null`, so a later log line
//!   never fails (Rust's `eprintln!` panics on a failed write). Until then errors stream to the
//!   launcher as before; a terminal or file is left alone.
//! - **Exit status.** [`EXIT_ALREADY_RUNNING`] (75) means another host holds the socket
//!   directory; every other failure before `READY` is 2.

use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};

/// The host's exit status when another host already holds its socket directory's lock
/// (`EX_TEMPFAIL`): it stopped before Chromium started, and its launcher should attach to the
/// host that holds the lock instead of failing.
pub const EXIT_ALREADY_RUNNING: u8 = 75;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by the `SIGTERM` handler.
static SIGTERM: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigterm(_signal: libc::c_int) {
    // Async-signal-safe: a lock-free atomic store and nothing else.
    SIGTERM.store(true, Ordering::Release);
}

/// Makes `SIGTERM` set the flag [`sigterm_received`] reports instead of ending the process.
/// Install it after Chromium has started, so its own handler does not replace this one.
///
/// # Errors
///
/// The error from `sigaction`.
pub fn install_sigterm_flag() -> io::Result<()> {
    // SAFETY: `sigaction` is plain data; all-zero is a valid empty action, filled in below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_sigterm as extern "C" fn(libc::c_int) as libc::sighandler_t;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: `action.sa_mask` is a valid `sigset_t` to initialize.
    unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    // SAFETY: `action` is a fully initialized `sigaction` whose handler only stores to an
    // atomic; a null old action is allowed.
    let rc = unsafe { libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether `SIGTERM` arrived since [`install_sigterm_flag`].
#[must_use]
pub fn sigterm_received() -> bool {
    SIGTERM.load(Ordering::Acquire)
}

/// Ignores `SIGPIPE` for the whole process (Rust's runtime already does; this makes it explicit
/// whatever ran before).
///
/// # Errors
///
/// The error from `signal`.
pub fn ignore_sigpipe() -> io::Result<()> {
    // SAFETY: setting `SIGPIPE` to `SIG_IGN` installs no handler code.
    let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    if previous == libc::SIG_ERR {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Whether `fd` is open and is a pipe (`S_IFIFO`).
fn is_pipe(fd: libc::c_int) -> bool {
    // SAFETY: `stat` is plain data; all-zero is a valid buffer for `fstat` to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `stat` is writable; `fstat` on a closed descriptor fails without side effects.
    let rc = unsafe { libc::fstat(fd, &raw mut stat) };
    rc == 0 && (stat.st_mode & libc::S_IFMT) == libc::S_IFIFO
}

/// Points `stdout` and `stderr` at `/dev/null` where they are pipes, and returns how many it
/// moved. Flush `stdout` first: what is still buffered goes to `/dev/null` too.
///
/// # Errors
///
/// The error from opening `/dev/null` or `dup2`.
pub fn detach_stdio_pipes() -> io::Result<usize> {
    let pipes: Vec<libc::c_int> = [libc::STDOUT_FILENO, libc::STDERR_FILENO]
        .into_iter()
        .filter(|fd| is_pipe(*fd))
        .collect();
    if pipes.is_empty() {
        return Ok(0);
    }
    let null: OwnedFd = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")?
        .into();
    for fd in &pipes {
        loop {
            // SAFETY: both descriptors are open; `dup2` atomically replaces `fd` with a copy of
            // `/dev/null`, closing this process's end of the pipe. Nothing else owns `fd` as an
            // `OwnedFd`: the standard streams are borrowed by `std`, never closed.
            let rc = unsafe { libc::dup2(null.as_raw_fd(), *fd) };
            if rc >= 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    Ok(pipes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigterm_sets_the_flag_and_the_process_lives_on() {
        install_sigterm_flag().expect("install");
        ignore_sigpipe().expect("ignore");
        assert!(!sigterm_received(), "nothing yet");
        // SAFETY: `raise` delivers the signal to this thread; the handler only sets a flag.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(
            sigterm_received(),
            "the flag is set and this test still runs"
        );
    }

    #[test]
    fn only_pipes_count_as_pipes() {
        let (read, write) = std::io::pipe().expect("pipe");
        assert!(is_pipe(write.as_raw_fd()) && is_pipe(read.as_raw_fd()));
        let file = tempfile::tempfile().expect("file");
        assert!(!is_pipe(file.as_raw_fd()), "a regular file");
        assert!(!is_pipe(-1), "no descriptor");
    }
}
