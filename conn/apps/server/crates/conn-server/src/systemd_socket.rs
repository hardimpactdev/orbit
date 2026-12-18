//! Systemd socket activation (`LISTEN_PID` / `LISTEN_FDS` / `LISTEN_FDNAMES`) without `unsafe`.
//!
//! When systemd activates `conn-server.service` via `conn-server.socket`, it passes the bound,
//! listening TCP socket on fd 3 (`SD_LISTEN_FDS_START`) without `FD_CLOEXEC`.
//!
//! On Linux we duplicate that fd via `pidfd_getfd` (which atomically sets `FD_CLOEXEC` on the
//! returned [`OwnedFd`](std::os::fd::OwnedFd)), verify it is a listening TCP socket, explicitly
//! enforce `FD_CLOEXEC`, convert it to a non-blocking [`std::net::TcpListener`], and close the
//! original inherited fd(s) so child processes (`sdk-host`, provider CLIs, terminals) never
//! inherit the listening socket.

use std::io;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

/// First file descriptor passed by systemd socket activation (`SD_LISTEN_FDS_START`).
pub const SD_LISTEN_FDS_START: i32 = 3;

/// Guardrail upper bound on `LISTEN_FDS` to avoid unbounded loops on malformed environments.
const MAX_LISTEN_FDS: usize = 1024;

/// Preferred `LISTEN_FDNAMES` entries for the main HTTP/WS listener when multiple fds are passed.
const PREFERRED_FD_NAMES: &[&str] = &["conn-server.socket", "http"];

/// Parsed systemd socket-activation handoff plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListenFdPlan {
    /// File descriptor number to adopt as the HTTP/WS TCP listener.
    pub selected_fd: i32,
    /// Total number of inherited fds starting at [`SD_LISTEN_FDS_START`].
    pub inherited_count: usize,
}

/// Parses `LISTEN_PID`, `LISTEN_FDS`, and optional `LISTEN_FDNAMES` according to `sd_listen_fds(3)`.
///
/// Returns `None` when socket activation is not active for `current_pid` (missing variables,
/// `LISTEN_PID` does not match `current_pid`, or `LISTEN_FDS` is zero/invalid).
#[must_use]
pub fn parse_listen_fds(
    current_pid: u32,
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    listen_fdnames: Option<&str>,
) -> Option<ListenFdPlan> {
    let pid: u32 = listen_pid?.trim().parse().ok()?;
    if pid != current_pid {
        return None;
    }
    let count: usize = listen_fds?.trim().parse().ok()?;
    if count == 0 || count > MAX_LISTEN_FDS {
        return None;
    }
    let selected_offset = listen_fdnames
        .and_then(|names| {
            names
                .split(':')
                .take(count)
                .position(|name| PREFERRED_FD_NAMES.contains(&name.trim()))
        })
        .unwrap_or(0);
    let offset = i32::try_from(selected_offset).ok()?;
    let selected_fd = SD_LISTEN_FDS_START.checked_add(offset)?;
    Some(ListenFdPlan {
        selected_fd,
        inherited_count: count,
    })
}

/// Checks whether systemd passed a socket-activated TCP listener for this process and adopts it.
///
/// - Returns `Ok(None)` when `LISTEN_PID` / `LISTEN_FDS` are absent, belong to another PID, on
///   non-Linux platforms, or if this process has already consumed its inherited fds.
/// - Returns `Ok(Some(listener))` with a non-blocking [`std::net::TcpListener`] whose fd has
///   `FD_CLOEXEC` set, and closes the original inherited fd(s) before returning.
/// - Returns `Err` when `LISTEN_PID` matches and `LISTEN_FDS >= 1`, but adopting or validating
///   the fd failed.
#[cfg(target_os = "linux")]
pub fn take_tcp_listener() -> io::Result<Option<std::net::TcpListener>> {
    static CONSUMED: AtomicBool = AtomicBool::new(false);

    let listen_pid = std::env::var("LISTEN_PID").ok();
    let listen_fds = std::env::var("LISTEN_FDS").ok();
    let listen_fdnames = std::env::var("LISTEN_FDNAMES").ok();
    let Some(plan) = parse_listen_fds(
        std::process::id(),
        listen_pid.as_deref(),
        listen_fds.as_deref(),
        listen_fdnames.as_deref(),
    ) else {
        return Ok(None);
    };
    if CONSUMED.swap(true, Ordering::AcqRel) {
        return Ok(None);
    }
    adopt_tcp_listener(plan).map(Some)
}

#[cfg(not(target_os = "linux"))]
pub fn take_tcp_listener() -> io::Result<Option<std::net::TcpListener>> {
    Ok(None)
}

