//! A verified local container, reached through its init's root on this host: what `file.read` `filesystem` and `seal_to`, and
//! `hostname.ensure` with `at` act inside. `dotenv.ensure` with `at` uses the same root for its type check, the read of that
//! inode, the hard link it reads the owner from and its rename. No `incus file` call reads or writes through these walks, so no
//! probe is ever separate from the act: every path walks from one descriptor of the container's root with `openat2`, and the
//! entry itself is opened, read or renamed through the descriptor of its verified parent.
//!
//! [`At::guest`] establishes the container before any action:
//! - `incus query /1.0/instances/<name>` reads `type: container`, and its `location` is this host's own Incus server name
//!   (`/1.0`'s `environment.server_name`), unless that server is not clustered;
//! - its state reads `Running` with an init pid above 1;
//! - `/proc/<pid>`, opened once, names the instance's payload cgroup in its `cgroup` (`lxc.payload.<name>`, or
//!   `lxc.payload.<project>_<name>` outside the `default` project, as the first component of the cgroup v2 path), and its
//!   `mnt` and `uts` namespaces differ from the executor's own;
//! - its `root`, opened through that same `/proc/<pid>` descriptor, is the root every walk starts from.
//!
//! [`At::still`] reads the pid again at the end, and a pid that changed, or a process that ended, fails.

use std::os::fd::{AsFd, AsRawFd as _, OwnedFd};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use serde_json::Value;

use crate::at::At;
use crate::System;

/// How every path inside the container resolves: beneath its root, through no link at all and on the root's own mount.
pub(crate) const WALK: ResolveFlags = ResolveFlags::BENEATH.union(ResolveFlags::NO_SYMLINKS).union(ResolveFlags::NO_XDEV);

/// The most of `/proc/<pid>/cgroup` that is read.
const CGROUP_BOUND: usize = 4096;

/// The time limit of one `incus query`.
const QUERY_SECONDS: u32 = 10;

/// A local container whose init has been verified, with the descriptors of its `/proc` folder and of its root.
pub(crate) struct Guest {
    pub(crate) pid: u32,
    process: OwnedFd,
    root: OwnedFd,
    /// The init's UTS namespace, opened through `process` at the verification and never again by its pid.
    uts: OwnedFd,
}

/// A plain file inside the container, read whole: its bytes, numeric owner and permission bits as this host sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plain {
    pub(crate) bytes: Vec<u8>,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

/// What a bounded read of an entry found.
#[derive(Debug)]
pub(crate) enum Found {
    Absent,
    Plain(Plain),
    /// Anything but a plain file: a link, a folder, a device, a FIFO or a socket, by its name.
    Other(&'static str),
}

/// The name of an entry's type.
pub(crate) fn kind_name(kind: FileType) -> &'static str {
    match kind {
        FileType::RegularFile => "file",
        FileType::Directory => "directory",
        FileType::Symlink => "symlink",
        FileType::Fifo => "fifo",
        FileType::Socket => "socket",
        FileType::CharacterDevice => "char_device",
        FileType::BlockDevice => "block_device",
        FileType::Unknown => "unknown",
    }
}

/// `path` as `openat2(RESOLVE_BENEATH)` takes it: relative to the root, `.` for the root itself.
fn relative(path: &str) -> &str {
    match path.trim_start_matches('/') {
        "" => ".",
        rest => rest,
    }
}

/// The parent folder and the final name of an absolute path; `None` for `/`.
pub(crate) fn split(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once('/').filter(|(_, leaf)| !leaf.is_empty()).map(|(parent, leaf)| (if parent.is_empty() { "/" } else { parent }, leaf))
}

/// A name of its own for a new entry in a folder: `.<leaf>.<executor pid>-<nanoseconds>`. Created exclusively, so a name that
/// is there fails rather than being reused.
pub(crate) fn temporary(leaf: &str) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.subsec_nanos());
    format!(".{leaf}.{}-{nanos}", std::process::id())
}

