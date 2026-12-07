//! `file.read` with `filesystem: true`: the type of the file system that holds one path, read with `fstatfs` on a descriptor
//! of the path itself, opened `O_PATH | O_NOFOLLOW`, so nothing is read and a final link is not followed.
//!
//! With `at`, the path is inside one verified local container ([`At::guest`]): it resolves from the descriptor of its init's
//! root with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`, so no link on the way is followed and the mounts crossed are
//! those of the container, whose types are what the option reports. The init's pid is read again after the read: a pid that
//! changed or ended between the two fails the read. Nothing runs inside the instance.

use std::os::fd::OwnedFd;

use rustix::fs::{Mode, OFlags};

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
/// through, or `absent` when nothing is at the path. With `at`, the instance must be a verified local container, and a link
/// on the way fails.
///
/// # Errors
///
/// `file.read_failed` for an open or `fstatfs` that fails, or with `at` an instance that does not run, whose state does not
/// read, or whose init changed during the read.
pub(crate) fn filesystem(
    system: &impl System,
    at: Option<&At>,
    shown: &str,
) -> Result<Read, Failure> {
    let failed = |detail: String| Failure::new("file.read_failed", format!("{shown}: {detail}"));
    let opened = match at {
        None => rustix::fs::open(
            system.path(shown),
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ),
        Some(at) => {
            let guest = at.guest(system).map_err(failed)?;
            let entry = guest.entry_across_mounts(shown).map_err(failed)?;
            at.still(system, &guest).map_err(failed)?;
            match entry {
                Some(entry) => Ok(entry),
                None => Err(rustix::io::Errno::NOENT),
            }
        }
    };
    let fd: OwnedFd = match opened {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Read::Absent),
        Err(error) => return Err(failed(error.to_string())),
    };
    // A final link is never reported through: it answers its type alone, and no file system.
    if rustix::fs::FileType::from_raw_mode(
        rustix::fs::fstat(&fd)
            .map_err(|error| failed(error.to_string()))?
            .st_mode,
    ) == rustix::fs::FileType::Symlink
    {
        return Ok(Read::Inside {
            kind: "symlink",
            sha256: None,
            uid: None,
            gid: None,
            mode: None,
            content: None,
            size: None,
        });
    }
    let stat = rustix::fs::fstatfs(&fd).map_err(|error| failed(error.to_string()))?;
    // Every magic number is positive: `f_type` is signed on glibc and unsigned on musl.
    let magic = u64::try_from(stat.f_type).unwrap_or_default();
    let filesystem = NAMES
        .iter()
        .find(|(number, _)| *number == magic)
        .map_or_else(|| format!("{magic:#x}"), |(_, name)| (*name).to_owned());
    Ok(Read::Filesystem { filesystem })
}
