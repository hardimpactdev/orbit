//! Real Unix/macOS [`Host`] implementation and shared local subprocess/filesystem primitives.
//!
//! All canonical host-wide locking, process-group spawning, signal delivery, privilege dropping,
//! descriptor-relative `O_NOFOLLOW` directory setup/staging/cleanup, and process-group inspection
//! live here. Offline tests inject a test [`Host`] that reuses these exact Unix primitives without
//! requiring macOS hardware or root privileges.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;

use super::host::{
    Host, HostLock, ProcessGroupState, ProcessSignal, RunnerProcessesState, SignalOutcome,
    SpawnSpec, SpawnedProcess,
};
use super::policy::{HostArch, HostOs, HostProfile, RunnerAccount, SessionMode};
use super::types::{JobDirs, RUNNER_UID, SlotId};

/// Standard non-secret `PATH` for native macOS CI runner execution.
pub const RUNNER_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Canonical root-owned host-wide exclusive lock file on macOS (resolved through real `/private/var/run`
/// with zero symlinks), independent of any controller's `state_dir`.
pub const CANONICAL_HOST_LOCK_PATH: &str = "/private/var/run/orbit-ci-scaleset.lock";

/// Maximum directory nesting depth permitted during runner bundle verification, staging, and cleanup.
const MAX_TREE_DEPTH: usize = 32;

/// Production [`Host`] backed by real macOS/Unix syscalls.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemHost;

impl SystemHost {
    /// Creates a new [`SystemHost`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Host for SystemHost {
    fn acquire_host_lock(&self) -> Result<HostLock, String> {
        if effective_uid() != 0 {
            return Err(format!(
                "native macOS scaleset controller requires root (euid 0), found euid {}",
                effective_uid()
            ));
        }
        acquire_local_host_lock(Path::new(CANONICAL_HOST_LOCK_PATH), true)
    }

    fn verify_production_bootstrap(&self) -> Result<(), String> {
        Err(
            "official GitHub Actions Runner 2.339.0 macOS arm64 bootstrap is unverified on real macOS hardware and remains fail-closed"
                .into(),
        )
    }

    fn probe_host(&self) -> Result<HostProfile, String> {
        let os = if cfg!(target_os = "macos") {
            HostOs::MacOs
        } else {
            HostOs::Other(std::env::consts::OS.to_owned())
        };
        let arch = if cfg!(target_arch = "aarch64") {
            HostArch::Arm64
        } else {
            HostArch::Other(std::env::consts::ARCH.to_owned())
        };
        let session = probe_console_session();
        let effective_uid = effective_uid();
        let boot_id = current_boot_id()?;
        Ok(HostProfile {
            os,
            arch,
            session,
            effective_uid,
            boot_id,
        })
    }

    fn probe_runner_account(&self, username: &str) -> Result<Option<RunnerAccount>, String> {
        resolve_runner_account(username)
    }

    fn verify_runner_entrypoint(&self, path: &Path) -> Result<PathBuf, String> {
        if effective_uid() != 0 {
            return Err("root controller required to verify production runner entrypoint".into());
        }
        verify_local_entrypoint(path, true)
    }

    fn verify_runner_source(&self, source_dir: &Path) -> Result<PathBuf, String> {
        if effective_uid() != 0 {
            return Err("root controller required to verify production runner source".into());
        }
        verify_local_runner_source(source_dir, true)
    }

    fn verify_jobs_root(&self, jobs_root: &Path) -> Result<(), String> {
        if effective_uid() != 0 {
            return Err("root controller required to verify production jobs root".into());
        }
        verify_local_jobs_root(jobs_root, true)
    }

    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        runner_source_dir: &Path,
        account: &RunnerAccount,
    ) -> Result<JobDirs, String> {
        if effective_uid() != 0 {
            return Err("root controller required to prepare production job directories".into());
        }
        if account.uid != RUNNER_UID {
            return Err(format!(
                "refusing to prepare job directories for uid {} (expected {RUNNER_UID})",
                account.uid
            ));
        }
        prepare_local_job_dirs(
            jobs_root,
            slot,
            run_id,
            runner_source_dir,
            Some((account.uid, account.gid)),
            true,
        )
    }

    fn spawn_runner(&self, spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
        if effective_uid() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "native macOS scaleset controller requires root (euid 0) to drop privileges",
            ));
        }
        if spec.account.uid != RUNNER_UID {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to spawn native macOS CI job as uid {} (expected {RUNNER_UID})",
                    spec.account.uid
                ),
            ));
        }
        spawn_local_unix_runner(spec, true)
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        local_process_start_time(pid)
    }

    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String> {
        signal_local_pgid(pgid, signal)
    }

    fn inspect_process_group_live(
        &self,
        pgid: i32,
        leader_pid: u32,
        expected_uid: u32,
    ) -> ProcessGroupState {
        inspect_local_pgid_live(pgid, leader_pid, expected_uid)
    }

    fn inspect_process_group(
        &self,
        pgid: i32,
        expected_uid: u32,
        expected_leader: Option<(u32, u64)>,
    ) -> ProcessGroupState {
        inspect_local_pgid(pgid, expected_uid, expected_leader)
    }

    fn inspect_runner_processes(
        &self,
        expected_uid: u32,
        allowed_pgids: &[i32],
    ) -> RunnerProcessesState {
        inspect_local_runner_processes(expected_uid, allowed_pgids)
    }

    fn remove_job_dir(&self, path: &Path) -> Result<(), String> {
        remove_local_job_dir(path, effective_uid() == 0)
    }

    fn path_exists(&self, path: &Path) -> Result<bool, String> {
        local_path_exists(path, effective_uid() == 0)
    }

    fn slot_dir_is_empty(&self, jobs_root: &Path, slot: SlotId) -> Result<bool, String> {
        local_slot_dir_is_empty(jobs_root, slot, effective_uid() == 0)
    }
}

/// Returns the current process's effective UID.
#[must_use]
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
}

/// Acquires an exclusive non-blocking `flock` on `lock_path` using descriptor-relative
/// `O_NOFOLLOW` parent traversal and inode identity verification.
pub(crate) fn acquire_local_host_lock(
    lock_path: &Path,
    require_root_owned: bool,
) -> Result<HostLock, String> {
    if !lock_path.is_absolute() {
        return Err("host lock path must be absolute".into());
    }
    let parent = lock_path
        .parent()
        .ok_or_else(|| "host lock path has no parent directory".to_owned())?;
    let file_name = lock_path
        .file_name()
        .ok_or_else(|| "host lock path has no file name".to_owned())?;
    let file_cstr = os_str_to_cstring(file_name)?;

    let parent_fd = open_verified_dir_chain(parent, require_root_owned, true)?;
    let flags = libc::O_CREAT | libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid open directory fd, `file_cstr` is NUL-terminated, and mode
    // is passed as `c_uint` per C variadic promotion rules on both Linux and Darwin.
    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            file_cstr.as_ptr(),
            flags,
            0o600 as libc::c_uint,
        )
    };
    if raw_fd < 0 {
        return Err(format!(
            "open host lock {}: {}",
            lock_path.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `raw_fd >= 0` was just created by `openat` and is uniquely owned here.
    let lock_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let fd_stat = fstat_fd(lock_fd.as_raw_fd())
        .map_err(|err| format!("fstat host lock {}: {err}", lock_path.display()))?;
    if (fd_stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "host lock {} is not a regular file",
            lock_path.display()
        ));
    }
    if require_root_owned && fd_stat.st_uid != 0 {
        return Err(format!(
            "host lock {} must be owned by root (found uid {})",
            lock_path.display(),
            fd_stat.st_uid
        ));
    }
    fchmod_fd(lock_fd.as_raw_fd(), 0o600)
        .map_err(|err| format!("fchmod host lock {}: {err}", lock_path.display()))?;

    // SAFETY: `lock_fd` is a valid open file descriptor.
    let flock_rc = unsafe { libc::flock(lock_fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if flock_rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(format!(
                "exclusive host-wide lock {} is already held by another controller",
                lock_path.display()
            ));
        }
        return Err(format!("flock {}: {err}", lock_path.display()));
    }

    // Verify the locked inode is still the exact directory entry at `lock_path` (no unlink race).
    let path_stat = fstatat_nofollow(parent_fd.as_raw_fd(), &file_cstr)
        .map_err(|err| format!("verify locked inode {}: {err}", lock_path.display()))?;
    if path_stat.st_dev != fd_stat.st_dev || path_stat.st_ino != fd_stat.st_ino {
        return Err(format!(
            "host lock {} changed inode during lock acquisition",
            lock_path.display()
        ));
    }

    let file = File::from(lock_fd);
    Ok(HostLock::new(file, lock_path.to_path_buf()))
}

/// Probes whether `/dev/console` indicates a headless macOS host (owned by root, UID 0).
fn probe_console_session() -> SessionMode {
    if !cfg!(target_os = "macos") {
        return SessionMode::Unknown("non-macOS host".into());
    }
    match fs::metadata("/dev/console") {
        Ok(meta) if meta.uid() == 0 => SessionMode::Headless,
        Ok(meta) => SessionMode::Interactive {
            console_uid: meta.uid(),
        },
        Err(err) => SessionMode::Unknown(format!("cannot stat /dev/console: {err}")),
    }
}

/// Returns a stable per-boot identifier for the local machine.
pub(crate) fn current_boot_id() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        macos_boot_session_uuid()
    }
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_owned())
            .map_err(|err| format!("read /proc/sys/kernel/random/boot_id: {err}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("unsupported OS for boot_id probe".into())
    }
}

#[cfg(target_os = "macos")]
fn macos_boot_session_uuid() -> Result<String, String> {
    let name = CString::new("kern.bootsessionuuid").map_err(|_| "invalid sysctl name")?;
    let mut len: libc::size_t = 0;
    // SAFETY: querying required buffer length with null `oldp` and valid `len` pointer.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            ptr::null_mut(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return Err(format!(
            "sysctlbyname(kern.bootsessionuuid) length probe failed: {}",
            io::Error::last_os_error()
        ));
    }
    let mut buf = vec![0_u8; len];
    // SAFETY: `buf` has capacity `len` and `len` is updated with bytes written.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(format!(
            "sysctlbyname(kern.bootsessionuuid) read failed: {}",
            io::Error::last_os_error()
        ));
    }
    let bytes = &buf[..len.min(buf.len())];
    let nul = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let uuid = std::str::from_utf8(&bytes[..nul])
        .map_err(|_| "kern.bootsessionuuid is not valid UTF-8")?
        .trim()
        .to_owned();
    if uuid.is_empty() {
        return Err("kern.bootsessionuuid is empty".into());
    }
    Ok(uuid)
}