impl At {
    /// The container, verified as [the module](self) describes, before any action; else why not.
    pub(crate) fn guest(&self, system: &impl System) -> Result<Guest, String> {
        let name = self.name();
        let info: Value = serde_json::from_str(&system.run(QUERY_SECONDS, &self.info())?).map_err(|error| format!("{name}: {error}"))?;
        match info.get("type").and_then(Value::as_str) {
            Some("container") => {}
            other => return Err(format!("{name} is not a container: {}", other.unwrap_or("no type"))),
        }
        let server: Value = serde_json::from_str(&system.run(QUERY_SECONDS, &Self::server())?).map_err(|error| format!("the server: {error}"))?;
        let environment = server.get("environment");
        let clustered = environment.and_then(|environment| environment.get("server_clustered")).and_then(Value::as_bool).ok_or("the server does not say whether it is clustered")?;
        if clustered {
            let own = environment.and_then(|environment| environment.get("server_name")).and_then(Value::as_str).filter(|own| !own.is_empty()).ok_or("the server has no name")?;
            if info.get("location").and_then(Value::as_str) != Some(own) {
                return Err(format!("{name} is not on this server"));
            }
        }
        let pid = self.pid(system)?;
        let process = rustix::fs::open(system.path(&format!("/proc/{pid}")), OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("/proc/{pid}: {error}"))?;
        let cgroup = self.payload();
        if !payload_cgroup(&bounded_read(&process, "cgroup", CGROUP_BOUND)?, &cgroup) {
            return Err(format!("{name}'s init is not in {cgroup}"));
        }
        for kind in ["mnt", "uts"] {
            let theirs = rustix::fs::statat(&process, format!("ns/{kind}"), AtFlags::empty()).map_err(|error| format!("ns/{kind}: {error}"))?;
            let ours = rustix::fs::stat(system.path(&format!("/proc/self/ns/{kind}"))).map_err(|error| format!("ns/{kind}: {error}"))?;
            if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
                return Err(format!("{name} shares the executor's {kind} namespace"));
            }
        }
        let root = rustix::fs::openat(&process, "root", OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("the root: {error}"))?;
        let uts = rustix::fs::openat(&process, "ns/uts", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("ns/uts: {error}"))?;
        foreign_uts(&uts, &system.path("/proc/self/ns/uts")).map_err(|error| format!("{name}: {error}"))?;
        Ok(Guest { pid, process, root, uts })
    }

    /// That the container's init is still the verified one: its pid reads again unchanged, and through the pinned `/proc`
    /// folder the process still answers and is still in the instance's payload cgroup. A process that ended answers nothing
    /// there, even when its pid number now names another one.
    pub(crate) fn still(&self, system: &impl System, guest: &Guest) -> Result<(), String> {
        let changed = || "the instance's init changed during the call".to_owned();
        if self.pid(system)? != guest.pid {
            return Err(changed());
        }
        match bounded_read(&guest.process, "cgroup", CGROUP_BOUND) {
            Ok(cgroup) if payload_cgroup(&cgroup, &self.payload()) => Ok(()),
            _ => Err(changed()),
        }
    }

    /// The init's pid from the instance's state, which must read `Running`.
    fn pid(&self, system: &impl System) -> Result<u32, String> {
        let answer = system.run(QUERY_SECONDS, &self.state())?;
        self.running(&answer)?;
        let state: Value = serde_json::from_str(&answer).map_err(|error| error.to_string())?;
        state.get("pid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1).ok_or_else(|| "the state holds no init pid".to_owned())
    }
}

/// Whether a `/proc/<pid>/cgroup` names `payload` as the first component of its cgroup v2 path.
pub(crate) fn payload_cgroup(text: &[u8], payload: &str) -> bool {
    let text = String::from_utf8_lossy(text);
    text.lines().filter_map(|line| line.strip_prefix("0::/")).any(|path| path.split('/').next() == Some(payload))
}

