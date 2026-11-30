//! `file.read` with `filesystem: true`: the type of the file system that holds one path, read with `fstatfs` on a descriptor
//! of the path itself, opened `O_PATH | O_NOFOLLOW`, so nothing is read and a final link is not followed.
//!
//! With `at`, the path is inside one running Incus instance: it resolves under `/proc/<init pid>/root` with
//! `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`, so every link stays inside the instance's root and its mounts are those
//! of the instance. The pid is the instance's init from the Incus API's `/1.0/instances/<name>/state`, read again after the
//! read: a pid that changed or ended between the two fails the read. The instance must be a container whose init has a mount
//! namespace of its own ([`At::container_pid`]). Nothing runs inside the instance.

use std::os::fd::OwnedFd;

use rustix::fs::{Mode, OFlags, ResolveFlags};

use crate::at::At;
use crate::read::Read;
use crate::{Failure, System};

/// The names of the file system types an order is likely to ask about, by their `statfs(2)` magic number.
const NAMES: &[(u64, &str)] = &[
    (0x0102_1994, "tmpfs"),
    (0xEF53, "ext4"),
    (0x9123_683E, "btrfs"),
    (0x5846_5342, "xfs"),
    (0x2FC1_2FC1, "zfs"),
    (0x794C_7630, "overlayfs"),
    (0x6573_5546, "fuse"),
    (0x9FA0, "proc"),
    (0x6265_6572, "sysfs"),
    (0x6367_7270, "cgroup2"),
    (0x1373, "devtmpfs"),
    (0x8584_58F6, "ramfs"),
];

/// `{"state": "present", "filesystem"}`, `{"state": "present", "type": "symlink"}` for a final link, which is never reported
/// through, or `absent` when nothing is at the path. With `at`, the instance must be a local container whose init does not
/// share the executor's mount namespace.
///
/// # Errors
///
/// `file.read_failed` for an open or `fstatfs` that fails, or with `at` an instance that does not run, whose state does not
/// read, or whose init changed during the read.
pub(crate) fn filesystem(system: &impl System, at: Option<&At>, shown: &str) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let opened = match at {
        None => rustix::fs::open(system.path(shown), OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()),
        Some(at) => {
            let pid = at.container_pid(system, &["mnt"]).map_err(failed)?;
            let root = rustix::fs::open(system.path(&format!("/proc/{pid}/root")), OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
                .map_err(|error| failed(format!("the instance's root: {error}")))?;
            let opened = rustix::fs::openat2(&root, shown, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS);
            if at.container_pid(system, &["mnt"]).map_err(failed)? != pid {
                return Err(failed("the instance's init changed during the read".to_owned()));
            }
            opened
        }
    };
    let fd: OwnedFd = match opened {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Read::Absent),
        Err(error) => return Err(failed(error.to_string())),
    };
    // A final link is never reported through: it answers its type alone, and no file system.
    if rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&fd).map_err(|error| failed(error.to_string()))?.st_mode) == rustix::fs::FileType::Symlink {
        return Ok(Read::Inside { kind: "symlink", sha256: None, uid: None, gid: None, mode: None, content: None, size: None });
    }
    let stat = rustix::fs::fstatfs(&fd).map_err(|error| failed(error.to_string()))?;
    // Every magic number is positive: `f_type` is signed on glibc and unsigned on musl.
    let magic = u64::try_from(stat.f_type).unwrap_or_default();
    let filesystem = NAMES.iter().find(|(number, _)| *number == magic).map_or_else(|| format!("{magic:#x}"), |(_, name)| (*name).to_owned());
    Ok(Read::Filesystem { filesystem })
}