/// Resolves a local Unix account and verifies whether it belongs to privileged admin groups.
fn resolve_runner_account(username: &str) -> Result<Option<RunnerAccount>, String> {
    if username.is_empty()
        || username.starts_with('-')
        || !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid runner username".into());
    }
    let login = CString::new(username).map_err(|_| "invalid runner username")?;
    let mut buffer = vec![0_i8; 4096];
    let (uid, gid, home) = loop {
        let mut record = MaybeUninit::<libc::passwd>::uninit();
        let mut found = ptr::null_mut();
        // SAFETY: pointers are valid for the call and `buffer.len()` matches `buffer`.
        let status = unsafe {
            libc::getpwnam_r(
                login.as_ptr(),
                record.as_mut_ptr(),
                buffer.as_mut_ptr().cast::<libc::c_char>(),
                buffer.len(),
                &raw mut found,
            )
        };
        if status == libc::ERANGE {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 {
            return Err(format!(
                "getpwnam_r({username}) failed: {}",
                io::Error::from_raw_os_error(status)
            ));
        }
        if found.is_null() {
            return Ok(None);
        }
        // SAFETY: `getpwnam_r` initialized `record` and its strings reside in `buffer`.
        let record = unsafe { record.assume_init() };
        if record.pw_dir.is_null() {
            return Err(format!("account {username} has no home directory"));
        }
        // SAFETY: `pw_dir` is a non-null NUL-terminated C string in `buffer`.
        let home = unsafe { CStr::from_ptr(record.pw_dir) }
            .to_str()
            .map_err(|_| format!("account {username} home is not UTF-8"))?;
        break (record.pw_uid, record.pw_gid, PathBuf::from(home));
    };

    let groups = user_groups(&login, gid)?;
    let admin_gids = privileged_group_ids();
    let is_privileged_group_member = groups.iter().any(|g| *g == 0 || admin_gids.contains(g));

    Ok(Some(RunnerAccount {
        username: username.to_owned(),
        uid,
        gid,
        home,
        is_privileged_group_member,
    }))
}

fn privileged_group_ids() -> Vec<u32> {
    let mut gids = vec![0_u32];
    if cfg!(target_os = "macos") {
        // macOS `admin` group is canonically GID 80.
        gids.push(80);
    }
    for name in ["wheel", "admin", "sudo"] {
        if let Some(gid) = lookup_group_gid(name)
            && !gids.contains(&gid)
        {
            gids.push(gid);
        }
    }
    gids
}

fn lookup_group_gid(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut buffer = vec![0_i8; 4096];
    loop {
        let mut record = MaybeUninit::<libc::group>::uninit();
        let mut found = ptr::null_mut();
        // SAFETY: pointers are valid and `buffer.len()` matches `buffer`.
        let status = unsafe {
            libc::getgrnam_r(
                cname.as_ptr(),
                record.as_mut_ptr(),
                buffer.as_mut_ptr().cast::<libc::c_char>(),
                buffer.len(),
                &raw mut found,
            )
        };
        if status == libc::ERANGE {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: `getgrnam_r` initialized `record`.
        let record = unsafe { record.assume_init() };
        return Some(record.gr_gid);
    }
}

#[cfg(target_os = "macos")]
fn user_groups(login: &CString, base_gid: u32) -> Result<Vec<u32>, String> {
    let base = libc::c_int::try_from(base_gid).map_err(|_| "base gid out of range")?;
    let mut cap: libc::c_int = 32;
    loop {
        let mut groups = vec![0 as libc::c_int; usize::try_from(cap).unwrap_or(32)];
        let mut ngroups = cap;
        // SAFETY: `groups` has length `ngroups` and `login` is a valid C string.
        let rc = unsafe {
            libc::getgrouplist(login.as_ptr(), base, groups.as_mut_ptr(), &raw mut ngroups)
        };
        if rc == -1 && ngroups > cap {
            cap = ngroups;
            continue;
        }
        if rc == -1 {
            return Err("getgrouplist failed for runner account".into());
        }
        let count = usize::try_from(ngroups).unwrap_or(0).min(groups.len());
        return Ok(groups[..count]
            .iter()
            .filter_map(|&g| u32::try_from(g).ok())
            .collect());
    }
}

#[cfg(not(target_os = "macos"))]
fn user_groups(login: &CString, base_gid: u32) -> Result<Vec<u32>, String> {
    let mut cap: libc::c_int = 32;
    loop {
        let mut groups = vec![0 as libc::gid_t; usize::try_from(cap).unwrap_or(32)];
        let mut ngroups = cap;
        // SAFETY: `groups` has length `ngroups` and `login` is a valid C string.
        let rc = unsafe {
            libc::getgrouplist(
                login.as_ptr(),
                base_gid,
                groups.as_mut_ptr(),
                &raw mut ngroups,
            )
        };
        if rc == -1 && ngroups > cap {
            cap = ngroups;
            continue;
        }
        if rc == -1 {
            return Err("getgrouplist failed for runner account".into());
        }
        let count = usize::try_from(ngroups).unwrap_or(0).min(groups.len());
        return Ok(groups[..count].to_vec());
    }
}

// ---------------------------------------------------------------------------
// Descriptor-relative O_NOFOLLOW filesystem primitives (zero path-following)
// ---------------------------------------------------------------------------

fn os_str_to_cstring(name: &OsStr) -> Result<CString, String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') {
        return Err("invalid path component".into());
    }
    CString::new(bytes).map_err(|_| "path component contains NUL byte".into())
}

fn path_segments(path: &Path) -> Result<Vec<CString>, String> {
    if !path.is_absolute() {
        return Err(format!("path {} must be absolute", path.display()));
    }
    let mut segs = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => segs.push(os_str_to_cstring(seg)?),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(format!(
                    "path {} must be canonical without '.' or '..' components",
                    path.display()
                ));
            }
        }
    }
    Ok(segs)
}

