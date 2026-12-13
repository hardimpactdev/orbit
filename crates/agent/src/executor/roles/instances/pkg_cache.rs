//! The shared package cache inside a running container, prepared in the container's own namespaces.
//!
//! The agent opens a pidfd for the container's init and runs itself again as [`MODE`] with that pidfd as
//! descriptor 3. The helper enters the container's user and mount namespaces as the container's root and works on
//! [`PKG_CACHE_MOUNT`] with plain file calls. No path it opens follows a symbolic link, and every file it opens is
//! opened without blocking and used only if it is a regular file, so a FIFO or device the guest put in its place
//! cannot stall the caller or the prune.
//!
//! The detached prune is forked in the container's PID namespace, so the kernel kills it when the container stops,
//! as one started inside it would be. It stays in the agent's cgroup, not the container's: the container's limits and
//! freezing do not apply to it, and stopping the agent's unit ends it too. Either end leaves the stamp renewed and
//! releases the lock with the process.
//!
//! The first pass, and any pass that finds a cache folder missing, sets `agent:www-data`, mode `2770` and the
//! inherited ACLs on the cache and its tool folders, then writes [`MARKER`]. When [`STAMP`] is older than
//! [`PKG_CACHE_TRIM_INTERVAL_MINS`], the helper takes [`LOCK`] without waiting and hands it to a detached child. The
//! child checks the stamp again, renews it, then removes Composer archives older than [`PKG_CACHE_MAX_AGE_DAYS`]
//! days and the folders this leaves empty under `composer/files`, staying on that folder's filesystem. Extracted
//! npm, Bun and pnpm trees are never touched; the volume's quota bounds them.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orbit_command::BoundedCommand;
use orbit_incus::Local;
use rustix::fs::{
    self as rfs, AtFlags, FileType, FlockOperation, Gid, Mode, OFlags, ResolveFlags, Stat, Uid,
    XattrFlags,
};
use rustix::io::Errno;

use super::{
    PKG_CACHE_MAX_AGE_DAYS, PKG_CACHE_MOUNT, PKG_CACHE_SUBDIRS, PKG_CACHE_TRIM_INTERVAL_MINS,
};

/// The agent's first argument that runs the helper.
pub(crate) const MODE: &str = "pkg-cache-prepare";

/// The helper's descriptor holding the container init's pidfd.
const PIDFD: RawFd = 3;

/// How long the helper may take before the agent stops it. The detached prune is not bounded by it.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Written last by a complete first pass; its absence, or a missing tool folder, repeats that pass.
const MARKER: &str = ".initialized-v1";

/// Renewed before each prune; a prune runs only when it is older than the interval.
const STAMP: &str = ".last-prune";

/// Held for the whole prune, taken without waiting.
const LOCK: &str = ".prune.lock";

/// The Composer archive names a prune may remove.
const ARCHIVES: [&str; 4] = [".zip", ".tar.gz", ".tgz", ".tar"];

/// Folder depth a prune descends below `composer/files` (Composer writes two levels).
const MAX_DEPTH: usize = 64;

/// Mode of the cache and its tool folders: `agent:www-data` read-write, setgid, nothing for others.
const FOLDER_MODE: u32 = 0o2770;

/// Mode of the marker and the stamp.
const FILE_MODE: u32 = 0o660;

/// The guest ids that own the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    uid: u32,
    gid: u32,
}

/// Prepares the shared package cache in the running container `project`/`name` and starts its throttled prune.
///
/// # Errors
///
/// A container that does not run, a helper that cannot start, and a helper that fails or passes [`TIMEOUT`].
pub(crate) fn prepare(project: &str, name: &str) -> Result<(), String> {
    prepare_with_helper(project, name, Path::new("/proc/self/exe"))
}

