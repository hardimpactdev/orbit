//! Real Unix/macOS [`Host`] implementation and shared local subprocess/filesystem primitives.
//!
//! All process-group spawning, signal delivery, privilege dropping, private directory creation,
//! symlink-safe recursive cleanup, and process-group inspection live here. Offline tests inject
//! a test [`Host`] that reuses the exact local Unix subprocess and directory helpers without
//! requiring macOS hardware or root privileges.

use std::ffi::{CStr, CString};
use std::fs::{self, DirBuilder};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;

use super::host::{
    Host, ProcessGroupState, ProcessSignal, SignalOutcome, SpawnSpec, SpawnedProcess,
};
use super::policy::{HostArch, HostOs, HostProfile, RunnerAccount, SessionMode};
use super::types::{JobDirs, SlotId};

/// Standard non-secret `PATH` for native macOS CI runner execution.
pub const RUNNER_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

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
        verify_local_entrypoint(path, effective_uid() == 0)
    }

    fn prepare_job_dirs(
        &self,
        jobs_root: &Path,
        slot: SlotId,
        run_id: &str,
        account: &RunnerAccount,
    ) -> Result<JobDirs, String> {
        let chown_to = (effective_uid() == 0).then_some((account.uid, account.gid));
        prepare_local_job_dirs(jobs_root, slot, run_id, chown_to)
    }

    fn spawn_runner(&self, spec: &SpawnSpec) -> io::Result<SpawnedProcess> {
        spawn_local_unix_runner(spec, effective_uid() == 0)
    }

    fn signal_process_group(
        &self,
        pgid: i32,
        signal: ProcessSignal,
    ) -> Result<SignalOutcome, String> {
        signal_local_pgid(pgid, signal)
    }

    fn inspect_process_group(&self, pgid: i32, expected_uid: u32) -> ProcessGroupState {
        inspect_local_pgid(pgid, expected_uid)
    }

    fn remove_job_dir(&self, path: &Path) -> Result<(), String> {
        remove_local_job_dir(path)
    }

    fn path_exists(&self, path: &Path) -> Result<bool, String> {
        local_path_exists(path)
    }
}

/// Returns the current process's effective UID.
#[must_use]
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    unsafe { libc::geteuid() }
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
    let bytes = &buf[..len];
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

/// Verifies that `path` is a regular, non-symlink, executable, non-group/world-writable file.
///
/// When `require_root_owner` is true (root LaunchDaemon on macOS), also requires the entrypoint
/// and its parent directory to be owned by root (`uid == 0`).
pub(crate) fn verify_local_entrypoint(
    path: &Path,
    require_root_owner: bool,
) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("runner entrypoint must be an absolute path".into());
    }
    let meta = fs::symlink_metadata(path)
        .map_err(|err| format!("stat runner entrypoint {}: {err}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "runner entrypoint {} must not be a symlink",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "runner entrypoint {} must be a regular file",
            path.display()
        ));
    }
    let mode = meta.permissions().mode();
    if mode & 0o111 == 0 {
        return Err(format!(
            "runner entrypoint {} is not executable",
            path.display()
        ));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "runner entrypoint {} must not be group- or world-writable (mode {:04o})",
            path.display(),
            mode & 0o7777
        ));
    }
    if require_root_owner && meta.uid() != 0 {
        return Err(format!(
            "runner entrypoint {} must be owned by root (found uid {})",
            path.display(),
            meta.uid()
        ));
    }
    if let Some(parent) = path.parent() {
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|err| format!("stat entrypoint parent {}: {err}", parent.display()))?;
        let parent_mode = parent_meta.permissions().mode();
        if parent_mode & 0o022 != 0 {
            return Err(format!(
                "runner entrypoint parent {} must not be group- or world-writable (mode {:04o})",
                parent.display(),
                parent_mode & 0o7777
            ));
        }
        if require_root_owner && parent_meta.uid() != 0 {
            return Err(format!(
                "runner entrypoint parent {} must be owned by root (found uid {})",
                parent.display(),
                parent_meta.uid()
            ));
        }
    }
    Ok(path.to_path_buf())
}