fn open_root_dir() -> Result<OwnedFd, String> {
    // SAFETY: opening `"/"` with read-only directory flags; NUL-terminated literal.
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!("open /: {}", io::Error::last_os_error()));
    }
    // SAFETY: `fd >= 0` was just returned by `open`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn open_dir_at_nofollow(parent_fd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` was just returned by `openat`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `st` is valid writable storage for `fstat`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` returned 0 and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `st` is valid writable storage and `name` is NUL-terminated.
    let rc = unsafe {
        libc::fstatat(
            dir_fd,
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstatat` returned 0 and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn fchmod_fd(fd: RawFd, mode: u32) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor.
    let rc = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn fchown_fd(fd: RawFd, uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor.
    let rc = unsafe { libc::fchown(fd, uid as libc::uid_t, gid as libc::gid_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[inline]
fn mode_bits(mode: libc::mode_t) -> u32 {
    u32::from(mode) & 0o7777
}

#[cfg(not(target_os = "macos"))]
#[inline]
fn mode_bits(mode: libc::mode_t) -> u32 {
    mode & 0o7777
}

fn verify_dir_stat(
    st: &libc::stat,
    display_path: &Path,
    require_root_owned: bool,
    strict_leaf_perms: bool,
) -> Result<(), String> {
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(format!("{} is not a directory", display_path.display()));
    }
    let mode = mode_bits(st.st_mode);
    if require_root_owned {
        if st.st_uid != 0 {
            return Err(format!(
                "directory {} must be owned by root (found uid {})",
                display_path.display(),
                st.st_uid
            ));
        }
        if mode & 0o022 != 0 {
            return Err(format!(
                "directory {} must not be group- or world-writable (mode {:04o})",
                display_path.display(),
                mode
            ));
        }
    } else if (strict_leaf_perms || (mode & 0o1000 == 0)) && (mode & 0o022 != 0) {
        return Err(format!(
            "directory {} must not be group- or world-writable (mode {:04o})",
            display_path.display(),
            mode
        ));
    }
    Ok(())
}

/// Walks every directory component of `path` from `/` using `O_NOFOLLOW | O_DIRECTORY`, refusing
/// symlinks, non-directories, and unsafe ancestor permissions/ownership.
fn open_verified_dir_chain(
    path: &Path,
    require_root_owned: bool,
    strict_leaf_perms: bool,
) -> Result<OwnedFd, String> {
    match open_verified_dir_chain_opt(path, require_root_owned, strict_leaf_perms)? {
        Some(fd) => Ok(fd),
        None => Err(format!("directory {} does not exist", path.display())),
    }
}

/// Like [`open_verified_dir_chain`], returning `Ok(None)` when any component is absent (`ENOENT`).
fn open_verified_dir_chain_opt(
    path: &Path,
    require_root_owned: bool,
    strict_leaf_perms: bool,
) -> Result<Option<OwnedFd>, String> {
    let segs = path_segments(path)?;
    let mut cur = open_root_dir()?;
    let mut built = PathBuf::from("/");
    let last_idx = segs.len().saturating_sub(1);

    for (idx, seg) in segs.iter().enumerate() {
        built.push(OsStr::from_bytes(seg.as_bytes()));
        let next = match open_dir_at_nofollow(cur.as_raw_fd(), seg) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
                return Err(format!(
                    "refusing symlink or non-directory ancestor {}",
                    built.display()
                ));
            }
            Err(err) => return Err(format!("open directory {}: {err}", built.display())),
        };
        let st = fstat_fd(next.as_raw_fd())
            .map_err(|err| format!("fstat {}: {err}", built.display()))?;
        verify_dir_stat(
            &st,
            &built,
            require_root_owned,
            strict_leaf_perms && idx == last_idx,
        )?;
        cur = next;
    }
    Ok(Some(cur))
}

/// Walks `path` from `/` using `O_NOFOLLOW | O_DIRECTORY`, creating missing trailing directories
/// via `mkdirat` + `openat(O_NOFOLLOW | O_DIRECTORY)` + `fchmod`, while enforcing ownership and
/// non-symlink invariants on every component.
fn ensure_verified_dir_chain(
    path: &Path,
    create_mode: u32,
    require_root_owned: bool,
) -> Result<OwnedFd, String> {
    let segs = path_segments(path)?;
    let mut cur = open_root_dir()?;
    let mut built = PathBuf::from("/");
    let last_idx = segs.len().saturating_sub(1);

    for (idx, seg) in segs.iter().enumerate() {
        built.push(OsStr::from_bytes(seg.as_bytes()));
        let next = match open_dir_at_nofollow(cur.as_raw_fd(), seg) {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // SAFETY: `cur` is a valid open directory fd and `seg` is NUL-terminated.
                let rc = unsafe {
                    libc::mkdirat(cur.as_raw_fd(), seg.as_ptr(), create_mode as libc::mode_t)
                };
                if rc != 0 {
                    let mk_err = io::Error::last_os_error();
                    if mk_err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(format!("mkdirat {}: {mk_err}", built.display()));
                    }
                }
                let fd = open_dir_at_nofollow(cur.as_raw_fd(), seg)
                    .map_err(|e| format!("open created directory {}: {e}", built.display()))?;
                fchmod_fd(fd.as_raw_fd(), create_mode)
                    .map_err(|e| format!("fchmod {}: {e}", built.display()))?;
                fd
            }
            Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
                return Err(format!(
                    "refusing symlink or non-directory {}",
                    built.display()
                ));
            }
            Err(err) => return Err(format!("open directory {}: {err}", built.display())),
        };
        let st = fstat_fd(next.as_raw_fd())
            .map_err(|err| format!("fstat {}: {err}", built.display()))?;
        verify_dir_stat(&st, &built, require_root_owned, idx == last_idx)?;
        cur = next;
    }
    Ok(cur)
}

/// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `path` and all of its ancestors
/// are trusted non-symlink directories, and that `path` itself is a regular, executable,
/// non-group/world-writable, non-setuid/setgid file.
///
/// When `require_root_owner` is true (root LaunchDaemon on macOS), also requires every ancestor
/// and the entrypoint itself to be owned by root (`uid == 0`).
pub(crate) fn verify_local_entrypoint(
    path: &Path,
    require_root_owner: bool,
) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("runner entrypoint must be an absolute path".into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| "runner entrypoint must have a parent directory".to_owned())?;
    let file_name = path
        .file_name()
        .ok_or_else(|| "runner entrypoint must name a file".to_owned())?;
    let file_cstr = os_str_to_cstring(file_name)?;

    let parent_fd = open_verified_dir_chain(parent, require_root_owner, true)?;
    // SAFETY: `parent_fd` is a valid directory fd and `file_cstr` is NUL-terminated.
    let raw_fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            file_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(format!(
                "runner entrypoint {} must not be a symlink",
                path.display()
            ));
        }
        return Err(format!("open runner entrypoint {}: {err}", path.display()));
    }
    // SAFETY: `raw_fd >= 0` was just opened by `openat`.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let st = fstat_fd(fd.as_raw_fd())
        .map_err(|err| format!("fstat runner entrypoint {}: {err}", path.display()))?;
    verify_executable_file_stat(&st, path, require_root_owner)?;
    Ok(path.to_path_buf())
}

fn verify_executable_file_stat(
    st: &libc::stat,
    display_path: &Path,
    require_root_owner: bool,
) -> Result<(), String> {
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "runner executable {} must be a regular file",
            display_path.display()
        ));
    }
    let mode = mode_bits(st.st_mode);
    if mode & 0o111 == 0 {
        return Err(format!(
            "runner executable {} is not executable",
            display_path.display()
        ));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "runner executable {} must not be group- or world-writable (mode {:04o})",
            display_path.display(),
            mode
        ));
    }
    if mode & 0o6000 != 0 {
        return Err(format!(
            "runner executable {} must not have setuid/setgid bits (mode {:04o})",
            display_path.display(),
            mode
        ));
    }
    if require_root_owner && st.st_uid != 0 {
        return Err(format!(
            "runner executable {} must be owned by root (found uid {})",
            display_path.display(),
            st.st_uid
        ));
    }
    Ok(())
}

/// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `jobs_root` and every existing
/// ancestor from `/` are real non-symlink directories with safe ownership and permissions.
pub(crate) fn verify_local_jobs_root(
    jobs_root: &Path,
    require_root_owned: bool,
) -> Result<(), String> {
    let _ = open_verified_dir_chain_opt(jobs_root, require_root_owned, true)?;
    Ok(())
}

/// Verifies via descriptor-relative `O_NOFOLLOW` traversal that `source_dir` is a pinned,
/// non-symlink, non-group/world-writable runner bundle directory containing a valid executable
/// `run.sh` and containing no symlinks, special files, or group/world-writable entries.
pub(crate) fn verify_local_runner_source(
    source_dir: &Path,
    require_root_owner: bool,
) -> Result<PathBuf, String> {
    let dir_fd = open_verified_dir_chain(source_dir, require_root_owner, true)?;
    let run_sh = source_dir.join("run.sh");
    // SAFETY: `dir_fd` is a valid open directory fd and `c"run.sh"` is NUL-terminated.
    let raw_run = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c"run.sh".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_run < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(format!(
                "runner source {} must not be a symlink",
                run_sh.display()
            ));
        }
        return Err(format!("open runner source {}: {err}", run_sh.display()));
    }
    // SAFETY: `raw_run >= 0` was just returned by `openat`.
    let run_fd = unsafe { OwnedFd::from_raw_fd(raw_run) };
    let run_st =
        fstat_fd(run_fd.as_raw_fd()).map_err(|err| format!("fstat {}: {err}", run_sh.display()))?;
    verify_executable_file_stat(&run_st, &run_sh, require_root_owner)?;

    audit_source_tree_nofollow(dir_fd.as_raw_fd(), source_dir, require_root_owner, 0)?;
    Ok(source_dir.to_path_buf())
}

fn audit_source_tree_nofollow(
    dir_fd: RawFd,
    display_dir: &Path,
    require_root_owner: bool,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err(format!(
            "runner source {} exceeds maximum directory depth {MAX_TREE_DEPTH}",
            display_dir.display()
        ));
    }
    let names = read_dir_entry_names(dir_fd)
        .map_err(|err| format!("read runner source {}: {err}", display_dir.display()))?;
    for name in names {
        let child_display = display_dir.join(OsStr::from_bytes(name.as_bytes()));
        let st = fstatat_nofollow(dir_fd, &name)
            .map_err(|err| format!("fstatat {}: {err}", child_display.display()))?;
        let ftype = st.st_mode & libc::S_IFMT;
        let mode = mode_bits(st.st_mode);
        if mode & 0o022 != 0 {
            return Err(format!(
                "runner source entry {} must not be group- or world-writable (mode {:04o})",
                child_display.display(),
                mode
            ));
        }
        if mode & 0o6000 != 0 {
            return Err(format!(
                "runner source entry {} must not have setuid/setgid bits (mode {:04o})",
                child_display.display(),
                mode
            ));
        }
        if require_root_owner && st.st_uid != 0 {
            return Err(format!(
                "runner source entry {} must be owned by root (found uid {})",
                child_display.display(),
                st.st_uid
            ));
        }
        match ftype {
            libc::S_IFREG => {}
            libc::S_IFDIR => {
                let sub_fd = open_dir_at_nofollow(dir_fd, &name)
                    .map_err(|err| format!("open {}: {err}", child_display.display()))?;
                audit_source_tree_nofollow(
                    sub_fd.as_raw_fd(),
                    &child_display,
                    require_root_owner,
                    depth + 1,
                )?;
            }
            libc::S_IFLNK => {
                return Err(format!(
                    "runner source {} must not contain symlinks",
                    child_display.display()
                ));
            }
            _ => {
                return Err(format!(
                    "runner source {} contains unsupported non-regular entry",
                    child_display.display()
                ));
            }
        }
    }
    Ok(())
}

/// Creates fresh `0700` `work`/`home`/`tmp`/`cache`/`runner` directories under
/// `<jobs_root>/<slot>/<run_id>` using descriptor-relative `O_NOFOLLOW` operations, stages a
/// private per-job copy of `runner_source_dir` into `runner`, and applies `fchown` strictly on
/// open descriptors after staging completes.
pub(crate) fn prepare_local_job_dirs(
    jobs_root: &Path,
    slot: SlotId,
    run_id: &str,
    runner_source_dir: &Path,
    chown_to: Option<(u32, u32)>,
    require_root_owned: bool,
) -> Result<JobDirs, String> {
    let traversal_mode = if chown_to.is_some() { 0o711 } else { 0o700 };
    let jobs_fd = ensure_verified_dir_chain(jobs_root, traversal_mode, require_root_owned)?;

    let slot_name = CString::new(slot.label()).map_err(|_| "invalid slot label")?;
    let slot_dir_path = jobs_root.join(slot.label());
    let slot_fd = ensure_dir_at_nofollow(
        jobs_fd.as_raw_fd(),
        &slot_name,
        &slot_dir_path,
        traversal_mode,
        require_root_owned,
    )?;

    let run_cstr = CString::new(run_id).map_err(|_| "invalid run_id")?;
    let root = slot_dir_path.join(run_id);

    // Atomic single-level create: refuses pre-existing directory, file, or symlink at `root`.
    // SAFETY: `slot_fd` is a valid directory fd and `run_cstr` is NUL-terminated.
    let mk_rc = unsafe { libc::mkdirat(slot_fd.as_raw_fd(), run_cstr.as_ptr(), 0o700) };
    if mk_rc != 0 {
        return Err(format!(
            "create private job dir {}: {}",
            root.display(),
            io::Error::last_os_error()
        ));
    }

    let result = (|| -> Result<JobDirs, String> {
        let root_fd = open_dir_at_nofollow(slot_fd.as_raw_fd(), &run_cstr)
            .map_err(|err| format!("open private job dir {}: {err}", root.display()))?;
        let root_st = fstat_fd(root_fd.as_raw_fd())
            .map_err(|err| format!("fstat private job dir {}: {err}", root.display()))?;
        if root_st.st_uid != effective_uid() {
            return Err(format!(
                "newly created job dir {} has unexpected owner uid {}",
                root.display(),
                root_st.st_uid
            ));
        }
        fchmod_fd(root_fd.as_raw_fd(), 0o700)
            .map_err(|err| format!("fchmod {}: {err}", root.display()))?;

        let work_fd = create_private_subdir_at(root_fd.as_raw_fd(), c"work", &root.join("work"))?;
        let home_fd = create_private_subdir_at(root_fd.as_raw_fd(), c"home", &root.join("home"))?;
        let tmp_fd = create_private_subdir_at(root_fd.as_raw_fd(), c"tmp", &root.join("tmp"))?;
        let cache_fd =
            create_private_subdir_at(root_fd.as_raw_fd(), c"cache", &root.join("cache"))?;
        let runner_fd =
            create_private_subdir_at(root_fd.as_raw_fd(), c"runner", &root.join("runner"))?;

        // Stage a private per-job copy of the pinned runner bundle while `root_fd` is still owned
        // by the controller (`0700`), before handing ownership to `ci-runner`.
        let src_fd = open_verified_dir_chain(runner_source_dir, require_root_owned, true)?;
        stage_runner_tree_nofollow(
            src_fd.as_raw_fd(),
            runner_fd.as_raw_fd(),
            runner_source_dir,
            chown_to,
            require_root_owned,
            0,
        )?;

        if let Some((uid, gid)) = chown_to {
            for (fd, label) in [
                (&work_fd, "work"),
                (&home_fd, "home"),
                (&tmp_fd, "tmp"),
                (&cache_fd, "cache"),
                (&runner_fd, "runner"),
                (&root_fd, "root"),
            ] {
                fchown_fd(fd.as_raw_fd(), uid, gid)
                    .map_err(|err| format!("fchown job {label} to {uid}:{gid}: {err}"))?;
            }
        }

        Ok(JobDirs {
            work: root.join("work"),
            home: root.join("home"),
            tmp: root.join("tmp"),
            cache: root.join("cache"),
            runner: root.join("runner"),
            root: root.clone(),
        })
    })();

    if result.is_err() {
        let _ = remove_entry_at_nofollow(slot_fd.as_raw_fd(), &run_cstr, 0);
    }
    result
}

fn ensure_dir_at_nofollow(
    parent_fd: RawFd,
    name: &CStr,
    display_path: &Path,
    mode: u32,
    require_root_owned: bool,
) -> Result<OwnedFd, String> {
    let fd = match open_dir_at_nofollow(parent_fd, name) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(parent_fd, name.as_ptr(), mode as libc::mode_t) };
            if rc != 0 {
                let mk_err = io::Error::last_os_error();
                if mk_err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(format!("mkdirat {}: {mk_err}", display_path.display()));
                }
            }
            open_dir_at_nofollow(parent_fd, name)
                .map_err(|e| format!("open {}: {e}", display_path.display()))?
        }
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
            return Err(format!(
                "refusing symlink or non-directory {}",
                display_path.display()
            ));
        }
        Err(err) => return Err(format!("open {}: {err}", display_path.display())),
    };
    let st = fstat_fd(fd.as_raw_fd())
        .map_err(|err| format!("fstat {}: {err}", display_path.display()))?;
    verify_dir_stat(&st, display_path, require_root_owned, true)?;
    fchmod_fd(fd.as_raw_fd(), mode)
        .map_err(|err| format!("fchmod {}: {err}", display_path.display()))?;
    Ok(fd)
}

fn create_private_subdir_at(
    parent_fd: RawFd,
    name: &CStr,
    display_path: &Path,
) -> Result<OwnedFd, String> {
    // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
    let rc = unsafe { libc::mkdirat(parent_fd, name.as_ptr(), 0o700) };
    if rc != 0 {
        return Err(format!(
            "mkdirat {}: {}",
            display_path.display(),
            io::Error::last_os_error()
        ));
    }
    let fd = open_dir_at_nofollow(parent_fd, name)
        .map_err(|err| format!("open {}: {err}", display_path.display()))?;
    fchmod_fd(fd.as_raw_fd(), 0o700)
        .map_err(|err| format!("fchmod {}: {err}", display_path.display()))?;
    Ok(fd)
}

fn stage_runner_tree_nofollow(
    src_dir_fd: RawFd,
    dst_dir_fd: RawFd,
    display_src: &Path,
    chown_to: Option<(u32, u32)>,
    require_root_owned: bool,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err(format!(
            "runner source {} exceeds maximum staging depth {MAX_TREE_DEPTH}",
            display_src.display()
        ));
    }
    let names = read_dir_entry_names(src_dir_fd)
        .map_err(|err| format!("read runner source {}: {err}", display_src.display()))?;
    for name in names {
        let child_src = display_src.join(OsStr::from_bytes(name.as_bytes()));
        let st = fstatat_nofollow(src_dir_fd, &name)
            .map_err(|err| format!("fstatat {}: {err}", child_src.display()))?;
        let ftype = st.st_mode & libc::S_IFMT;
        let mode = mode_bits(st.st_mode);
        if mode & 0o022 != 0 || mode & 0o6000 != 0 {
            return Err(format!(
                "refusing unsafe runner source entry {} (mode {:04o})",
                child_src.display(),
                mode
            ));
        }
        if require_root_owned && st.st_uid != 0 {
            return Err(format!(
                "runner source entry {} must be owned by root (found uid {})",
                child_src.display(),
                st.st_uid
            ));
        }

        match ftype {
            libc::S_IFREG => {
                // SAFETY: `src_dir_fd` is a valid directory fd and `name` is NUL-terminated.
                let raw_in = unsafe {
                    libc::openat(
                        src_dir_fd,
                        name.as_ptr(),
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if raw_in < 0 {
                    return Err(format!(
                        "open runner source file {}: {}",
                        child_src.display(),
                        io::Error::last_os_error()
                    ));
                }
                // SAFETY: `raw_in >= 0` was just returned by `openat`.
                let mut src_file = File::from(unsafe { OwnedFd::from_raw_fd(raw_in) });
                let in_st = fstat_fd(src_file.as_raw_fd())
                    .map_err(|err| format!("fstat {}: {err}", child_src.display()))?;
                if (in_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                    return Err(format!(
                        "runner source {} changed type during staging",
                        child_src.display()
                    ));
                }
                let dst_mode = if (mode_bits(in_st.st_mode) & 0o111) != 0 {
                    0o700
                } else {
                    0o600
                };
                // SAFETY: `dst_dir_fd` is a valid directory fd, `name` is NUL-terminated, and
                // `dst_mode` is promoted to `c_uint` for variadic `openat`.
                let raw_out = unsafe {
                    libc::openat(
                        dst_dir_fd,
                        name.as_ptr(),
                        libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_WRONLY
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        dst_mode as libc::c_uint,
                    )
                };
                if raw_out < 0 {
                    return Err(format!(
                        "create staged runner file {}: {}",
                        child_src.display(),
                        io::Error::last_os_error()
                    ));
                }
                // SAFETY: `raw_out >= 0` was just returned by `openat`.
                let mut dst_file = File::from(unsafe { OwnedFd::from_raw_fd(raw_out) });
                io::copy(&mut src_file, &mut dst_file).map_err(|err| {
                    format!("copy staged runner file {}: {err}", child_src.display())
                })?;
                fchmod_fd(dst_file.as_raw_fd(), dst_mode)
                    .map_err(|err| format!("fchmod staged file {}: {err}", child_src.display()))?;
                if let Some((uid, gid)) = chown_to {
                    fchown_fd(dst_file.as_raw_fd(), uid, gid).map_err(|err| {
                        format!("fchown staged file {}: {err}", child_src.display())
                    })?;
                }
            }
            libc::S_IFDIR => {
                let sub_src = open_dir_at_nofollow(src_dir_fd, &name)
                    .map_err(|err| format!("open source dir {}: {err}", child_src.display()))?;
                let sub_dst = create_private_subdir_at(dst_dir_fd, &name, &child_src)?;
                stage_runner_tree_nofollow(
                    sub_src.as_raw_fd(),
                    sub_dst.as_raw_fd(),
                    &child_src,
                    chown_to,
                    require_root_owned,
                    depth + 1,
                )?;
                if let Some((uid, gid)) = chown_to {
                    fchown_fd(sub_dst.as_raw_fd(), uid, gid).map_err(|err| {
                        format!("fchown staged dir {}: {err}", child_src.display())
                    })?;
                }
            }
            libc::S_IFLNK => {
                return Err(format!(
                    "refusing symlink {} inside runner source bundle",
                    child_src.display()
                ));
            }
            _ => {
                return Err(format!(
                    "refusing special file {} inside runner source bundle",
                    child_src.display()
                ));
            }
        }
    }
    Ok(())
}

/// Reads all child entry names (excluding `.` and `..`) from an open directory file descriptor
/// using `dup` + `fdopendir` + `readdir`.
fn read_dir_entry_names(dir_fd: RawFd) -> io::Result<Vec<CString>> {
    // SAFETY: `dir_fd` is a valid open directory file descriptor; `dup` yields an independent fd
    // whose ownership is transferred to `fdopendir` / `closedir`.
    let dup_fd = unsafe { libc::dup(dir_fd) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dup_fd` is a valid newly duplicated directory fd; `fdopendir` takes ownership on success.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `dup_fd` and must close it.
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid non-null `DIR*` returned by `fdopendir`.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let _guard = DirGuard(dirp);

    let mut names = Vec::new();
    loop {
        // SAFETY: `dirp` is a valid open `DIR*`.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string inside `dirent`.
        let cname = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = cname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(cname.to_owned());
    }
    Ok(names)
}

/// Spawns `spec` in its own dedicated process group (`pgid == pid`) with a cleared environment
/// and piped stdio.
///
/// When `drop_privileges` is true, drops supplementary groups, GID, and UID to `spec.account`
/// inside `pre_exec` in strict `umask -> setgroups -> setgid -> setuid` order.
pub(crate) fn spawn_local_unix_runner(
    spec: &SpawnSpec,
    drop_privileges: bool,
) -> io::Result<SpawnedProcess> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.current_dir)
        .env_clear()
        .envs(&spec.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let target_uid = spec.account.uid;
    let target_gid = spec.account.gid;
    // SAFETY: The closure runs between `fork` and `exec` and calls only async-signal-safe POSIX/
    // BSD syscalls (`umask`, `setgroups`, `setgid`, `setuid`, `geteuid`, `getegid`) without
    // allocating or acquiring locks.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(0o077);
            if drop_privileges {
                set_single_group(target_gid)?;
                if libc::setgid(target_gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(target_uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::geteuid() != target_uid || libc::getegid() != target_gid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "privilege drop verification failed",
                    ));
                }
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let Ok(pgid) = i32::try_from(pid) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("spawned child pid out of i32 range"));
    };
    Ok(SpawnedProcess { child, pid, pgid })
}