/// [`prepare`] with `helper` as the agent binary that runs [`MODE`]: the agent itself, or a candidate build in tests.
fn prepare_with_helper(project: &str, name: &str, helper: &Path) -> Result<(), String> {
    let local = Local::default();
    let running = |local: &Local| {
        super::container_pid(local, project, name)?
            .ok_or_else(|| "the container does not run".to_owned())
    };
    let pid = running(&local)?;
    let pidfd = pidfd_open(pid).map_err(|e| format!("open the container's init: {e}"))?;
    // The pidfd pins the process; a second read proves it is still this container's init.
    if running(&local)? != pid {
        return Err("the container restarted".into());
    }
    let raw = pidfd.as_raw_fd();
    let mut command = Command::new(helper);
    command.arg(MODE).env_clear();
    // SAFETY: between fork and exec the hook only calls the async-signal-safe `fcntl` or `dup2`, on `raw`, which the
    // parent keeps open until `run` has spawned the child.
    unsafe {
        command.pre_exec(move || {
            let done = if raw == PIDFD {
                libc::fcntl(raw, libc::F_SETFD, 0)
            } else {
                libc::dup2(raw, PIDFD)
            };
            if done == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut bounded = BoundedCommand::from_std(command, TIMEOUT);
    bounded.output_limit(4096);
    let output = bounded
        .run()
        .map_err(|e| format!("package cache helper: {e}"))?;
    drop(pidfd);
    if output.success() {
        return Ok(());
    }
    Err(format!(
        "package cache helper exited with {:?}: {}",
        output.code(),
        output.stderr_lossy().trim()
    ))
}

fn pidfd_open(pid: u64) -> io::Result<OwnedFd> {
    let pid =
        libc::pid_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `pidfd_open` takes a pid and flags and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = RawFd::try_from(fd).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    // SAFETY: the kernel just returned `fd` as a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The helper's entry point: its failure goes to standard error as one line for the agent's warning.
pub(crate) fn run() -> ExitCode {
    match helper() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn helper() -> io::Result<()> {
    // SAFETY: the agent passes the container init's pidfd as descriptor 3, and nothing else in this process owns it.
    let pidfd = unsafe { OwnedFd::from_raw_fd(PIDFD) };
    let pid = pidfd_pid(PIDFD)?;
    // The detached child's standard streams: the node's `/dev/null`, opened before the guest's mounts replace it.
    let null = rfs::open("/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())?;
    enter(&pidfd, pid)?;
    drop(pidfd);
    let Some(cache) = open_cache(PKG_CACHE_MOUNT)? else {
        return Ok(());
    };
    initialize(&cache, &PKG_CACHE_SUBDIRS, guest_owner)?;
    let interval = Duration::from_secs(u64::from(PKG_CACHE_TRIM_INTERVAL_MINS) * 60);
    if !prune_due(&cache, SystemTime::now(), interval) {
        return Ok(());
    }
    let Some(lock) = try_lock(&cache)? else {
        return Ok(());
    };
    detach(&null, || {
        let _lock = lock;
        prune_locked(
            &cache,
            guest_owner().ok(),
            SystemTime::now(),
            interval,
            PKG_CACHE_MAX_AGE_DAYS,
        );
    })
}

/// The pid a pidfd refers to, from its `fdinfo`.
fn pidfd_pid(fd: RawFd) -> io::Result<u32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|pid| pid.trim().parse().ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(|| io::Error::other("the container's init has exited"))
}

/// Enters the container's user namespace (unless it shares this one), mount namespace and, for the children forked
/// later, PID namespace, as the container's root.
fn enter(pidfd: &OwnedFd, pid: u32) -> io::Result<()> {
    let own = std::fs::metadata("/proc/self/ns/user")?;
    let target = std::fs::metadata(format!("/proc/{pid}/ns/user"))?;
    let mut flags = libc::CLONE_NEWNS | libc::CLONE_NEWPID;
    if (own.dev(), own.ino()) != (target.dev(), target.ino()) {
        flags |= libc::CLONE_NEWUSER;
    }
    // SAFETY: `pidfd` is a live pidfd, and the helper runs no other thread, as joining a user namespace requires.
    if unsafe { libc::setns(pidfd.as_raw_fd(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: plain credential calls without pointers, apart from the empty group list; the process is single-threaded,
    // so they change every credential the helper has.
    let failed = unsafe {
        libc::setgroups(0, std::ptr::null()) != 0
            || libc::setresgid(0, 0, 0) != 0
            || libc::setresuid(0, 0, 0) != 0
    };
    if failed {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Runs `prune` in a child of its own session with `null` as its standard streams, and returns without waiting. The
/// child is in the container's PID namespace, so the kernel kills it when the container's init exits.
fn detach(null: &OwnedFd, prune: impl FnOnce()) -> io::Result<()> {
    // SAFETY: the helper is single-threaded, so the child may run any code before it exits.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            for stream in 0..=2 {
                // SAFETY: `dup2` onto a standard stream number; `null` stays open for the call.
                unsafe { libc::dup2(null.as_raw_fd(), stream) };
            }
            // SAFETY: a forked child that is not a process group leader may start its own session.
            unsafe { libc::setsid() };
            prune();
            // SAFETY: ends the child without running the parent's exit handlers.
            unsafe { libc::_exit(0) }
        }
        _ => Ok(()),
    }
}

/// The guest's `agent` user and `www-data` group, read from its `/etc/passwd` and `/etc/group` rather than through
/// NSS, which would load the guest's libraries into the helper.
fn guest_owner() -> io::Result<Owner> {
    let passwd = read_regular("/etc/passwd")?;
    let group = read_regular("/etc/group")?;
    let id = |table: &str, name: &str| {
        table
            .lines()
            .map(|line| line.split(':').collect::<Vec<_>>())
            .find(|fields| fields.first() == Some(&name))
            .and_then(|fields| fields.get(2)?.parse().ok())
            .ok_or_else(|| io::Error::other(format!("no {name} in the container")))
    };
    Ok(Owner {
        uid: id(&passwd, "agent")?,
        gid: id(&group, "www-data")?,
    })
}

/// Largest account table [`guest_owner`] reads.
const ACCOUNTS_LIMIT: u64 = 4 << 20;

/// The text of the regular file `path`, opened without blocking or following a final link.
fn read_regular(path: &str) -> io::Result<String> {
    use std::io::Read;
    let file = open_regular_at(rfs::CWD, path, OFlags::RDONLY)?;
    let mut text = String::new();
    std::fs::File::from(file)
        .take(ACCOUNTS_LIMIT)
        .read_to_string(&mut text)?;
    Ok(text)
}

/// Opens `name` with `flags`, never through a final link and never blocking on a FIFO or device, and refuses anything
/// but a regular file.
fn open_regular_at(dir: impl AsFd, name: &str, flags: OFlags) -> io::Result<OwnedFd> {
    let file = rfs::openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o666),
    )
    .map_err(|e| io::Error::new(io::Error::from(e).kind(), format!("open {name}: {e}")))?;
    if FileType::from_raw_mode(rfs::fstat(&file)?.st_mode) != FileType::RegularFile {
        return Err(io::Error::other(format!("{name} is not a regular file")));
    }
    Ok(file)
}

fn missing(error: Errno) -> bool {
    error == Errno::NOENT || error == Errno::NOTDIR
}

/// The cache folder, or `None` where it is not mounted. A link anywhere on the path is refused.
fn open_cache(path: &str) -> io::Result<Option<OwnedFd>> {
    match rfs::openat2(
        rfs::CWD,
        path,
        // `NO_SYMLINKS` refuses a final link with `ELOOP`; `NOFOLLOW` would report it as `ENOTDIR`, as if missing.
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(error) if missing(error) => Ok(None),
        Err(error) => Err(io::Error::new(
            io::Error::from(error).kind(),
            format!("open {path}: {error}"),
        )),
    }
}

fn kind_at(dir: impl AsFd, name: &str) -> Option<FileType> {
    rfs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .map(|stat| FileType::from_raw_mode(stat.st_mode))
}

fn open_dir_at(dir: impl AsFd, name: impl rustix::path::Arg) -> rustix::io::Result<OwnedFd> {
    rfs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Creates or truncates the regular file `name`, never through a link, and gives it to `owner`.
fn touch_at(dir: impl AsFd, name: &str, owner: Option<Owner>) -> io::Result<()> {
    let file = open_regular_at(dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC)?;
    if let Some(owner) = owner {
        let _ = rfs::fchown(&file, Some(owner.uid()), Some(owner.gid()));
        let _ = rfs::fchmod(&file, Mode::from_raw_mode(FILE_MODE));
    }
    Ok(())
}

impl Owner {
    fn uid(self) -> Uid {
        Uid::from_raw(self.uid)
    }

    fn gid(self) -> Gid {
        Gid::from_raw(self.gid)
    }
}

/// Owns, modes and grants `dir`. Only the ACLs are best effort.
fn own(dir: &OwnedFd, owner: Owner) -> io::Result<()> {
    rfs::fchown(dir, Some(owner.uid()), Some(owner.gid()))?;
    rfs::fchmod(dir, Mode::from_raw_mode(FOLDER_MODE))?;
    let _ = grant(dir, owner);
    Ok(())
}

/// Runs the first pass when the marker or a tool folder is missing. `owner` is read only then.
fn initialize(
    cache: &OwnedFd,
    subdirs: &[&str],
    owner: impl FnOnce() -> io::Result<Owner>,
) -> io::Result<()> {
    let ready = kind_at(cache, MARKER) == Some(FileType::RegularFile)
        && subdirs
            .iter()
            .all(|sub| kind_at(cache, sub) == Some(FileType::Directory));
    if ready {
        return Ok(());
    }
    let owner = owner()?;
    own(cache, owner).map_err(|e| io::Error::new(e.kind(), format!("own the cache: {e}")))?;
    for sub in subdirs {
        let context = |e: Errno| io::Error::new(io::Error::from(e).kind(), format!("{sub}: {e}"));
        match rfs::mkdirat(cache, *sub, Mode::from_raw_mode(FOLDER_MODE)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(context(error)),
        }
        let dir = open_dir_at(cache, *sub).map_err(context)?;
        own(&dir, owner)?;
    }
    let _ = touch_at(cache, MARKER, Some(owner));
    Ok(())
}

/// Whether the stamp is missing, not a regular file, or older than `interval`.
fn prune_due(cache: &OwnedFd, now: SystemTime, interval: Duration) -> bool {
    let Ok(stat) = rfs::statat(cache, STAMP, AtFlags::SYMLINK_NOFOLLOW) else {
        return true;
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return true;
    }
    age(&stat, now).is_some_and(|age| age > interval)
}

/// How long ago `stat` was modified; `None` for a time in the future.
fn age(stat: &Stat, now: SystemTime) -> Option<Duration> {
    let modified = u64::try_from(stat.st_mtime).ok()?;
    now.duration_since(UNIX_EPOCH)
        .ok()?
        .checked_sub(Duration::from_secs(modified))
}

/// The prune lock, or `None` while another prune holds it.
fn try_lock(cache: &OwnedFd) -> io::Result<Option<OwnedFd>> {
    let lock = open_regular_at(cache, LOCK, OFlags::RDONLY | OFlags::CREATE)?;
    match rfs::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(lock)),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// With the lock held: checks the stamp again, renews it, then prunes `composer/files`. Every failure is ignored.
fn prune_locked(
    cache: &OwnedFd,
    owner: Option<Owner>,
    now: SystemTime,
    interval: Duration,
    max_age_days: u32,
) {
    if !prune_due(cache, now, interval) {
        return;
    }
    let _ = touch_at(cache, STAMP, owner);
    let Ok(files) = open_dir_at(cache, "composer").and_then(|c| open_dir_at(c, "files")) else {
        return;
    };
    let Ok(root) = rfs::fstat(&files) else {
        return;
    };
    prune_dir(&files, root.st_dev, now, max_age_days, 0);
}

/// Removes stale archives below `dir`, then each folder it walked that is left empty. Links are neither followed nor
/// removed, and folders on another filesystem than `device` are not entered.
fn prune_dir(dir: &OwnedFd, device: u64, now: SystemTime, max_age_days: u32, depth: usize) {
    let Ok(entries) = rfs::Dir::read_from(dir) else {
        return;
    };
    let names: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_owned())
        .filter(|name| name.as_bytes() != b"." && name.as_bytes() != b"..")
        .collect();
    let max_age = Duration::from_secs(u64::from(max_age_days) * 86_400);
    for name in names {
        let Ok(stat) = rfs::statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile if archive(&name) && stale(&stat, now, max_age) => {
                let _ = rfs::unlinkat(dir, name.as_c_str(), AtFlags::empty());
            }
            FileType::Directory if stat.st_dev == device && depth < MAX_DEPTH => {
                let Ok(child) = open_dir_at(dir, name.as_c_str()) else {
                    continue;
                };
                if rfs::fstat(&child).is_ok_and(|s| s.st_dev == device && s.st_ino == stat.st_ino) {
                    prune_dir(&child, device, now, max_age_days, depth + 1);
                    let _ = rfs::unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR);
                }
            }
            _ => {}
        }
    }
}

fn archive(name: &CStr) -> bool {
    ARCHIVES
        .iter()
        .any(|suffix| name.to_bytes().ends_with(suffix.as_bytes()))
}

/// Older than `max_age` counted in whole days, as `find -mtime +<days>` counts.
fn stale(stat: &Stat, now: SystemTime, max_age: Duration) -> bool {
    age(stat, now).is_some_and(|age| age.as_secs() / 86_400 > max_age.as_secs() / 86_400)
}

/// `setfacl -m u:agent:rwX,g:www-data:rwX -m d:u::rwX,d:u:agent:rwX,d:g::rwX,d:g:www-data:rwX,d:o::---` on a folder.
fn grant(dir: &OwnedFd, owner: Owner) -> rustix::io::Result<()> {
    let mode = rfs::fstat(dir)?.st_mode;
    let named = [
        Entry::new(ACL_USER, owner.uid, RWX),
        Entry::new(ACL_GROUP, owner.gid, RWX),
    ];
    let access = acl(read_acl(dir, ACCESS).as_deref(), mode, &named);
    rfs::fsetxattr(dir, ACCESS, &access, XattrFlags::empty())?;
    let mut defaults = named.to_vec();
    defaults.extend([
        Entry::new(ACL_USER_OBJ, UNDEFINED, RWX),
        Entry::new(ACL_GROUP_OBJ, UNDEFINED, RWX),
        Entry::new(ACL_OTHER, UNDEFINED, 0),
    ]);
    let default = acl(read_acl(dir, DEFAULT).as_deref(), mode, &defaults);
    rfs::fsetxattr(dir, DEFAULT, &default, XattrFlags::empty())
}

const ACCESS: &str = "system.posix_acl_access";
const DEFAULT: &str = "system.posix_acl_default";
const ACL_VERSION: u32 = 2;
const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;
const UNDEFINED: u32 = u32::MAX;
const RWX: u16 = 0o7;

/// One POSIX ACL entry as the kernel's xattr holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    tag: u16,
    id: u32,
    perm: u16,
}

impl Entry {
    fn new(tag: u16, id: u32, perm: u16) -> Self {
        Self { tag, id, perm }
    }
}

fn read_acl(dir: &OwnedFd, name: &str) -> Option<Vec<u8>> {
    let mut buffer = [0_u8; 4096];
    let len = rfs::fgetxattr(dir, name, &mut buffer[..]).ok()?;
    buffer.get(..len).map(<[u8]>::to_vec)
}

/// `existing` (or, without one, the base entries of `mode`) with `changes` set, ordered and with its mask recomputed
/// as `setfacl -m` does.
fn acl(existing: Option<&[u8]>, mode: u32, changes: &[Entry]) -> Vec<u8> {
    let mut entries: Vec<Entry> = existing.and_then(parse_acl).unwrap_or_else(|| {
        let bits = |shift: u32| u16::try_from((mode >> shift) & 0o7).unwrap_or(0);
        vec![
            Entry::new(ACL_USER_OBJ, UNDEFINED, bits(6)),
            Entry::new(ACL_GROUP_OBJ, UNDEFINED, bits(3)),
            Entry::new(ACL_OTHER, UNDEFINED, bits(0)),
        ]
    });
    entries.retain(|e| e.tag != ACL_MASK);
    for change in changes {
        match entries
            .iter_mut()
            .find(|e| e.tag == change.tag && e.id == change.id)
        {
            Some(entry) => entry.perm = change.perm,
            None => entries.push(*change),
        }
    }
    let mask = entries
        .iter()
        .filter(|e| matches!(e.tag, ACL_USER | ACL_GROUP_OBJ | ACL_GROUP))
        .fold(0, |mask, e| mask | e.perm);
    entries.push(Entry::new(ACL_MASK, UNDEFINED, mask));
    entries.sort_by_key(|e| (e.tag, e.id));
    let mut bytes = ACL_VERSION.to_le_bytes().to_vec();
    for entry in entries {
        bytes.extend(entry.tag.to_le_bytes());
        bytes.extend(entry.perm.to_le_bytes());
        bytes.extend(entry.id.to_le_bytes());
    }
    bytes
}

fn parse_acl(bytes: &[u8]) -> Option<Vec<Entry>> {
    let (version, rest) = bytes.split_first_chunk::<4>()?;
    let (chunks, tail) = rest.as_chunks::<8>();
    if u32::from_le_bytes(*version) != ACL_VERSION || !tail.is_empty() {
        return None;
    }
    let entries: Vec<Entry> = chunks
        .iter()
        .map(|&[t0, t1, p0, p1, i0, i1, i2, i3]| {
            Entry::new(
                u16::from_le_bytes([t0, t1]),
                u32::from_le_bytes([i0, i1, i2, i3]),
                u16::from_le_bytes([p0, p1]),
            )
        })
        .collect();
    let complete = [ACL_USER_OBJ, ACL_GROUP_OBJ, ACL_OTHER]
        .iter()
        .all(|tag| entries.iter().any(|e| e.tag == *tag));
    complete.then_some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn me() -> Owner {
        // SAFETY: `getuid` and `getgid` cannot fail.
        unsafe {
            Owner {
                uid: libc::getuid(),
                gid: libc::getgid(),
            }
        }
    }

    fn cache(root: &Path) -> OwnedFd {
        std::fs::create_dir(root.join("cache")).unwrap();
        open_cache(root.join("cache").to_str().unwrap())
            .unwrap()
            .unwrap()
    }

    fn set_age(path: &Path, days: u64, now: SystemTime) {
        let when = now - Duration::from_secs(days * 86_400);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    #[test]
    fn a_missing_cache_is_skipped_and_a_linked_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            open_cache(dir.path().join("absent").to_str().unwrap())
                .unwrap()
                .is_none()
        );
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        assert!(open_cache(dir.path().join("link").to_str().unwrap()).is_err());
        assert!(open_cache(dir.path().join("link/x").to_str().unwrap()).is_err());
    }

    #[test]
    fn the_first_pass_runs_once_and_again_only_for_a_missing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let fd = cache(dir.path());
        let root = dir.path().join("cache");
        initialize(&fd, &PKG_CACHE_SUBDIRS, || Ok(me())).unwrap();
        assert_eq!(mode(&root), FOLDER_MODE);
        for sub in PKG_CACHE_SUBDIRS {
            assert_eq!(mode(&root.join(sub)), FOLDER_MODE, "{sub}");
        }
        assert_eq!(mode(&root.join(MARKER)), FILE_MODE);

        std::fs::set_permissions(root.join("npm"), PermissionsExt::from_mode(0o700)).unwrap();
        initialize(&fd, &PKG_CACHE_SUBDIRS, || {
            panic!("a ready cache reads no accounts")
        })
        .unwrap();
        assert_eq!(mode(&root.join("npm")), 0o700);

        std::fs::remove_dir(root.join("bun")).unwrap();
        initialize(&fd, &PKG_CACHE_SUBDIRS, || Ok(me())).unwrap();
        assert_eq!(mode(&root.join("bun")), FOLDER_MODE);
        assert_eq!(mode(&root.join("npm")), FOLDER_MODE);
    }

    #[test]
    fn a_failed_first_pass_writes_no_marker_and_never_follows_a_folder_link() {
        let dir = tempfile::tempdir().unwrap();
        let fd = cache(dir.path());
        let root = dir.path().join("cache");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, PermissionsExt::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("npm")).unwrap();
        assert!(initialize(&fd, &PKG_CACHE_SUBDIRS, || Ok(me())).is_err());
        assert_eq!(mode(&outside), 0o755);
        assert!(!root.join(MARKER).exists());

        std::fs::remove_file(root.join("npm")).unwrap();
        let missing = initialize(&fd, &PKG_CACHE_SUBDIRS, || {
            Err(io::Error::other("no agent"))
        });
        assert!(missing.is_err());
        assert!(!root.join(MARKER).exists());
    }

    #[test]
    fn the_stamp_throttles_and_the_lock_admits_one_prune() {
        let dir = tempfile::tempdir().unwrap();
        let fd = cache(dir.path());
        let root = dir.path().join("cache");
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        assert!(prune_due(&fd, now, day));
        std::fs::write(root.join(STAMP), b"").unwrap();
        assert!(!prune_due(&fd, now, day));
        set_age(&root.join(STAMP), 2, now);
        assert!(prune_due(&fd, now, day));
        std::fs::remove_file(root.join(STAMP)).unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join(STAMP)).unwrap();
        assert!(prune_due(&fd, now, day));

        let held = try_lock(&fd).unwrap().expect("a free lock");
        assert!(try_lock(&fd).unwrap().is_none());
        drop(held);
        assert!(try_lock(&fd).unwrap().is_some());
    }

    #[test]
    fn a_prune_removes_only_stale_composer_archives_and_emptied_folders() {
        let dir = tempfile::tempdir().unwrap();
        let fd = cache(dir.path());
        let root = dir.path().join("cache");
        initialize(&fd, &PKG_CACHE_SUBDIRS, || Ok(me())).unwrap();
        let files = root.join("composer/files");
        let now = SystemTime::now();
        let file = |rel: &str, days: u64| {
            let path = files.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
            set_age(&path, days, now);
            path
        };
        let old_zip = file("acme/one/old.zip", 40);
        let old_tgz = file("acme/two/old.tar.gz", 31);
        let edge = file("acme/one/edge.tgz", 30);
        let fresh = file("acme/one/fresh.tar", 1);
        let other = file("acme/one/old.json", 40);
        std::fs::create_dir_all(files.join("empty/nested")).unwrap();
        let outside = dir.path().join("outside.zip");
        std::fs::write(&outside, b"x").unwrap();
        set_age(&outside, 40, now);
        std::os::unix::fs::symlink(&outside, files.join("acme/one/link.zip")).unwrap();
        let npm = root.join("npm/_cacache/old.tgz");
        std::fs::create_dir_all(npm.parent().unwrap()).unwrap();
        std::fs::write(&npm, b"x").unwrap();
        set_age(&npm, 400, now);

        let day = Duration::from_secs(86_400);
        prune_locked(&fd, Some(me()), now, day, PKG_CACHE_MAX_AGE_DAYS);
        assert!(!old_zip.exists() && !old_tgz.exists());
        assert!(!files.join("acme/two").exists() && !files.join("empty").exists());
        assert!(edge.exists() && fresh.exists() && other.exists() && npm.exists());
        assert!(outside.exists() && files.join("acme/one/link.zip").symlink_metadata().is_ok());
        assert!(files.exists());
        assert_eq!(mode(&root.join(STAMP)), FILE_MODE);

        // A second caller within the interval finds the renewed stamp and removes nothing.
        let again = file("acme/three/old.zip", 40);
        prune_locked(&fd, Some(me()), now, day, PKG_CACHE_MAX_AGE_DAYS);
        assert!(again.exists());
    }

    fn mkfifo(path: &Path) {
        let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `path` is a valid C string for the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
    }

    /// Runs `f` on its own thread and fails, instead of hanging, when it blocks past a few seconds.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(f()));
        receive
            .recv_timeout(Duration::from_secs(5))
            .expect("blocked on a non-regular file")
    }

    #[test]
    fn fifos_in_place_of_the_marker_stamp_lock_or_accounts_never_block() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        std::fs::create_dir(&root).unwrap();
        mkfifo(&root.join(MARKER));
        mkfifo(&root.join(STAMP));
        let file = root.join("composer/files/acme/old.zip");
        let (path, now) = (root.clone(), SystemTime::now());
        within(move || {
            let fd = open_cache(path.to_str().unwrap()).unwrap().unwrap();
            initialize(&fd, &PKG_CACHE_SUBDIRS, || Ok(me())).unwrap();
            let lock = try_lock(&fd).unwrap().expect("a free lock");
            drop(lock);
        });
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();
        set_age(&file, 40, now);
        let path = root.clone();
        within(move || {
            let fd = open_cache(path.to_str().unwrap()).unwrap().unwrap();
            prune_locked(&fd, Some(me()), now, Duration::from_secs(86_400), 30);
        });
        assert!(!file.exists(), "a FIFO stamp does not stop the prune");
        let kind = |name: &str| {
            std::fs::symlink_metadata(root.join(name))
                .unwrap()
                .file_type()
        };
        assert!(std::os::unix::fs::FileTypeExt::is_fifo(&kind(MARKER)));

        std::fs::remove_file(root.join(LOCK)).unwrap();
        mkfifo(&root.join(LOCK));
        let path = root.clone();
        let refused = within(move || {
            let fd = open_cache(path.to_str().unwrap()).unwrap().unwrap();
            try_lock(&fd)
                .map(|lock| lock.is_some())
                .map_err(|e| e.to_string())
        });
        assert_eq!(refused, Err(format!("{LOCK} is not a regular file")));

        let accounts = dir.path().join("passwd");
        mkfifo(&accounts);
        let read = within(move || read_regular(accounts.to_str().unwrap()).is_err());
        assert!(read);
        std::os::unix::fs::symlink(dir.path().join("absent"), dir.path().join("link")).unwrap();
        assert!(read_regular(dir.path().join("link").to_str().unwrap()).is_err());
    }

    /// Opt-in caller-level run of [`prepare_with_helper`] against a real container: the Incus lookup, the pidfd, the
    /// spawned helper, its namespaces and the detached prune's lifetime. As root, with
    /// `ORBIT_TEST_PKG_CACHE_GUEST=<project>/<instance>` naming a disposable running container that has
    /// `user.orbit.test=pkg-cache`, an `agent` user, a `www-data` group and [`PKG_CACHE_MOUNT`] mounted (its contents
    /// are deleted), and `ORBIT_TEST_PKG_CACHE_AGENT` a candidate `orbit-agent` build, which serves [`MODE`] from
    /// its `main`.
    #[test]
    #[ignore = "needs root, Incus and a disposable guest named by ORBIT_TEST_PKG_CACHE_GUEST"]
    fn the_caller_prepares_a_disposable_guest_and_detaches_its_prune() {
        let (Ok(guest), Ok(agent)) = (
            std::env::var("ORBIT_TEST_PKG_CACHE_GUEST"),
            std::env::var("ORBIT_TEST_PKG_CACHE_AGENT"),
        ) else {
            return;
        };
        let (project, name) = guest.split_once('/').expect("<project>/<instance>");
        let instance: serde_json::Value = Local::default()
            .query_optional(
                &format!("/1.0/instances/{name}?project={project}"),
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .unwrap()
            .expect("the guest exists");
        assert_eq!(
            instance["config"]["user.orbit.test"], "pkg-cache",
            "refusing a guest not marked disposable"
        );
        let agent = Path::new(&agent);
        let run = |argv: &[&str]| crate::executor::instance::incus::exec(project, name, 120, argv);
        let at = |name: &str| format!("{PKG_CACHE_MOUNT}/{name}");
        let reset = || run(&["find", PKG_CACHE_MOUNT, "-mindepth", "1", "-delete"]).unwrap();
        let prepare = || {
            let started = std::time::Instant::now();
            let result = prepare_with_helper(project, name, agent);
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the caller waited"
            );
            result
        };

        reset();
        prepare().unwrap();
        let owned = run(&["stat", "-c", "%F %a %U:%G", &at(MARKER), &at("npm")]).unwrap();
        assert_eq!(
            owned,
            "regular empty file 660 agent:www-data\ndirectory 2770 agent:www-data\n"
        );

        // A prune the caller does not wait for: it holds the lock after the caller returns, then ends on its own.
        let bulk = at("composer/files/bulk");
        let stale_bulk = || {
            run(&["mkdir", "-p", &bulk]).unwrap();
            for chunk in 0..20 {
                let names: Vec<String> = (0..5000)
                    .map(|i| format!("{bulk}/{chunk}-{i}.zip"))
                    .collect();
                let mut argv = vec!["touch", "-d", "40 days ago"];
                argv.extend(names.iter().map(String::as_str));
                run(&argv).unwrap();
            }
            run(&["touch", "-d", "2 days ago", &at(STAMP)]).unwrap();
        };
        stale_bulk();
        prepare().unwrap();
        assert!(
            run(&["flock", "-n", &at(LOCK), "true"]).is_err(),
            "the detached prune holds the lock"
        );
        run(&["flock", "-w", "110", &at(LOCK), "true"]).unwrap();
        assert!(
            run(&["test", "-e", &bulk]).is_err(),
            "the detached prune finished"
        );

        // Stopping the container ends a running prune: after a restart nothing holds the lock and archives remain.
        stale_bulk();
        prepare().unwrap();
        let state = format!("/1.0/instances/{name}/state?project={project}");
        let change = |action: &str| {
            let body = serde_json::json!({"action": action, "timeout": 30, "force": true});
            Local::default()
                .change(
                    "PUT",
                    &state,
                    Some(&body),
                    None,
                    std::time::Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
        };
        change("stop");
        change("start");
        run(&["flock", "-n", &at(LOCK), "true"]).expect("the prune ended with the container");
        run(&["test", "-d", &bulk]).expect("the prune was stopped before it finished");
        run(&["rm", "-rf", &bulk]).unwrap();

        // FIFOs in place of the marker and the stamp neither block the caller nor stall the prune.
        for fifo in [MARKER, STAMP] {
            run(&["rm", "-f", &at(fifo)]).unwrap();
            run(&["mkfifo", &at(fifo)]).unwrap();
        }
        prepare().unwrap();
        run(&["flock", "-w", "30", &at(LOCK), "true"]).unwrap();
        // A FIFO in place of the lock is refused at once.
        run(&["rm", "-f", &at(LOCK)]).unwrap();
        run(&["mkfifo", &at(LOCK)]).unwrap();
        let refused = prepare().unwrap_err();
        assert!(refused.contains("is not a regular file"), "{refused}");
        reset();
    }

    #[test]
    fn the_acl_merges_like_setfacl_and_recomputes_the_mask() {
        let owner = Owner { uid: 1000, gid: 33 };
        let named = [
            Entry::new(ACL_USER, owner.uid, RWX),
            Entry::new(ACL_GROUP, owner.gid, RWX),
        ];
        let access = acl(None, 0o42770, &named);
        let entries = parse_acl(&access).unwrap();
        assert_eq!(
            entries,
            vec![
                Entry::new(ACL_USER_OBJ, UNDEFINED, 7),
                Entry::new(ACL_USER, 1000, 7),
                Entry::new(ACL_GROUP_OBJ, UNDEFINED, 7),
                Entry::new(ACL_GROUP, 33, 7),
                Entry::new(ACL_MASK, UNDEFINED, 7),
                Entry::new(ACL_OTHER, UNDEFINED, 0),
            ]
        );
        // Another named entry survives, and applying the same change again changes nothing.
        let with_other = acl(Some(&access), 0, &[Entry::new(ACL_USER, 2000, 0o5)]);
        let merged = acl(Some(&with_other), 0, &named);
        assert!(
            parse_acl(&merged)
                .unwrap()
                .contains(&Entry::new(ACL_USER, 2000, 0o5))
        );
        assert_eq!(acl(Some(&merged), 0, &named), merged);
        assert!(parse_acl(b"\x02\0\0\0\x01").is_none());
    }
}