/// Closes inherited systemd socket-activation fds (`start .. start + count`) on drop,
/// skipping an already-adopted duplicate fd if one was created in the same numeric range.
#[cfg(target_os = "linux")]
struct InheritedFdCloseGuard {
    start: i32,
    count: usize,
    skip_fd: Option<i32>,
}

#[cfg(target_os = "linux")]
impl Drop for InheritedFdCloseGuard {
    fn drop(&mut self) {
        for offset in 0..self.count {
            let Some(fd) = i32::try_from(offset)
                .ok()
                .and_then(|o| self.start.checked_add(o))
            else {
                break;
            };
            if self.skip_fd != Some(fd) {
                let _ = nix::unistd::close(fd);
            }
        }
    }
}

/// Adopts the listening TCP socket described by `plan` and closes all original inherited fd(s)
/// on both success and failure so no child process can inherit a non-`FD_CLOEXEC` socket.
#[cfg(target_os = "linux")]
pub(crate) fn adopt_tcp_listener(plan: ListenFdPlan) -> io::Result<std::net::TcpListener> {
    adopt_tcp_listener_range(SD_LISTEN_FDS_START, plan.selected_fd, plan.inherited_count)
}

#[cfg(target_os = "linux")]
pub(crate) fn adopt_tcp_listener_range(
    start_fd: i32,
    selected_fd: i32,
    inherited_count: usize,
) -> io::Result<std::net::TcpListener> {
    use std::os::fd::AsRawFd;

    let mut close_guard = InheritedFdCloseGuard {
        start: start_fd,
        count: inherited_count,
        skip_fd: None,
    };
    let listener = claim_tcp_listener_from_fd(selected_fd)?;
    close_guard.skip_fd = Some(listener.as_raw_fd());
    drop(close_guard);
    Ok(listener)
}