/// Calls `setgroups` with `[gid]` using platform-exact count type.
///
/// # Safety
///
/// Async-signal-safe; intended for `pre_exec` while effective UID is 0.
unsafe fn set_single_group(gid: u32) -> io::Result<()> {
    let groups = [gid as libc::gid_t];
    #[cfg(target_os = "macos")]
    let rc = {
        // SAFETY: `groups` holds 1 valid `gid_t`.
        unsafe { libc::setgroups(1 as libc::c_int, groups.as_ptr()) }
    };
    #[cfg(not(target_os = "macos"))]
    let rc = {
        // SAFETY: `groups` holds 1 valid `gid_t`.
        unsafe { libc::setgroups(1 as libc::size_t, groups.as_ptr()) }
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Captures a stable per-process start timestamp token for PID-reuse detection.
pub(crate) fn local_process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let pid_i32 = libc::c_int::try_from(pid).ok()?;
        // Include unreaped zombies (XNU `PROC_PIDTBSDINFO` `arg = 1`) so a fast-exiting child
        // that enters `zombproc` immediately after `spawn_runner` still yields its exact
        // `p_start` identity.
        DarwinLibproc
            .proc_bsdinfo(pid_i32)
            .ok()
            .map(|info| info.start_time_usec)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_linux_stat(&stat).map(|parsed| parsed.starttime)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Sends `signal` to Unix process group `-pgid`.
pub(crate) fn signal_local_pgid(pgid: i32, signal: ProcessSignal) -> Result<SignalOutcome, String> {
    if pgid <= 1 {
        return Err(format!("refusing to signal invalid process group {pgid}"));
    }
    let sig = match signal {
        ProcessSignal::Terminate => libc::SIGTERM,
        ProcessSignal::Kill => libc::SIGKILL,
    };
    // SAFETY: `kill` takes plain integers and `pgid > 1` so `-pgid` targets only that group.
    let rc = unsafe { libc::kill(-pgid, sig) };
    if rc == 0 {
        return Ok(SignalOutcome::Delivered);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(SignalOutcome::AlreadyGone);
    }
    Err(format!("kill(-{pgid}, {sig}) failed: {err}"))
}

/// Inspects non-zombie members of `pgid` while `leader_pid` is still unreaped (pinning `pgid`).
pub(crate) fn inspect_local_pgid_live(
    pgid: i32,
    leader_pid: u32,
    expected_uid: u32,
) -> ProcessGroupState {
    if pgid <= 1 {
        return ProcessGroupState::Uncertain(format!("invalid process group {pgid}"));
    }
    #[cfg(target_os = "macos")]
    {
        inspect_macos_pgid_owners(pgid, expected_uid, Some(leader_pid), None)
    }
    #[cfg(target_os = "linux")]
    {
        inspect_linux_pgid_owners(pgid, expected_uid, Some(leader_pid), None)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (leader_pid, expected_uid);
        ProcessGroupState::Uncertain("unsupported OS for process-group owner inspection".into())
    }
}

/// Inspects process group `pgid` and verifies ownership against `expected_uid` (and rejects
/// recycled leader PIDs when `expected_leader` is supplied).
pub(crate) fn inspect_local_pgid(
    pgid: i32,
    expected_uid: u32,
    expected_leader: Option<(u32, u64)>,
) -> ProcessGroupState {
    if pgid <= 1 {
        return ProcessGroupState::Uncertain(format!("invalid process group {pgid}"));
    }

    #[cfg(target_os = "macos")]
    {
        // Per Apple XNU `bsd/kern/kern_sig.c:killpg1` + `libsyscall/wrappers/kill.c`
        // (`__DARWIN_UNIX03` passes `posix = 1`), `kill(-pgid, 0)` filters out `p->p_stat == SZOMB`
        // and returns `EPERM` (not `0` or `ESRCH`) when a process group contains only zombies,
        // even for zombies owned by our UID/root. Inspect via `libproc` directly (which queries
        // both `allproc` and `zombproc` and still requires `kill(-pgid, 0) == ESRCH` to declare
        // absence when no members are verified).
        inspect_macos_pgid_owners(pgid, expected_uid, None, expected_leader)
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `kill(-pgid, 0)` probes process-group existence without delivering a signal.
        let rc = unsafe { libc::kill(-pgid, 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ESRCH) => ProcessGroupState::Absent,
                Some(libc::EPERM) => ProcessGroupState::Uncertain(format!(
                    "process group {pgid} exists but belongs to another user (EPERM)"
                )),
                _ => ProcessGroupState::Uncertain(format!("kill(-{pgid}, 0) failed: {err}")),
            };
        }
        inspect_linux_pgid_owners(pgid, expected_uid, None, expected_leader)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (expected_uid, expected_leader);
        ProcessGroupState::Uncertain("unsupported OS for process-group owner inspection".into())
    }
}

/// Scans all host processes to positively determine whether any process owned by `expected_uid`
/// exists outside `allowed_pgids`.
pub(crate) fn inspect_local_runner_processes(
    expected_uid: u32,
    allowed_pgids: &[i32],
) -> RunnerProcessesState {
    #[cfg(target_os = "macos")]
    {
        inspect_macos_runner_processes(expected_uid, allowed_pgids)
    }
    #[cfg(target_os = "linux")]
    {
        inspect_linux_runner_processes(expected_uid, allowed_pgids)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (expected_uid, allowed_pgids);
        RunnerProcessesState::Uncertain("unsupported OS for host-wide runner process scan".into())
    }
}

/// Apple XNU `SZOMB` process status (`pbi_status == 5`, awaiting collection by parent).
pub(crate) const MACOS_SZOMB: u32 = 5;

#[cfg(target_os = "macos")]
const _: () = assert!(MACOS_SZOMB == libc::SZOMB);

/// Upper bound on PID buffer capacity for Darwin `libproc` scans (4 MiB; well below `i32::MAX`).
pub(crate) const LIBPROC_MAX_PIDS: usize = 1_048_576;

/// Bounded buffer-sizing and retry policy for Darwin `proc_listpgrppids` / `proc_listallpids`.
///
/// Per Apple XNU `libsyscall/wrappers/libproc/libproc.c` (`xnu-12377.1.9`,
/// `apple-oss-distributions/xnu` commit `f6217f891ac0bb64f3d375211650a4c1ff8ca1ea`), both
/// `proc_listpgrppids` and `proc_listallpids` divide `proc_listpids(...)` (bytes) by
/// `sizeof(int)` and therefore return a **PID count** (never a byte count), while taking
/// `buffersize` in **bytes**. Moreover, `proc_listpids` maps kernel `__proc_info == -1` errors
/// to return `0` (with `errno` set), and `bsd/kern/proc_info.c` silently stops filling at
/// `min(nprocs + 20, buffersize / sizeof(int))`, so `filled >= buf.len()` indicates possible
/// truncation and must trigger a bounded retry or fail closed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LibprocLimits {
    pub(crate) min_cap: usize,
    pub(crate) headroom: usize,
    pub(crate) max_pids: usize,
    pub(crate) max_attempts: usize,
}