/// Up to `bound` bytes of `name` in `folder`; more fails.
fn bounded_read(folder: &OwnedFd, name: &str, bound: usize) -> Result<Vec<u8>, String> {
    let file = rustix::fs::openat(folder, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(|error| format!("{name}: {error}"))?;
    read_up_to(&file, bound).map_err(|error| format!("{name}: {error}"))?.ok_or_else(|| format!("{name} is larger than {bound} bytes"))
}

/// Every byte of `file`, or `None` past `bound`: at most `bound` and one bytes are read.
fn read_up_to(file: &OwnedFd, bound: usize) -> Result<Option<Vec<u8>>, Errno> {
    let mut bytes = vec![0; bound + 1];
    let mut at = 0;
    loop {
        let read = rustix::io::read(file, &mut bytes[at..])?;
        if read == 0 {
            bytes.truncate(at);
            return Ok(Some(bytes));
        }
        at += read;
        if at > bound {
            return Ok(None);
        }
    }
}

/// `Ok` unless the UTS namespace `namespace` is the executor's own, the one at `own` (`/proc/self/ns/uts`): the same device
/// and inode, or either that cannot be read.
pub(crate) fn foreign_uts(namespace: &impl AsFd, own: &std::path::Path) -> Result<(), String> {
    let theirs = rustix::fs::fstat(namespace).map_err(|error| format!("ns/uts: {error}"))?;
    let ours = rustix::fs::stat(own).map_err(|error| format!("{}: {error}", own.display()))?;
    if (theirs.st_dev, theirs.st_ino) == (ours.st_dev, ours.st_ino) {
        return Err("the UTS namespace is the executor's own".to_owned());
    }
    Ok(())
}

impl Guest {
    /// The init's UTS namespace, pinned at the verification ([`At::guest`]).
    pub(crate) fn uts(&self) -> std::os::fd::BorrowedFd<'_> {
        self.uts.as_fd()
    }

    /// The folder at `path`, opened for reading from the root with [`WALK`]: no link anywhere on the way, the folder itself
    /// included, and no mount crossed. `None` when a component is missing.
    pub(crate) fn folder(&self, path: &str) -> Result<Option<OwnedFd>, String> {
        match rustix::fs::openat2(&self.root, relative(path), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
            Ok(folder) => Ok(Some(folder)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP) => Err(format!("{path}: a link is on the way")),
            Err(Errno::XDEV) => Err(format!("{path}: another mount is on the way")),
            Err(error) => Err(format!("{path}: {error}")),
        }
    }

    /// The entry at `path` itself, opened `O_PATH | O_NOFOLLOW` from the root with `openat2(RESOLVE_BENEATH |
    /// RESOLVE_NO_SYMLINKS)`: no link on the way, a final link opened as itself, and mounts crossed, so the file system that
    /// holds the entry is the one it is on. `None` when it is missing.
    pub(crate) fn entry_across_mounts(&self, path: &str) -> Result<Option<OwnedFd>, String> {
        match rustix::fs::openat2(&self.root, relative(path), OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS) {
            Ok(entry) => Ok(Some(entry)),
            Err(Errno::NOENT) => Ok(None),
            Err(Errno::LOOP) => Err(format!("{path}: a link is on the way")),
            Err(error) => Err(format!("{path}: {error}")),
        }
    }
}

/// A regular file opened from the inode [`open_regular`] checked. The descriptor stays open on that inode, so a later read
/// through it is the file the type check covered, even when the name has since been replaced.
#[derive(Debug)]
pub(crate) struct Opened {
    /// The inode, opened for reading and not for a path lookup.
    pub(crate) file: OwnedFd,
    /// Every byte of the file, fewer than the bound.
    pub(crate) bytes: Vec<u8>,
    /// `st_dev` of the inode.
    pub(crate) dev: u64,
    /// `st_ino` of the inode.
    pub(crate) ino: u64,
    /// The uid this host sees.
    pub(crate) uid: u32,
    /// The gid this host sees.
    pub(crate) gid: u32,
    /// The permission bits.
    pub(crate) mode: u32,
}

/// The regular file `leaf` in `folder`, of fewer than `bound` bytes, opened and read. `Ok(None)` when the name is absent.
/// The entry opens `O_PATH | O_NOFOLLOW` with [`WALK`], as [`read_plain`] does, so a link is never followed and an entry on
/// another mount fails. `fstat` decides: a folder, link, device, FIFO or socket fails before anything is opened for reading,
/// and so does a regular file of `bound` bytes or more. Only then is that same inode opened through `/proc/self/fd/<n>`,
/// checked again, and read. The returned descriptor is that read, and it is left open.
///
/// # Errors
///
/// The entry cannot be opened, it is not a regular file, it is at least `bound` bytes, or it changes during the read.
pub(crate) fn open_regular(folder: &OwnedFd, leaf: &str, bound: u64) -> Result<Option<Opened>, String> {
    let entry = match rustix::fs::openat2(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::XDEV) => return Err(format!("{leaf}: another mount is there")),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        return Err(format!("{leaf} is a {}, not a plain file", kind_name(kind)));
    }
    // A size that does not fit `st_size` is larger than any file this host can name.
    if i64::try_from(bound).is_ok_and(|limit| stat.st_size >= limit) {
        return Err(format!("{leaf} is larger than the read bound"));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once.
    let file = rustix::fs::open(
        format!("/proc/self/fd/{}", entry.as_raw_fd()),
        OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) || FileType::from_raw_mode(again.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} changed during the read"));
    }
    let limit = usize::try_from(bound.saturating_sub(1)).unwrap_or(usize::MAX);
    let bytes = read_up_to(&file, limit).map_err(|error| format!("{leaf}: {error}"))?.ok_or_else(|| format!("{leaf} is larger than the read bound"))?;
    Ok(Some(Opened { file, bytes, dev: again.st_dev, ino: again.st_ino, uid: again.st_uid, gid: again.st_gid, mode: again.st_mode & 0o7777 }))
}