/// Creates fresh private `0700` `work`/`home`/`tmp`/`cache` directories under
/// `<jobs_root>/<slot>/<run_id>`, refusing symlinks and pre-existing job directories.
pub(crate) fn prepare_local_job_dirs(
    jobs_root: &Path,
    slot: SlotId,
    run_id: &str,
    chown_to: Option<(u32, u32)>,
) -> Result<JobDirs, String> {
    if !jobs_root.is_absolute() {
        return Err("jobs_root must be absolute".into());
    }
    let traversal_mode = if chown_to.is_some() { 0o711 } else { 0o700 };
    ensure_real_dir(jobs_root, traversal_mode)?;

    let slot_dir = jobs_root.join(slot.label());
    ensure_real_dir(&slot_dir, traversal_mode)?;

    let root = slot_dir.join(run_id);
    // Atomic single-level create: refuses pre-existing directory or symlink at `root`.
    DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|err| format!("create private job dir {}: {err}", root.display()))?;

    let result = (|| -> Result<JobDirs, String> {
        let dirs = JobDirs {
            work: root.join("work"),
            home: root.join("home"),
            tmp: root.join("tmp"),
            cache: root.join("cache"),
            root: root.clone(),
        };
        for sub in [&dirs.work, &dirs.home, &dirs.tmp, &dirs.cache] {
            DirBuilder::new()
                .mode(0o700)
                .create(sub)
                .map_err(|err| format!("create private dir {}: {err}", sub.display()))?;
        }
        if let Some((uid, gid)) = chown_to {
            for dir in [&dirs.root, &dirs.work, &dirs.home, &dirs.tmp, &dirs.cache] {
                std::os::unix::fs::chown(dir, Some(uid), Some(gid))
                    .map_err(|err| format!("chown {} to {uid}:{gid}: {err}", dir.display()))?;
            }
        }
        Ok(dirs)
    })();

    if result.is_err() {
        let _ = remove_local_job_dir(&root);
    }
    result
}