impl LibprocLimits {
    pub(crate) const fn pgrp_default() -> Self {
        Self {
            min_cap: 32,
            headroom: 64,
            max_pids: LIBPROC_MAX_PIDS,
            max_attempts: 5,
        }
    }

    pub(crate) const fn all_default() -> Self {
        Self {
            min_cap: 128,
            headroom: 64,
            max_pids: LIBPROC_MAX_PIDS,
            max_attempts: 5,
        }
    }
}

/// Decoded subset of Darwin `libc::proc_bsdinfo` used for ownership and PID-reuse verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacosBsdInfo {
    pub(crate) pid: u32,
    pub(crate) pgid: u32,
    pub(crate) uid: u32,
    pub(crate) ruid: u32,
    pub(crate) svuid: u32,
    pub(crate) status: u32,
    pub(crate) start_time_usec: u64,
}

/// Failure outcome from `proc_pidinfo(PROC_PIDTBSDINFO)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MacosPidInfoError {
    /// Process vanished concurrently (`got <= 0` and `errno == ESRCH`).
    NotFound,
    /// Permission failure, short read, or unexpected kernel error (must fail closed).
    Failed(String),
}

/// Abstracted Darwin `libproc` + `kill(-pgid, 0)` operations so the exact macOS parsing, unit
/// handling, bounded retry, zombie handling, and overflow logic runs under offline Linux tests.
pub(crate) trait MacosProcOps {
    /// Calls `proc_listpgrppids(pgid, buf, buffersize_bytes)` and returns `(pid_count_or_0_or_neg, errno)`.
    fn proc_listpgrppids(&self, pgid: i32, buf: Option<&mut [i32]>) -> (i32, i32);

    /// Calls `proc_listallpids(buf, buffersize_bytes)` and returns `(pid_count_or_0_or_neg, errno)`.
    fn proc_listallpids(&self, buf: Option<&mut [i32]>) -> (i32, i32);

    /// Reads `PROC_PIDTBSDINFO` for `pid`.
    fn proc_bsdinfo(&self, pid: i32) -> Result<MacosBsdInfo, MacosPidInfoError>;

    /// Probes process-group existence via `kill(-pgid, 0)`. Returns `Err(errno)` on failure.
    fn kill_pgrp_zero(&self, pgid: i32) -> Result<(), i32>;
}

/// Clears thread-local `errno` before Darwin `libproc` calls that map kernel `-1` errors to `0`,
/// preventing a stale `errno` (such as a leftover `ESRCH`) from being misattributed to this call.
#[cfg(target_os = "macos")]
fn clear_errno() {
    // SAFETY: `__error()` returns a valid non-null thread-local pointer to `errno` on Darwin.
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(target_os = "macos")]
struct DarwinLibproc;

#[cfg(target_os = "macos")]
impl MacosProcOps for DarwinLibproc {
    fn proc_listpgrppids(&self, pgid: i32, buf: Option<&mut [i32]>) -> (i32, i32) {
        match buf {
            None => {
                clear_errno();
                // SAFETY: null buffer with size 0 queries the PID count estimate from `libproc`.
                let ret = unsafe { libc::proc_listpgrppids(pgid, ptr::null_mut(), 0) };
                let err = if ret <= 0 {
                    io::Error::last_os_error().raw_os_error().unwrap_or(0)
                } else {
                    0
                };
                (ret, err)
            }
            Some(slice) => {
                let Some(buf_bytes) = slice
                    .len()
                    .checked_mul(std::mem::size_of::<libc::pid_t>())
                    .and_then(|bytes| libc::c_int::try_from(bytes).ok())
                else {
                    return (-1, libc::EOVERFLOW);
                };
                clear_errno();
                // SAFETY: `slice` holds `slice.len()` writable `pid_t` (`i32`) elements matching
                // `buf_bytes`.
                let ret = unsafe {
                    libc::proc_listpgrppids(
                        pgid,
                        slice.as_mut_ptr().cast::<libc::c_void>(),
                        buf_bytes,
                    )
                };
                let err = if ret <= 0 {
                    io::Error::last_os_error().raw_os_error().unwrap_or(0)
                } else {
                    0
                };
                (ret, err)
            }
        }
    }