/// The plain file `leaf` in `folder`, read whole up to `bound` bytes. The entry opens `O_PATH | O_NOFOLLOW` with [`WALK`], as
/// the parent's walk does, so nothing is read, a link is never followed and an entry on another mount, a file bind-mounted
/// at the leaf included, fails; only when `fstat` reports a regular file is that same inode opened for reading, through
/// the executor's own `/proc/self/fd/<n>`, and checked again. A device, FIFO, socket, folder or link is never opened for
/// reading. A file larger than `bound` fails.
pub(crate) fn read_plain(folder: &OwnedFd, leaf: &str, bound: usize) -> Result<Found, String> {
    let entry = match rustix::fs::openat2(folder, leaf, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty(), WALK) {
        Ok(entry) => entry,
        Err(Errno::NOENT) => return Ok(Found::Absent),
        Err(Errno::XDEV) => return Err(format!("{leaf}: another mount is there")),
        Err(error) => return Err(format!("{leaf}: {error}")),
    };
    let stat = rustix::fs::fstat(&entry).map_err(|error| format!("{leaf}: {error}"))?;
    let kind = FileType::from_raw_mode(stat.st_mode);
    if kind != FileType::RegularFile {
        return Ok(Found::Other(kind_name(kind)));
    }
    // The descriptor's own magic link names exactly the inode just looked at, so it is followed, once.
    let file = rustix::fs::open(format!("/proc/self/fd/{}", entry.as_raw_fd()), OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())
        .map_err(|error| format!("{leaf}: {error}"))?;
    let again = rustix::fs::fstat(&file).map_err(|error| format!("{leaf}: {error}"))?;
    if (again.st_dev, again.st_ino) != (stat.st_dev, stat.st_ino) || FileType::from_raw_mode(again.st_mode) != FileType::RegularFile {
        return Err(format!("{leaf} changed during the read"));
    }
    let bytes = read_up_to(&file, bound).map_err(|error| format!("{leaf}: {error}"))?.ok_or_else(|| format!("{leaf} is larger than the read bound"))?;
    Ok(Found::Plain(Plain { bytes, uid: again.st_uid, gid: again.st_gid, mode: again.st_mode & 0o7777 }))
}

/// Writes `bytes` to a new entry `temporary` in `folder` (`O_CREAT | O_EXCL | O_NOFOLLOW`, so a name that is there, a link or
/// another hard link included, fails), sets its owner and mode on the descriptor, and syncs it.
pub(crate) fn stage(folder: &OwnedFd, temporary: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) -> Result<(), String> {
    let failed = |error: Errno| format!("{temporary}: {error}");
    let file = rustix::fs::openat(folder, temporary, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600)).map_err(failed)?;
    let written = (|| {
        let mut at = 0;
        while at < bytes.len() {
            at += rustix::io::write(&file, &bytes[at..])?;
        }
        rustix::fs::fchown(&file, Some(rustix::fs::Uid::from_raw(uid)), Some(rustix::fs::Gid::from_raw(gid)))?;
        rustix::fs::fchmod(&file, Mode::from_raw_mode(mode))?;
        rustix::fs::fsync(&file)
    })();
    if let Err(error) = written {
        let _ = rustix::fs::unlinkat(folder, temporary, AtFlags::empty());
        return Err(failed(error));
    }
    Ok(())
}

/// Syncs a folder's entries, so a rename in it survives a crash.
pub(crate) fn sync(folder: &impl AsFd) -> Result<(), String> {
    rustix::fs::fsync(folder).map_err(|error| format!("sync: {error}"))
}