/// Duplicates `raw_fd` from this process with `FD_CLOEXEC`, validates that it is a listening
/// IPv4 or IPv6 stream socket, and wraps it in a non-blocking [`std::net::TcpListener`].
#[cfg(target_os = "linux")]
pub(crate) fn claim_tcp_listener_from_fd(raw_fd: i32) -> io::Result<std::net::TcpListener> {
    use rustix::{
        io::{FdFlags, fcntl_setfd},
        net::{AddressFamily, SocketType, sockopt},
        process::{PidfdFlags, PidfdGetfdFlags, getpid, pidfd_getfd, pidfd_open},
    };

    let me = pidfd_open(getpid(), PidfdFlags::empty())?;
    let owned = pidfd_getfd(&me, raw_fd, PidfdGetfdFlags::empty())?;
    // `pidfd_getfd` sets `O_CLOEXEC` atomically in the kernel; enforce `FD_CLOEXEC` explicitly
    // too so child processes (`sdk-host`, Claude CLI, shells) can never inherit the listener.
    fcntl_setfd(&owned, FdFlags::CLOEXEC)?;

    let domain = sockopt::socket_domain(&owned)?;
    if !matches!(domain, AddressFamily::INET | AddressFamily::INET6) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("systemd socket fd {raw_fd} is not an IPv4 or IPv6 socket"),
        ));
    }
    let sock_type = sockopt::socket_type(&owned)?;
    if sock_type != SocketType::STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("systemd socket fd {raw_fd} is not a TCP stream socket"),
        ));
    }
    if !sockopt::socket_acceptconn(&owned)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("systemd socket fd {raw_fd} is not in listening state"),
        ));
    }

    let listener = std::net::TcpListener::from(owned);
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Ensures `FD_CLOEXEC` is set on `fd` (test helper & portable check).
#[cfg(all(unix, test))]
pub(crate) fn has_cloexec<Fd: std::os::fd::AsFd>(fd: Fd) -> io::Result<bool> {
    let flags = rustix::io::fcntl_getfd(fd)?;
    Ok(flags.contains(rustix::io::FdFlags::CLOEXEC))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_listen_fds_accepts_matching_pid_and_positive_count() {
        assert_eq!(
            parse_listen_fds(4242, Some("4242"), Some("1"), None),
            Some(ListenFdPlan {
                selected_fd: 3,
                inherited_count: 1,
            }),
            "standard single-socket activation selects fd 3"
        );
        assert_eq!(
            parse_listen_fds(4242, Some(" 4242 "), Some(" 2 "), Some("other:http")),
            Some(ListenFdPlan {
                selected_fd: 4,
                inherited_count: 2,
            }),
            "LISTEN_FDNAMES selects the named http socket when multiple fds are passed"
        );
        assert_eq!(
            parse_listen_fds(
                4242,
                Some("4242"),
                Some("2"),
                Some("metrics:conn-server.socket")
            ),
            Some(ListenFdPlan {
                selected_fd: 4,
                inherited_count: 2,
            }),
            "LISTEN_FDNAMES selects conn-server.socket when present"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("4242"), Some("2"), Some("alpha:beta")),
            Some(ListenFdPlan {
                selected_fd: 3,
                inherited_count: 2,
            }),
            "unrecognized LISTEN_FDNAMES falls back to fd 3"
        );
    }

    #[test]
    fn parse_listen_fds_rejects_missing_mismatched_or_invalid_values() {
        assert_eq!(
            parse_listen_fds(4242, None, Some("1"), None),
            None,
            "missing LISTEN_PID disables socket activation"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("4242"), None, None),
            None,
            "missing LISTEN_FDS disables socket activation"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("9999"), Some("1"), None),
            None,
            "mismatched LISTEN_PID (e.g. inherited by a child process) must be ignored"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("4242"), Some("0"), None),
            None,
            "LISTEN_FDS=0 disables socket activation"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("4242"), Some("99999"), None),
            None,
            "excessive LISTEN_FDS is rejected"
        );
        assert_eq!(
            parse_listen_fds(4242, Some("not-a-pid"), Some("1"), None),
            None,
            "non-numeric LISTEN_PID is rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rust_tcp_listener_and_cloexec_probe_work() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        assert!(
            has_cloexec(&listener).expect("fcntl_getfd"),
            "std TcpListener sets FD_CLOEXEC"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_claim_tcp_listener_from_fd_sets_cloexec_and_accepts_connections() {
        use std::os::fd::AsRawFd;

        let original = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = original.local_addr().expect("local addr");
        // Simulate systemd passing an inherited fd without FD_CLOEXEC.
        rustix::io::fcntl_setfd(&original, rustix::io::FdFlags::empty()).expect("clear cloexec");
        assert!(
            !has_cloexec(&original).expect("check cleared cloexec"),
            "precondition: simulated systemd fd starts without FD_CLOEXEC"
        );

        let adopted =
            claim_tcp_listener_from_fd(original.as_raw_fd()).expect("claim listening tcp fd");
        assert_eq!(
            adopted.local_addr().expect("adopted local addr"),
            addr,
            "adopted listener serves the same bound address"
        );
        assert!(
            has_cloexec(&adopted).expect("check adopted cloexec"),
            "adopted listener must have FD_CLOEXEC set"
        );

        // Verify the adopted listener actually accepts a real TCP connection.
        let client = std::net::TcpStream::connect(addr).expect("connect to activated socket");
        let (_accepted, peer) = adopted.accept().expect("accept on adopted listener");
        assert_eq!(
            peer,
            client.local_addr().expect("client local addr"),
            "accepted connection matches client"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_adopt_failure_rejects_non_tcp_and_closes_inherited_fd() {
        use std::io::Read;
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        // Negative control: while the writer fd stays open, a non-blocking read must not see EOF.
        let (mut control_reader, _control_writer) = UnixStream::pair().expect("control pair");
        control_reader
            .set_nonblocking(true)
            .expect("nonblocking control reader");
        let mut control_buf = [0u8; 1];
        assert_eq!(
            control_reader
                .read(&mut control_buf)
                .expect_err("open peer must yield WouldBlock")
                .kind(),
            io::ErrorKind::WouldBlock
        );

        let (mut reader, writer) = UnixStream::pair().expect("unix stream pair");
        // Use a bounded blocking read rather than a single non-blocking probe: in a shared
        // multi-threaded test binary, a sibling thread between fork() and exec() can briefly hold
        // a CLOEXEC duplicate of `writer` before exec closes it. A real leak still times out.
        reader
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        // Transfer ownership to the simulated inherited fd range so the RAII guard closes it.
        let raw_fd = writer.into_raw_fd();
        let err = adopt_tcp_listener_range(raw_fd, raw_fd, 1)
            .expect_err("AF_UNIX socket must be rejected as non-TCP");
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "non-TCP socket yields InvalidInput"
        );
        // Peer EOF depends on the kernel open-file-description refcount rather than the raw fd
        // integer, making this check immune to concurrent test threads reusing `raw_fd`.
        let mut buf = [0u8; 1];
        assert_eq!(
            reader.read(&mut buf).expect("read peer after close"),
            0,
            "adopt_tcp_listener_range must close inherited raw fd on error (peer sees EOF)"
        );
    }
}