    fn proc_listallpids(&self, buf: Option<&mut [i32]>) -> (i32, i32) {
        match buf {
            None => {
                clear_errno();
                // SAFETY: null buffer with size 0 queries the PID count estimate from `libproc`.
                let ret = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
                let err = if ret <= 0 {
                    io::Error::last_os_error().raw_os_error().unwrap_or(0)
                } else {
                    0
                };
                (ret, err)
            }
            Some(slice) => {
                let Some(buf_bytes) = slice
                    .len()
                    .checked_mul(std::mem::size_of::<libc::pid_t>())
                    .and_then(|bytes| libc::c_int::try_from(bytes).ok())
                else {
                    return (-1, libc::EOVERFLOW);
                };
                clear_errno();
                // SAFETY: `slice` holds `slice.len()` writable `pid_t` (`i32`) elements matching
                // `buf_bytes`.
                let ret = unsafe {
                    libc::proc_listallpids(slice.as_mut_ptr().cast::<libc::c_void>(), buf_bytes)
                };
                let err = if ret <= 0 {
                    io::Error::last_os_error().raw_os_error().unwrap_or(0)
                } else {
                    0
                };
                (ret, err)
            }
        }
    }

    fn proc_bsdinfo(&self, pid: i32) -> Result<MacosBsdInfo, MacosPidInfoError> {
        let info_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .map_err(|_| MacosPidInfoError::Failed("proc_bsdinfo size overflow".into()))?;
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        clear_errno();
        // Per Apple XNU `bsd/kern/proc_info.c:proc_pidinfo`, passing non-zero `arg = 1` sets
        // `findzomb = 1` so `PROC_PIDTBSDINFO` falls back to `proc_find_zombref(pid)` for
        // exiting/zombie processes in `zombproc` instead of returning `ESRCH`.
        // SAFETY: `info` has size `info_size` matching `PROC_PIDTBSDINFO`.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                1,
                info.as_mut_ptr().cast::<libc::c_void>(),
                info_size,
            )
        };
        if got <= 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Err(MacosPidInfoError::NotFound);
            }
            return Err(MacosPidInfoError::Failed(format!(
                "proc_pidinfo({pid}) failed ({got}/{info_size}): {err}"
            )));
        }
        if got < info_size {
            return Err(MacosPidInfoError::Failed(format!(
                "proc_pidinfo({pid}) short read ({got}/{info_size})"
            )));
        }
        // SAFETY: `proc_pidinfo` wrote a full `proc_bsdinfo` (`got >= info_size`).
        let info = unsafe { info.assume_init() };
        Ok(MacosBsdInfo {
            pid: info.pbi_pid,
            pgid: info.pbi_pgid,
            uid: info.pbi_uid,
            ruid: info.pbi_ruid,
            svuid: info.pbi_svuid,
            status: info.pbi_status,
            start_time_usec: info
                .pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        })
    }

    fn kill_pgrp_zero(&self, pgid: i32) -> Result<(), i32> {
        // SAFETY: `kill(-pgid, 0)` probes existence only without delivering a signal.
        let rc = unsafe { libc::kill(-pgid, 0) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
        }
    }
}

enum ListPidsOutcome {
    Pids(Vec<i32>),
    EmptyOrError { retval: i32, errno: i32 },
    Uncertain(String),
}

fn checked_pid_buffer_bytes(cap: usize) -> Option<i32> {
    cap.checked_mul(std::mem::size_of::<i32>())
        .and_then(|bytes| i32::try_from(bytes).ok())
}

fn list_pids_bounded(
    op_name: &str,
    limits: LibprocLimits,
    mut probe: impl FnMut() -> (i32, i32),
    mut fill: impl FnMut(&mut [i32]) -> (i32, i32),
) -> ListPidsOutcome {
    if limits.max_attempts == 0 || limits.max_pids == 0 {
        return ListPidsOutcome::Uncertain(format!("{op_name} configured with zero retry/cap"));
    }
    let (probe_count, probe_errno) = probe();
    if probe_count <= 0 {
        return ListPidsOutcome::EmptyOrError {
            retval: probe_count,
            errno: probe_errno,
        };
    }
    let Ok(probe_usize) = usize::try_from(probe_count) else {
        return ListPidsOutcome::Uncertain(format!(
            "{op_name} probe count {probe_count} out of usize range"
        ));
    };
    if probe_usize >= limits.max_pids {
        return ListPidsOutcome::Uncertain(format!(
            "{op_name} probe count {probe_usize} meets or exceeds maximum safe buffer limit {}",
            limits.max_pids
        ));
    }
    let Some(with_headroom) = probe_usize.checked_add(limits.headroom) else {
        return ListPidsOutcome::Uncertain(format!(
            "{op_name} buffer capacity overflow (probe={probe_usize}, headroom={})",
            limits.headroom
        ));
    };
    let mut cap = with_headroom.max(limits.min_cap).min(limits.max_pids);
    if checked_pid_buffer_bytes(cap).is_none() {
        return ListPidsOutcome::Uncertain(format!(
            "{op_name} initial buffer byte size overflow for {cap} PIDs"
        ));
    }

    for attempt in 0..limits.max_attempts {
        if checked_pid_buffer_bytes(cap).is_none() {
            return ListPidsOutcome::Uncertain(format!(
                "{op_name} buffer byte size overflow for {cap} PIDs"
            ));
        }
        let mut pids = vec![0_i32; cap];
        let (filled, errno) = fill(&mut pids);
        if filled <= 0 {
            return ListPidsOutcome::EmptyOrError {
                retval: filled,
                errno,
            };
        }
        let Ok(found) = usize::try_from(filled) else {
            return ListPidsOutcome::Uncertain(format!(
                "{op_name} returned invalid PID count {filled}"
            ));
        };
        if found >= pids.len() {
            // Buffer was completely filled (or over-reported); kernel `proc_listpids` silently
            // truncates at `buffersize / sizeof(int)`, so retry with a larger buffer up to the
            // configured bound, or fail closed.
            if attempt + 1 < limits.max_attempts && cap < limits.max_pids {
                let next_cap = cap.saturating_mul(2).min(limits.max_pids);
                if next_cap > cap && checked_pid_buffer_bytes(next_cap).is_some() {
                    cap = next_cap;
                    continue;
                }
            }
            return ListPidsOutcome::Uncertain(format!(
                "{op_name} buffer full/truncated ({found} >= {cap} PIDs) after {} attempt(s)",
                attempt + 1
            ));
        }
        pids.truncate(found);
        return ListPidsOutcome::Pids(pids);
    }

    ListPidsOutcome::Uncertain(format!(
        "{op_name} exhausted {} bounded buffer retries",
        limits.max_attempts
    ))
}

#[cfg(target_os = "macos")]
fn inspect_macos_pgid_owners(
    pgid: i32,
    expected_uid: u32,
    ignore_zombie_leader: Option<u32>,
    expected_leader: Option<(u32, u64)>,
) -> ProcessGroupState {
    inspect_macos_pgid_owners_with(
        &DarwinLibproc,
        pgid,
        expected_uid,
        ignore_zombie_leader,
        expected_leader,
        LibprocLimits::pgrp_default(),
    )
}

pub(crate) fn inspect_macos_pgid_owners_with<O: MacosProcOps>(
    ops: &O,
    pgid: i32,
    expected_uid: u32,
    ignore_zombie_leader: Option<u32>,
    expected_leader: Option<(u32, u64)>,
    limits: LibprocLimits,
) -> ProcessGroupState {
    if pgid <= 1 {
        return ProcessGroupState::Uncertain(format!("invalid process group {pgid}"));
    }
    let Ok(pgid_u32) = u32::try_from(pgid) else {
        return ProcessGroupState::Uncertain(format!("invalid process group {pgid}"));
    };
    let pids = match list_pids_bounded(
        "proc_listpgrppids",
        limits,
        || ops.proc_listpgrppids(pgid, None),
        |buf| ops.proc_listpgrppids(pgid, Some(buf)),
    ) {
        ListPidsOutcome::Pids(pids) => pids,
        ListPidsOutcome::EmptyOrError { retval, errno } => {
            if ops.kill_pgrp_zero(pgid) == Err(libc::ESRCH) {
                return ProcessGroupState::Absent;
            }
            return ProcessGroupState::Uncertain(format!(
                "proc_listpgrppids({pgid}) returned {retval} (errno {errno}) while process group still present"
            ));
        }
        ListPidsOutcome::Uncertain(detail) => return ProcessGroupState::Uncertain(detail),
    };

    let mut verified_live = 0_usize;
    let mut verified_other_zombies = 0_usize;
    let mut saw_zombie_leader = false;
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        let info = match ops.proc_bsdinfo(pid) {
            Ok(info) => info,
            Err(MacosPidInfoError::NotFound) => continue,
            Err(MacosPidInfoError::Failed(detail)) => {
                return ProcessGroupState::Uncertain(detail);
            }
        };
        if info.pgid != pgid_u32 {
            continue;
        }
        if info.uid != expected_uid || info.ruid != expected_uid || info.svuid != expected_uid {
            return ProcessGroupState::Uncertain(format!(
                "pid {pid} in pgid {pgid} is owned by uid {}, expected {expected_uid}",
                info.uid
            ));
        }
        if let Some((lpid, lstart)) = expected_leader
            && info.pid == lpid
            && info.start_time_usec != lstart
        {
            return ProcessGroupState::Uncertain(format!(
                "leader pid {lpid} in pgid {pgid} was recycled (start_time {} != {lstart})",
                info.start_time_usec
            ));
        }
        if info.status == MACOS_SZOMB {
            if ignore_zombie_leader == Some(info.pid) {
                saw_zombie_leader = true;
            } else {
                verified_other_zombies += 1;
            }
            continue;
        }
        verified_live += 1;
    }
    if verified_live > 0 {
        return ProcessGroupState::OwnedAlive;
    }
    if verified_other_zombies > 0 {
        return ProcessGroupState::OwnedZombieOnly;
    }
    if saw_zombie_leader {
        return ProcessGroupState::Absent;
    }
    if ops.kill_pgrp_zero(pgid) == Err(libc::ESRCH) {
        ProcessGroupState::Absent
    } else {
        ProcessGroupState::Uncertain(format!(
            "process group {pgid} present but no member ownership could be verified"
        ))
    }
}

#[cfg(target_os = "macos")]
fn inspect_macos_runner_processes(
    expected_uid: u32,
    allowed_pgids: &[i32],
) -> RunnerProcessesState {
    inspect_macos_runner_processes_with(
        &DarwinLibproc,
        expected_uid,
        allowed_pgids,
        LibprocLimits::all_default(),
    )
}