fn ensure_real_dir(path: &Path, mode: u32) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink directory {}", path.display()));
            }
            if !meta.file_type().is_dir() {
                return Err(format!("{} exists and is not a directory", path.display()));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(path)
            .map_err(|e| format!("create {}: {e}", path.display())),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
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

/// Inspects process group `pgid` and verifies ownership against `expected_uid`.
pub(crate) fn inspect_local_pgid(pgid: i32, expected_uid: u32) -> ProcessGroupState {
    if pgid <= 1 {
        return ProcessGroupState::Uncertain(format!("invalid process group {pgid}"));
    }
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

    #[cfg(target_os = "macos")]
    {
        inspect_macos_pgid_owners(pgid, expected_uid)
    }
    #[cfg(target_os = "linux")]
    {
        inspect_linux_pgid_owners(pgid, expected_uid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = expected_uid;
        ProcessGroupState::Uncertain("unsupported OS for process-group owner inspection".into())
    }
}

#[cfg(target_os = "macos")]
fn inspect_macos_pgid_owners(pgid: i32, expected_uid: u32) -> ProcessGroupState {
    // SAFETY: probing required buffer size for `proc_listpgrppids`.
    let bytes = unsafe { libc::proc_listpgrppids(pgid, ptr::null_mut(), 0) };
    if bytes <= 0 {
        // Re-check `kill(-pgid, 0)` in case the group exited right between the two calls.
        // SAFETY: `kill(-pgid, 0)` probes existence only.
        let rc = unsafe { libc::kill(-pgid, 0) };
        if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return ProcessGroupState::Absent;
        }
        return ProcessGroupState::Uncertain(format!(
            "proc_listpgrppids({pgid}) returned {bytes} while process group still present"
        ));
    }
    let pid_size = std::mem::size_of::<libc::pid_t>();
    let count = usize::try_from(bytes).unwrap_or(0) / pid_size + 16;
    let mut pids = vec![0 as libc::pid_t; count];
    let buf_bytes = libc::c_int::try_from(pids.len() * pid_size).unwrap_or(libc::c_int::MAX);
    // SAFETY: `pids` is writable for `buf_bytes`.
    let filled = unsafe {
        libc::proc_listpgrppids(pgid, pids.as_mut_ptr().cast::<libc::c_void>(), buf_bytes)
    };
    if filled <= 0 {
        // SAFETY: `kill(-pgid, 0)` probes existence only.
        let rc = unsafe { libc::kill(-pgid, 0) };
        if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return ProcessGroupState::Absent;
        }
        return ProcessGroupState::Uncertain(format!(
            "proc_listpgrppids({pgid}) read returned {filled}"
        ));
    }
    let found = (usize::try_from(filled).unwrap_or(0) / pid_size).min(pids.len());
    let mut verified = 0_usize;
    let info_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).unwrap_or(0);
    for &pid in &pids[..found] {
        if pid <= 0 {
            continue;
        }
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        // SAFETY: `info` has size `info_size` matching `PROC_PIDTBSDINFO`.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast::<libc::c_void>(),
                info_size,
            )
        };
        if got < info_size {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return ProcessGroupState::Uncertain(format!(
                "proc_pidinfo({pid}) failed or short read ({got}/{info_size}): {err}"
            ));
        }
        // SAFETY: `proc_pidinfo` wrote a full `proc_bsdinfo` (`got >= info_size`).
        let info = unsafe { info.assume_init() };
        if info.pbi_pgid != u32::try_from(pgid).unwrap_or(0) {
            continue;
        }
        if info.pbi_uid != expected_uid
            || info.pbi_ruid != expected_uid
            || info.pbi_svuid != expected_uid
        {
            return ProcessGroupState::Uncertain(format!(
                "pid {pid} in pgid {pgid} is owned by uid {}, expected {expected_uid}",
                info.pbi_uid
            ));
        }
        verified += 1;
    }
    if verified > 0 {
        return ProcessGroupState::OwnedAlive;
    }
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
fn inspect_linux_pgid_owners(pgid: i32, expected_uid: u32) -> ProcessGroupState {
    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcessGroupState::Uncertain("cannot read /proc".into());
    };
    let mut verified = 0_usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(pgrp) = parse_linux_stat_pgrp(&stat) else {
            continue;
        };
        if pgrp != pgid {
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
        verified += 1;
    }
    if verified > 0 {
        return ProcessGroupState::OwnedAlive;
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
fn parse_linux_stat_pgrp(stat: &str) -> Option<i32> {
    // Format: `<pid> (<comm>) <state> <ppid> <pgrp> ...` — `comm` may contain spaces or `)`.
    let close = stat.rfind(')')?;
    let after = stat.get(close + 1..)?.trim_start();
    let mut fields = after.split_ascii_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse::<i32>().ok()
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

/// Recursively removes `path` without following symlinks, making read-only subdirectories
/// owner-writable before descending so Go/Cargo/readonly job caches are deleted cleanly.
pub(crate) fn remove_local_job_dir(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return fs::remove_file(path).map_err(|err| format!("remove {}: {err}", path.display()));
    }
    remove_dir_recursive(path)
}

fn remove_dir_recursive(dir: &Path) -> Result<(), String> {
    // Ensure owner rwx so we can list and unlink read-only entries created by the job.
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    let entries = fs::read_dir(dir).map_err(|err| format!("read_dir {}: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("read_dir entry in {}: {err}", dir.display()))?;
        let child = entry.path();
        let meta = fs::symlink_metadata(&child)
            .map_err(|err| format!("stat {}: {err}", child.display()))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            fs::remove_file(&child).map_err(|err| format!("remove {}: {err}", child.display()))?;
        } else {
            remove_dir_recursive(&child)?;
        }
    }
    fs::remove_dir(dir).map_err(|err| format!("remove_dir {}: {err}", dir.display()))
}

/// Returns whether `path` exists on disk without following symlinks.
pub(crate) fn local_path_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
}
