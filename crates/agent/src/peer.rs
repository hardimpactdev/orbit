//! Who is on the other end of a node-local Unix socket that Instance containers reach: the kernel names the peer's
//! cgroup, so a container cannot claim to be another.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::Path;

use tokio::net::UnixStream;

/// The peer's cgroup membership, as `/proc/<pid>/cgroup` holds it relative to the agent's cgroup namespace. `None`
/// when the peer is gone, or when its PID now names another process.
pub fn cgroup(stream: &UnixStream) -> Option<String> {
    inspect(stream, |_, proc| {
        std::fs::read_to_string(proc.join("cgroup")).ok()
    })
}

/// Read the peer's procfs data together with its socket UID, checking its identity after the reads.
pub fn inspect<T>(stream: &UnixStream, read: impl FnOnce(u32, &Path) -> Option<T>) -> Option<T> {
    let pidfd = pidfd(stream).ok()?;
    let cred = stream.peer_cred().ok()?;
    let pid = cred.pid()?;
    let data = read(cred.uid(), Path::new(&format!("/proc/{pid}")))?;
    // Check the numeric PID still denotes the peer after reading procfs. A reaped peer's fdinfo
    // reports -1, even if Linux has already reused its PID for a process in a different Instance.
    let fdinfo =
        std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    let peer = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("Pid:"))?
        .trim()
        .parse::<i32>()
        .ok()?;
    (pid == peer).then_some(data)
}

/// The top-level cgroup of a membership (`lxc.payload.<project>_<container>` for an Instance container's process).
pub fn top_level(membership: &str) -> Option<&str> {
    membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))?
        .split('/')
        .next()
}

fn pidfd(stream: &UnixStream) -> io::Result<OwnedFd> {
    let mut fd = -1;
    let mut size = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: stream owns a connected Unix fd. Both output pointers are writable and size
    // is the size of fd, where the kernel writes a new fd on success.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&raw mut fd).cast(),
            &raw mut size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful SO_PEERPIDFD call returned a fresh descriptor owned by this process.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_kernel_identifies_the_actual_peer() {
        let (server, _peer) = UnixStream::pair().unwrap();
        let pid = server.peer_cred().unwrap().pid().unwrap();
        assert_eq!(u32::try_from(pid).unwrap(), std::process::id());
        let fd = pidfd(&server).unwrap();
        let info =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).unwrap();
        assert!(info.lines().any(|line| {
            line.strip_prefix("Pid:")
                .is_some_and(|pid| pid.trim() == std::process::id().to_string())
        }));
        assert_eq!(
            cgroup(&server),
            std::fs::read_to_string("/proc/self/cgroup").ok()
        );
    }

    #[test]
    fn the_top_level_cgroup_is_the_first_segment_of_the_unified_line() {
        assert_eq!(
            top_level("0::/lxc.payload.orbit-instances_instance-42/system.slice/x.service\n"),
            Some("lxc.payload.orbit-instances_instance-42")
        );
        assert_eq!(top_level("1:name=systemd:/x\n"), None);
    }
}