pub(crate) fn inspect_macos_runner_processes_with<O: MacosProcOps>(
    ops: &O,
    expected_uid: u32,
    allowed_pgids: &[i32],
    limits: LibprocLimits,
) -> RunnerProcessesState {
    let pids = match list_pids_bounded(
        "proc_listallpids",
        limits,
        || ops.proc_listallpids(None),
        |buf| ops.proc_listallpids(Some(buf)),
    ) {
        ListPidsOutcome::Pids(pids) => pids,
        ListPidsOutcome::EmptyOrError { retval, errno } => {
            // `proc_listpids` converts kernel `-1` errors to `0`, and a live host always has at
            // least the controller process itself, so `<= 0` must always fail closed.
            return RunnerProcessesState::Uncertain(format!(
                "proc_listallpids returned {retval} (errno {errno})"
            ));
        }
        ListPidsOutcome::Uncertain(detail) => return RunnerProcessesState::Uncertain(detail),
    };

    for pid in pids {
        if pid <= 0 {
            continue;
        }
        let info = match ops.proc_bsdinfo(pid) {
            Ok(info) => info,
            Err(MacosPidInfoError::NotFound) => continue,
            Err(MacosPidInfoError::Failed(detail)) => {
                return RunnerProcessesState::Uncertain(detail);
            }
        };
        if info.uid == expected_uid || info.ruid == expected_uid || info.svuid == expected_uid {
            let accounted = i32::try_from(info.pgid)
                .ok()
                .is_some_and(|pg| pg > 1 && allowed_pgids.contains(&pg));
            if !accounted {
                return RunnerProcessesState::SomeAlive;
            }
        }
    }
    RunnerProcessesState::None
}

#[cfg(target_os = "linux")]
struct LinuxStat {
    state: char,
    pgrp: i32,
    starttime: u64,
}

#[cfg(target_os = "linux")]
fn inspect_linux_pgid_owners(
    pgid: i32,
    expected_uid: u32,
    ignore_zombie_leader: Option<u32>,
    expected_leader: Option<(u32, u64)>,
) -> ProcessGroupState {
    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcessGroupState::Uncertain("cannot read /proc".into());
    };
    let mut verified_live = 0_usize;
    let mut verified_other_zombies = 0_usize;
    let mut saw_zombie_leader = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid_u32) = name_str.parse::<u32>() else {
            continue;
        };
        let proc_dir = entry.path();
        let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(parsed) = parse_linux_stat(&stat) else {
            continue;
        };
        if parsed.pgrp != pgid {
            continue;
        }
        let status = match fs::read_to_string(proc_dir.join("status")) {
            Ok(status) => status,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return ProcessGroupState::Uncertain(format!(
                    "cannot read /proc/{name_str}/status for pgid {pgid}: {err}"
                ));
            }
        };
        let Some((ruid, euid, suid)) = parse_linux_status_uids(&status) else {
            return ProcessGroupState::Uncertain(format!(
                "cannot parse Uid for pid {name_str} in pgid {pgid}"
            ));
        };
        if ruid != expected_uid || euid != expected_uid || suid != expected_uid {
            return ProcessGroupState::Uncertain(format!(
                "pid {name_str} in pgid {pgid} has uid ({ruid},{euid},{suid}), expected {expected_uid}"
            ));
        }
        if let Some((lpid, lstart)) = expected_leader
            && pid_u32 == lpid
            && parsed.starttime != lstart
        {
            return ProcessGroupState::Uncertain(format!(
                "leader pid {lpid} in pgid {pgid} was recycled (starttime {} != {lstart})",
                parsed.starttime
            ));
        }
        if parsed.state == 'Z' {
            if ignore_zombie_leader == Some(pid_u32) {
                saw_zombie_leader = true;
            } else {
                verified_other_zombies += 1;
            }
            continue;
        }
        verified_live += 1;
    }
    if verified_live > 0 {
        return ProcessGroupState::OwnedAlive;
    }
    if verified_other_zombies > 0 {
        return ProcessGroupState::OwnedZombieOnly;
    }
    if saw_zombie_leader {
        return ProcessGroupState::Absent;
    }
    // Re-check `kill(-pgid, 0)` in case the process exited while scanning `/proc`.
    // SAFETY: `kill(-pgid, 0)` probes existence only.
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        ProcessGroupState::Absent
    } else {
        ProcessGroupState::Uncertain(format!(
            "process group {pgid} present but no member ownership could be verified"
        ))
    }
}

#[cfg(target_os = "linux")]
fn inspect_linux_runner_processes(
    expected_uid: u32,
    allowed_pgids: &[i32],
) -> RunnerProcessesState {
    let Ok(entries) = fs::read_dir("/proc") else {
        return RunnerProcessesState::Uncertain("cannot read /proc".into());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let status = match fs::read_to_string(proc_dir.join("status")) {
            Ok(status) => status,
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || err.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            Err(err) => {
                return RunnerProcessesState::Uncertain(format!(
                    "cannot read /proc/{name_str}/status: {err}"
                ));
            }
        };
        let Some((ruid, euid, suid)) = parse_linux_status_uids(&status) else {
            return RunnerProcessesState::Uncertain(format!("cannot parse Uid for pid {name_str}"));
        };
        if ruid == expected_uid || euid == expected_uid || suid == expected_uid {
            if allowed_pgids.is_empty() {
                return RunnerProcessesState::SomeAlive;
            }
            let stat = match fs::read_to_string(proc_dir.join("stat")) {
                Ok(stat) => stat,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.raw_os_error() == Some(libc::ESRCH) =>
                {
                    continue;
                }
                Err(err) => {
                    return RunnerProcessesState::Uncertain(format!(
                        "cannot read /proc/{name_str}/stat: {err}"
                    ));
                }
            };
            let Some(parsed) = parse_linux_stat(&stat) else {
                return RunnerProcessesState::Uncertain(format!(
                    "cannot parse /proc/{name_str}/stat"
                ));
            };
            if parsed.pgrp <= 1 || !allowed_pgids.contains(&parsed.pgrp) {
                return RunnerProcessesState::SomeAlive;
            }
        }
    }
    RunnerProcessesState::None
}

#[cfg(target_os = "linux")]
fn parse_linux_stat(stat: &str) -> Option<LinuxStat> {
    // Format: `<pid> (<comm>) <state> <ppid> <pgrp> ... <starttime>` (`comm` may contain spaces/parens).
    // After `)`, 0-indexed fields are: 0=state(3), 1=ppid(4), 2=pgrp(5), ..., 19=starttime(22).
    let close = stat.rfind(')')?;
    let after = stat.get(close + 1..)?.trim_start();
    let mut fields = after.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    let starttime = fields.nth(16)?.parse::<u64>().ok()?;
    Some(LinuxStat {
        state,
        pgrp,
        starttime,
    })
}

#[cfg(target_os = "linux")]
fn parse_linux_status_uids(status: &str) -> Option<(u32, u32, u32)> {
    let line = status.lines().find(|l| l.starts_with("Uid:"))?;
    let mut nums = line.strip_prefix("Uid:")?.split_ascii_whitespace();
    let ruid = nums.next()?.parse::<u32>().ok()?;
    let euid = nums.next()?.parse::<u32>().ok()?;
    let suid = nums.next()?.parse::<u32>().ok()?;
    Some((ruid, euid, suid))
}

/// Recursively removes `path` using descriptor-relative `O_NOFOLLOW` operations (`openat`,
/// `fchmod`, `fdopendir`, `fstatat(AT_SYMLINK_NOFOLLOW)`, `unlinkat`). Never follows symlinks in
/// ancestors or inside the directory tree, and never calls path-based `chmod` or `remove_dir_all`.
pub(crate) fn remove_local_job_dir(path: &Path, require_root_owned: bool) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("job dir {} must be absolute", path.display()));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("job dir {} has no parent", path.display()))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| format!("job dir {} has no leaf name", path.display()))?;
    let leaf_cstr = os_str_to_cstring(leaf)?;

    let Some(parent_fd) = open_verified_dir_chain_opt(parent, require_root_owned, false)? else {
        return Ok(());
    };
    remove_entry_at_nofollow(parent_fd.as_raw_fd(), &leaf_cstr, 0)
        .map_err(|err| format!("remove {}: {err}", path.display()))
}

fn remove_entry_at_nofollow(parent_fd: RawFd, name: &CStr, depth: usize) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err(format!("directory nesting exceeds limit {MAX_TREE_DEPTH}"));
    }
    let st = match fstatat_nofollow(parent_fd, name) {
        Ok(st) => st,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("fstatat {:?}: {err}", name)),
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(format!("unlinkat {:?}: {err}", name));
            }
        }
        return Ok(());
    }

    let dir_fd = match open_dir_at_nofollow(parent_fd, name) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
            // Entry was swapped to a symlink or non-directory concurrently; unlink without following.
            // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
            let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), 0) };
            if rc != 0 {
                let uerr = io::Error::last_os_error();
                if uerr.kind() != io::ErrorKind::NotFound {
                    return Err(format!("unlinkat raced entry {:?}: {uerr}", name));
                }
            }
            return Ok(());
        }
        Err(err) => return Err(format!("openat {:?}: {err}", name)),
    };

    // Make the already-opened directory fd owner-rwx (never by path) so read-only subtrees
    // (such as Go/Cargo module caches) can be listed and unlinked safely.
    let _ = fchmod_fd(dir_fd.as_raw_fd(), 0o700);
    let entries = read_dir_entry_names(dir_fd.as_raw_fd())
        .map_err(|err| format!("readdir {:?}: {err}", name))?;
    for child in entries {
        remove_entry_at_nofollow(dir_fd.as_raw_fd(), &child, depth + 1)?;
    }
    drop(dir_fd);

    // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::NotFound {
            return Err(format!("unlinkat(AT_REMOVEDIR) {:?}: {err}", name));
        }
    }
    Ok(())
}

/// Returns whether `path` exists on disk without following symlinks in ancestors or leaf.
pub(crate) fn local_path_exists(path: &Path, require_root_owned: bool) -> Result<bool, String> {
    if !path.is_absolute() {
        return Err(format!("path {} must be absolute", path.display()));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("path {} has no parent", path.display()))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| format!("path {} has no leaf name", path.display()))?;
    let leaf_cstr = os_str_to_cstring(leaf)?;

    let Some(parent_fd) = open_verified_dir_chain_opt(parent, require_root_owned, false)? else {
        return Ok(false);
    };
    match fstatat_nofollow(parent_fd.as_raw_fd(), &leaf_cstr) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("fstatat {}: {err}", path.display())),
    }
}

/// Returns whether `jobs_root/<slot>` is absent or contains zero entries (without following
/// symlinks).
pub(crate) fn local_slot_dir_is_empty(
    jobs_root: &Path,
    slot: SlotId,
    require_root_owned: bool,
) -> Result<bool, String> {
    let slot_dir = jobs_root.join(slot.label());
    let Some(fd) = open_verified_dir_chain_opt(&slot_dir, require_root_owned, false)? else {
        return Ok(true);
    };
    let entries = read_dir_entry_names(fd.as_raw_fd())
        .map_err(|err| format!("read slot dir {}: {err}", slot_dir.display()))?;
    Ok(entries.is_empty())
}

/// Recursively restores owner `0700` permissions on real directories inside `root` strictly via
/// descriptor-relative `O_NOFOLLOW` traversal so panic-time `TempDir` cleanup never hits
/// `EACCES` on read-only fixtures (such as `0500` `external-sentinel/`, `work/ro-sub/`, or
/// `slots/`) and never follows or modifies symlink targets.
#[cfg(test)]
pub(crate) fn restore_writable_tree_nofollow(root: &Path) {
    let Ok(cpath) = CString::new(root.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `cpath` is a NUL-terminated path; `O_NOFOLLOW | O_DIRECTORY` refuses symlinks.
    let raw_fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return;
    }
    // SAFETY: `raw_fd >= 0` was just opened by `open`.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    restore_writable_dir_fd_nofollow(dir_fd.as_raw_fd(), 0);
}

#[cfg(test)]
fn restore_writable_dir_fd_nofollow(dir_fd: RawFd, depth: usize) {
    if depth > MAX_TREE_DEPTH {
        return;
    }
    let _ = fchmod_fd(dir_fd, 0o700);
    let Ok(entries) = read_dir_entry_names(dir_fd) else {
        return;
    };
    for name in entries {
        let Ok(st) = fstatat_nofollow(dir_fd, &name) else {
            continue;
        };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            continue;
        }
        if let Ok(sub_fd) = open_dir_at_nofollow(dir_fd, &name) {
            restore_writable_dir_fd_nofollow(sub_fd.as_raw_fd(), depth + 1);
        }
    }
}

/// Checks whether a canonical process working directory `path` lies at or beneath any of `roots`
/// on a path-component boundary (so `/tmp/jobs` matches `/tmp/jobs/slot-0` but not `/tmp/jobs2`).
#[cfg(test)]
pub(crate) fn macos_path_within_roots(path: &[u8], roots: &[Vec<u8>]) -> bool {
    roots.iter().any(|root| {
        let trimmed = root.strip_suffix(b"/").unwrap_or(root.as_slice());
        !trimmed.is_empty()
            && (path == trimmed
                || (path.starts_with(trimmed) && path.get(trimmed.len()) == Some(&b'/')))
    })
}

/// Parses an Apple XNU `KERN_PROCARGS2` buffer (`argc`, `exec_path`, alignment NULs, `argc`
/// NUL-terminated `argv` entries, then NUL-terminated `envp` entries) and returns whether any
/// `envp` entry begins with one of `env_prefixes`.
#[cfg(test)]
pub(crate) fn parse_macos_procargs2_env_matches(buf: &[u8], env_prefixes: &[Vec<u8>]) -> bool {
    let argc_len = std::mem::size_of::<libc::c_int>();
    let Some(argc_bytes) = buf.get(..argc_len) else {
        return false;
    };
    let Ok(argc_arr): Result<[u8; std::mem::size_of::<libc::c_int>()], _> = argc_bytes.try_into()
    else {
        return false;
    };
    let argc_raw = libc::c_int::from_ne_bytes(argc_arr);
    let Ok(argc) = usize::try_from(argc_raw) else {
        return false;
    };

    let mut pos = argc_len;
    // Skip `exec_path` up to its NUL terminator, then any alignment NUL padding.
    let Some(exec_nul) = buf.get(pos..).and_then(|s| s.iter().position(|&b| b == 0)) else {
        return false;
    };
    pos += exec_nul + 1;
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }

    // Skip `argc` NUL-terminated `argv` strings.
    for _ in 0..argc {
        let Some(arg_nul) = buf.get(pos..).and_then(|s| s.iter().position(|&b| b == 0)) else {
            return false;
        };
        pos += arg_nul + 1;
    }

    // Remaining NUL-terminated entries (if not omitted by XNU `cs_restricted`) are `envp`.
    let Some(env_region) = buf.get(pos..) else {
        return false;
    };
    for entry in env_region.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        if env_prefixes
            .iter()
            .any(|prefix| entry.starts_with(prefix.as_slice()))
        {
            return true;
        }
    }
    false
}

/// Scans real local macOS processes owned by the current test user and scoped to `jobs_roots`
/// (matched via SIP-immune `PROC_PIDVNODEPATHINFO` cwd OR `KERN_PROCARGS2` `ORBIT_CI_WORK_DIR=`)
/// whose PGID is outside `allowed_pgids`.
#[cfg(all(test, target_os = "macos"))]
pub(crate) fn inspect_macos_test_scoped_processes(
    jobs_roots: &std::collections::HashSet<PathBuf>,
    allowed_pgids: &[i32],
) -> RunnerProcessesState {
    // Per Apple XNU `bsd/sys/proc_info.h`: `PROC_UID_ONLY == 4`.
    const PROC_UID_ONLY: u32 = 4;

    if jobs_roots.is_empty() {
        return RunnerProcessesState::None;
    }
    let my_uid = effective_uid();
    let self_pid = std::process::id();
    let root_paths: Vec<Vec<u8>> = jobs_roots
        .iter()
        .map(|root| root.as_os_str().as_bytes().to_vec())
        .collect();
    let env_markers: Vec<Vec<u8>> = jobs_roots
        .iter()
        .map(|root| format!("ORBIT_CI_WORK_DIR={}/", root.display()).into_bytes())
        .collect();

    let list_uid_pids = |buf: Option<&mut [i32]>| -> (i32, i32) {
        let pid_size = std::mem::size_of::<libc::pid_t>();
        let (ptr_arg, bytes_arg) = match buf {
            None => (ptr::null_mut(), 0),
            Some(slice) => {
                let Some(buf_bytes) = slice
                    .len()
                    .checked_mul(pid_size)
                    .and_then(|bytes| libc::c_int::try_from(bytes).ok())
                else {
                    return (-1, libc::EOVERFLOW);
                };
                (slice.as_mut_ptr().cast::<libc::c_void>(), buf_bytes)
            }
        };
        clear_errno();
        // SAFETY: `proc_listpids` writes at most `bytes_arg` bytes into `ptr_arg` and returns a
        // byte count (unlike `proc_listallpids`, which divides by `sizeof(int)`).
        let bytes_ret = unsafe { libc::proc_listpids(PROC_UID_ONLY, my_uid, ptr_arg, bytes_arg) };
        if bytes_ret <= 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return (bytes_ret, err);
        }
        let pid_size_i32 = libc::c_int::try_from(pid_size).unwrap_or(4);
        (bytes_ret / pid_size_i32, 0)
    };

    let pids = match list_pids_bounded(
        "proc_listpids(PROC_UID_ONLY)",
        LibprocLimits::all_default(),
        || list_uid_pids(None),
        |buf| list_uid_pids(Some(buf)),
    ) {
        ListPidsOutcome::Pids(pids) => pids,
        ListPidsOutcome::EmptyOrError { retval, errno } => {
            return RunnerProcessesState::Uncertain(format!(
                "proc_listpids(PROC_UID_ONLY, {my_uid}) returned {retval} (errno {errno})"
            ));
        }
        ListPidsOutcome::Uncertain(detail) => return RunnerProcessesState::Uncertain(detail),
    };

    for pid in pids {
        if pid <= 0 || u32::try_from(pid).ok() == Some(self_pid) {
            continue;
        }
        let Some((pgid, status)) = macos_pid_short_pgid_status(pid) else {
            continue;
        };
        if status == MACOS_SZOMB {
            continue;
        }
        let belongs_to_test = macos_pid_cwd_within_roots(pid, &root_paths)
            || macos_pid_env_matches(pid, &env_markers);
        if !belongs_to_test {
            continue;
        }
        let accounted = i32::try_from(pgid)
            .ok()
            .is_some_and(|pg| pg > 1 && allowed_pgids.contains(&pg));
        if !accounted {
            return RunnerProcessesState::SomeAlive;
        }
    }
    RunnerProcessesState::None
}

#[cfg(all(test, target_os = "macos"))]
fn macos_pid_short_pgid_status(pid: i32) -> Option<(u32, u32)> {
    let info_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).ok()?;
    let mut info = MaybeUninit::<libc::proc_bsdshortinfo>::zeroed();
    clear_errno();
    // SAFETY: `info` has size `info_size` matching `PROC_PIDT_SHORTBSDINFO`; `arg = 1` includes
    // zombies per XNU `bsd/kern/proc_info.c:proc_pidinfo`.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            1,
            info.as_mut_ptr().cast::<libc::c_void>(),
            info_size,
        )
    };
    if got < info_size {
        return None;
    }
    // SAFETY: `proc_pidinfo` initialized `info` (`got >= info_size`).
    let info = unsafe { info.assume_init() };
    Some((info.pbsi_pgid, info.pbsi_status))
}

#[cfg(all(test, target_os = "macos"))]
fn macos_pid_cwd_within_roots(pid: i32, roots: &[Vec<u8>]) -> bool {
    let Ok(info_size) = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>())
    else {
        return false;
    };
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    clear_errno();
    // SAFETY: `info` has size `info_size` matching `PROC_PIDVNODEPATHINFO`.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast::<libc::c_void>(),
            info_size,
        )
    };
    if got < info_size {
        return false;
    }
    // SAFETY: `proc_pidinfo` initialized `info` (`got >= info_size`).
    let info = unsafe { info.assume_init() };
    let path_ptr = info.pvi_cdir.vip_path.as_ptr().cast::<u8>();
    // SAFETY: `vip_path` is a contiguous `[[c_char; 32]; 32]` initialized byte array.
    let path_bytes = unsafe {
        std::slice::from_raw_parts(path_ptr, std::mem::size_of_val(&info.pvi_cdir.vip_path))
    };
    let nul = path_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(path_bytes.len());
    macos_path_within_roots(&path_bytes[..nul], roots)
}

#[cfg(all(test, target_os = "macos"))]
fn macos_pid_env_matches(pid: i32, env_prefixes: &[Vec<u8>]) -> bool {
    let mut mib: [libc::c_int; 3] = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: querying required `KERN_PROCARGS2` buffer length with null `oldp`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            ptr::null_mut(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 || len > 1024 * 1024 {
        return false;
    }
    let mut buf = vec![0_u8; len];
    // SAFETY: `buf` has capacity `len` and `len` is updated with bytes written.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &raw mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return false;
    }
    buf.truncate(len);
    parse_macos_procargs2_env_matches(&buf, env_prefixes)
}
