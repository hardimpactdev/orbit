//! Detached `posix_spawn` of the CEF host: its own session (`POSIX_SPAWN_SETSID`), no
//! descriptor but the ones named here (`POSIX_SPAWN_CLOEXEC_DEFAULT`), Commander's environment as
//! it is (`_NSGetEnviron`), and responsibility disclaimed
//! (`responsibility_spawnattrs_setdisclaim`), so macOS treats the host as its own process rather
//! than as part of Commander.
//!
//! The child gets `stdin` from `/dev/null`, `stdout` and `stderr` on pipes whose read ends stay
//! here (close-on-exec), and at most one more inherited descriptor. Every resource is released
//! on every failure path. [`SpawnedChild`] reaps with `waitpid`, retrying on `EINTR`, or hands
//! the child to a reaper thread ([`SpawnedChild::reap_in_background`]) when it may outlive its
//! owner's interest, so a detached child never lingers as a zombie.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

/// Spawns may overlap each other, but not a unit test checking last-close flock release.
#[cfg(test)]
static TEST_SPAWNS: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Unit tests using Command need the same barrier as spawn_detached. Release it
/// before waiting for the child or interacting with it over IPC.
#[cfg(test)]
pub(crate) fn spawn_test_child(
    command: &mut std::process::Command,
) -> io::Result<std::process::Child> {
    let _guard = TEST_SPAWNS.read().expect("spawn barrier");
    command.spawn()
}

/// A concurrent spawn can temporarily own even a close-on-exec descriptor until exec.
/// Exclude the spawn syscall while a test releases a lock it will check immediately.
#[cfg(test)]
pub(crate) fn without_test_spawns<T>(operation: impl FnOnce() -> T) -> T {
    let _guard = TEST_SPAWNS.write().expect("spawn barrier");
    operation()
}

#[cfg(test)]
pub(crate) fn drop_lock<T>(lock: T) {
    without_test_spawns(|| drop(lock));
}

/// `POSIX_SPAWN_SETSID` from `<spawn.h>` (not in `libc`).
const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

/// `responsibility_spawnattrs_setdisclaim`, resolved at run time.
type SetDisclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, libc::c_int) -> libc::c_int;
/// `responsibility_get_pid_responsible_for_pid`, resolved at run time.
type ResponsibleFor = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

fn symbol(name: &CStr) -> Option<*mut libc::c_void> {
    // SAFETY: `RTLD_DEFAULT` searches every loaded image; `name` is NUL-terminated.
    let ptr = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!ptr.is_null()).then_some(ptr)
}

fn check(rc: libc::c_int, what: &str) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::from_raw_os_error(rc);
        Err(io::Error::new(err.kind(), format!("{what}: {err}")))
    }
}

/// An initialized `posix_spawnattr_t`, destroyed on drop.
struct Attr(libc::posix_spawnattr_t);

impl Attr {
    fn new() -> io::Result<Self> {
        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: `attr` is a valid out-pointer.
        let rc = unsafe { libc::posix_spawnattr_init(&raw mut attr) };
        check(rc, "posix_spawnattr_init")?;
        Ok(Self(attr))
    }
}

impl Drop for Attr {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized by `posix_spawnattr_init` and is destroyed once.
        unsafe { libc::posix_spawnattr_destroy(&raw mut self.0) };
    }
}

/// An initialized `posix_spawn_file_actions_t`, destroyed on drop.
struct Actions(libc::posix_spawn_file_actions_t);

impl Actions {
    fn new() -> io::Result<Self> {
        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        // SAFETY: `actions` is a valid out-pointer.
        let rc = unsafe { libc::posix_spawn_file_actions_init(&raw mut actions) };
        check(rc, "posix_spawn_file_actions_init")?;
        Ok(Self(actions))
    }
}

impl Drop for Actions {
    fn drop(&mut self) {
        // SAFETY: `self.0` was initialized and is destroyed once.
        unsafe { libc::posix_spawn_file_actions_destroy(&raw mut self.0) };
    }
}

/// A close-on-exec copy of `fd` numbered 3 or above, so no file action can clobber it.
fn above_stdio(fd: BorrowedFd<'_>) -> io::Result<OwnedFd> {
    // SAFETY: `fd` is open for the call; `F_DUPFD_CLOEXEC` returns a new descriptor or -1.
    let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if dup < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dup` is a new descriptor this function alone owns.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

/// A pipe as (read end, write end), both close-on-exec and numbered 3 or above.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` has room for the two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` returned two new descriptors this function alone owns.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    use std::os::fd::AsFd as _;
    Ok((above_stdio(read.as_fd())?, above_stdio(write.as_fd())?))
}

/// One more descriptor the child inherits, announced to it as `<flag> <number>`.
#[derive(Debug)]
pub struct InheritFd<'a> {
    /// The descriptor.
    pub fd: BorrowedFd<'a>,
    /// The argument naming it.
    pub flag: &'a str,
}

/// A spawned child and its output pipes.
#[derive(Debug)]
pub struct Spawned {
    /// The child, which this process reaps.
    pub child: SpawnedChild,
    /// The read end of the child's `stdout` pipe (close-on-exec).
    pub stdout: File,
    /// The read end of the child's `stderr` pipe (close-on-exec).
    pub stderr: File,
}

/// Spawns `exe` with `args` detached (see the module docs).
///
/// # Errors
///
/// An argument or path holding a NUL byte, or the error of the pipe, `posix_spawn` setup or
/// `posix_spawn` itself; nothing is left open or running then.
pub fn spawn_detached(
    exe: &Path,
    args: &[OsString],
    inherit: Option<InheritFd<'_>>,
) -> io::Result<Spawned> {
    let c = |value: &OsStr| {
        CString::new(value.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL"))
    };
    let path = c(exe.as_os_str())?;
    let inherited = inherit
        .as_ref()
        .map(|inherit| above_stdio(inherit.fd))
        .transpose()?;
    let mut argv_owned = vec![path.clone()];
    for arg in args {
        argv_owned.push(c(arg)?);
    }
    if let (Some(inherit), Some(fd)) = (&inherit, &inherited) {
        argv_owned.push(c(OsStr::new(inherit.flag))?);
        argv_owned.push(c(OsStr::new(&fd.as_raw_fd().to_string()))?);
    }
    let mut argv: Vec<*mut libc::c_char> = argv_owned
        .iter()
        .map(|arg| arg.as_ptr().cast_mut())
        .collect();
    argv.push(std::ptr::null_mut());

    let (out_read, out_write) = pipe()?;
    let (err_read, err_write) = pipe()?;

    let mut attr = Attr::new()?;
    let flags = POSIX_SPAWN_SETSID
        | libc::POSIX_SPAWN_CLOEXEC_DEFAULT
        | libc::POSIX_SPAWN_SETSIGDEF
        | libc::POSIX_SPAWN_SETSIGMASK;
    let flags = libc::c_short::try_from(flags)
        .map_err(|_| io::Error::other("posix_spawn flags do not fit"))?;
    // SAFETY: `attr` is initialized; the flags are valid `posix_spawn` flags.
    let rc = unsafe { libc::posix_spawnattr_setflags(&raw mut attr.0, flags) };
    check(rc, "posix_spawnattr_setflags")?;
    // The child starts with no blocked signals and `SIGPIPE` at its default action, whatever
    // this process set (Rust ignores `SIGPIPE`).
    // SAFETY: the sets are plain values initialized by `sigemptyset` before use.
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut empty);
        check(
            libc::posix_spawnattr_setsigmask(&raw mut attr.0, &raw const empty),
            "posix_spawnattr_setsigmask",
        )?;
        let mut defaults: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut defaults);
        libc::sigaddset(&raw mut defaults, libc::SIGPIPE);
        check(
            libc::posix_spawnattr_setsigdefault(&raw mut attr.0, &raw const defaults),
            "posix_spawnattr_setsigdefault",
        )?;
    }
    let disclaim = symbol(c"responsibility_spawnattrs_setdisclaim").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "responsibility_spawnattrs_setdisclaim is not available",
        )
    })?;
    // SAFETY: the symbol has this signature on every macOS that exports it.
    let disclaim: SetDisclaim =
        unsafe { std::mem::transmute::<*mut libc::c_void, SetDisclaim>(disclaim) };
    // SAFETY: `attr` is initialized and outlives the call.
    let rc = unsafe { disclaim(&raw mut attr.0, 1) };
    check(rc, "responsibility_spawnattrs_setdisclaim")?;

    let mut actions = Actions::new()?;
    // SAFETY: `actions` is initialized; the descriptors are open and the path NUL-terminated.
    unsafe {
        check(
            libc::posix_spawn_file_actions_addopen(
                &raw mut actions.0,
                0,
                c"/dev/null".as_ptr(),
                libc::O_RDONLY,
                0,
            ),
            "addopen stdin",
        )?;
        check(
            libc::posix_spawn_file_actions_adddup2(&raw mut actions.0, out_write.as_raw_fd(), 1),
            "adddup2 stdout",
        )?;
        check(
            libc::posix_spawn_file_actions_adddup2(&raw mut actions.0, err_write.as_raw_fd(), 2),
            "adddup2 stderr",
        )?;
        if let Some(fd) = &inherited {
            check(
                posix_spawn_file_actions_addinherit_np(&raw mut actions.0, fd.as_raw_fd()),
                "addinherit",
            )?;
        }
    }

    let mut pid: libc::pid_t = 0;
    #[cfg(test)]
    let spawn = TEST_SPAWNS.read().expect("spawn barrier");
    // SAFETY: every pointer is valid for the call: the path and argv strings live in
    // `argv_owned`, `argv` is NULL-terminated, `environ` is this process's NULL-terminated
    // environment, and `actions` and `attr` are initialized.
    let rc = unsafe {
        let envp = *libc::_NSGetEnviron();
        libc::posix_spawn(
            &raw mut pid,
            path.as_ptr(),
            &raw const actions.0,
            &raw const attr.0,
            argv.as_ptr(),
            envp.cast_const(),
        )
    };
    #[cfg(test)]
    drop(spawn);
    check(rc, "posix_spawn")?;
    // The child has its copies now; these ends close here.
    drop((out_write, err_write, inherited));
    Ok(Spawned {
        child: SpawnedChild { pid, status: None },
        stdout: File::from(out_read),
        stderr: File::from(err_read),
    })
}

/// A child process this process spawned and reaps. Dropping it neither waits nor kills: hand a
/// child that may still run to [`SpawnedChild::reap_eventually`] instead.
#[derive(Debug)]
pub struct SpawnedChild {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
}

impl SpawnedChild {
    /// The process id.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.pid.unsigned_abs()
    }

    fn wait_with(&mut self, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        loop {
            let mut raw = 0;
            // SAFETY: `pid` is this process's unreaped child; `raw` is a valid out-pointer.
            let rc = unsafe { libc::waitpid(self.pid, &raw mut raw, options) };
            if rc == self.pid {
                let status = ExitStatus::from_raw(raw);
                self.status = Some(status);
                return Ok(Some(status));
            }
            if rc == 0 {
                return Ok(None);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// The exit status if the child has exited (and is reaped now), else `None`.
    ///
    /// # Errors
    ///
    /// The error from `waitpid`.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_with(libc::WNOHANG)
    }

    /// Waits for the child to exit and reaps it.
    ///
    /// # Errors
    ///
    /// The error from `waitpid`.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_with(0)?
            .ok_or_else(|| io::Error::other("waitpid returned without a status"))
    }

    /// Waits at most `timeout` for the child to exit on its own and reaps it; `None` when it
    /// still runs then. It polls with `WNOHANG`, so it never blocks past the timeout.
    ///
    /// # Errors
    ///
    /// The error from `waitpid`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }

    /// Gives the child `grace` to exit on its own ([`SpawnedChild::wait_timeout`]), then sends
    /// `SIGKILL` and reaps it. Returns its exit status, and whether it had to be killed.
    ///
    /// # Errors
    ///
    /// The error from `waitpid` or `kill`.
    pub fn wait_or_kill(&mut self, grace: Duration) -> io::Result<(ExitStatus, Exit)> {
        if let Some(status) = self.wait_timeout(grace)? {
            return Ok((status, Exit::Natural));
        }
        self.kill()?;
        Ok((self.wait()?, Exit::Killed))
    }

    /// Hands the child to a thread of its own that waits for it to exit and reaps it, so a
    /// detached child this process no longer watches never lingers as a zombie. The returned
    /// handle yields its exit status; dropping the handle leaves the reaping to the thread.
    ///
    /// # Errors
    ///
    /// When the thread cannot start, the error and the child itself, still unreaped and owned
    /// by the caller (see [`SpawnedChild::reap_eventually`]).
    pub fn reap_in_background(
        self,
    ) -> Result<std::thread::JoinHandle<io::Result<ExitStatus>>, (io::Error, Self)> {
        Self::reap_in_background_with(self, |name, child| {
            let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
            let theirs = std::sync::Arc::clone(&slot);
            match std::thread::Builder::new().name(name).spawn(move || {
                let child = theirs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                child.map_or_else(
                    || Err(io::Error::other("the child was taken back")),
                    |mut child| child.wait(),
                )
            }) {
                Ok(handle) => Ok(handle),
                // The closure never ran: the child is still in the slot.
                Err(err) => {
                    let child = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    match child {
                        Some(child) => Err((err, child)),
                        None => Err((err, Self::reaped_placeholder())),
                    }
                }
            }
        })
    }

    /// [`SpawnedChild::reap_in_background`] with the thread start injected (tests make it fail).
    fn reap_in_background_with(
        self,
        start: impl FnOnce(
            String,
            Self,
        )
            -> Result<std::thread::JoinHandle<io::Result<ExitStatus>>, (io::Error, Self)>,
    ) -> Result<std::thread::JoinHandle<io::Result<ExitStatus>>, (io::Error, Self)> {
        let name = format!("conn-web-reap-{}", self.pid);
        start(name, self)
    }

    /// A child that is already reaped, standing in where none is left to hand back.
    fn reaped_placeholder() -> Self {
        Self {
            pid: 0,
            status: Some(ExitStatus::from_raw(0)),
        }
    }

    /// Reaps the child in the background, or, when no thread can start, keeps it in a
    /// process-wide list that every later call reaps with `WNOHANG` first, so the child is never
    /// lost unreaped nor waited for here.
    pub fn reap_eventually(self) {
        reap_eventually_with(self, Self::reap_in_background);
    }

    /// Sends `SIGKILL`, unless the child is already reaped (its pid may be reused).
    ///
    /// # Errors
    ///
    /// The error from `kill`.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: `pid` is this process's unreaped child, so it cannot name another process.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// How a child ended under [`SpawnedChild::wait_or_kill`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// It exited on its own within the grace.
    Natural,
    /// It was still running and got `SIGKILL`.
    Killed,
}

/// Children whose reaper thread could not start, reaped with `WNOHANG` at every later
/// [`SpawnedChild::reap_eventually`].
static UNREAPED: std::sync::Mutex<Vec<SpawnedChild>> = std::sync::Mutex::new(Vec::new());

fn reap_eventually_with(
    child: SpawnedChild,
    start: impl FnOnce(
        SpawnedChild,
    ) -> Result<
        std::thread::JoinHandle<io::Result<ExitStatus>>,
        (io::Error, SpawnedChild),
    >,
) {
    let mut unreaped = UNREAPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    unreaped.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
    if child.status.is_some() {
        return;
    }
    if let Err((_, child)) = start(child)
        && child.status.is_none()
    {
        unreaped.push(child);
    }
}

/// How many children still wait in the fallback list, for tests.
#[cfg(test)]
pub(crate) fn unreaped_count() -> usize {
    UNREAPED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

/// The session id of process `pid`, if it exists.
#[must_use]
pub fn session_id(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: `getsid` takes a plain pid and only reads kernel state.
    let sid = unsafe { libc::getsid(pid) };
    u32::try_from(sid).ok()
}

/// The executable path of process `pid` (`proc_pidpath`), if it exists.
#[must_use]
pub fn process_path(pid: u32) -> Option<PathBuf> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` has `len` writable bytes.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), len) };
    let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
    buf.truncate(n);
    Some(PathBuf::from(OsStr::from_bytes(&buf)))
}

/// The process macOS holds responsible for `pid`, when the private
/// `responsibility_get_pid_responsible_for_pid` is available.
#[must_use]
pub fn responsible_pid(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let func = symbol(c"responsibility_get_pid_responsible_for_pid")?;
    // SAFETY: the symbol has this signature on every macOS that exports it.
    let func: ResponsibleFor =
        unsafe { std::mem::transmute::<*mut libc::c_void, ResponsibleFor>(func) };
    // SAFETY: it takes a plain pid and only reads kernel state.
    let responsible = unsafe { func(pid) };
    u32::try_from(responsible).ok().filter(|pid| *pid > 0)
}

#[cfg(test)]
pub(crate) fn raw_fd_flags(fd: libc::c_int) -> libc::c_int {
    // SAFETY: `F_GETFD` only reads the descriptor table entry.
    unsafe { libc::fcntl(fd, libc::F_GETFD) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `pid` names any process, a zombie included.
    fn exists(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks that the process exists; nothing is sent.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn sh(script: &str) -> SpawnedChild {
        spawn_detached(Path::new("/bin/sh"), &["-c".into(), script.into()], None)
            .expect("spawn")
            .child
    }

    #[test]
    fn a_background_reaper_leaves_no_zombie() {
        // One that exits at once, before the reaper starts.
        let quick = sh("exit 3");
        let pid = quick.id();
        let status = quick
            .reap_in_background()
            .map_err(|(err, _)| err)
            .expect("reaper")
            .join()
            .expect("reaper thread")
            .expect("status");
        assert_eq!(status.code(), Some(3), "its exit status");
        assert!(!exists(pid), "no zombie of {pid}");

        // One that outlives its handle: nobody joins the reaper, which still reaps it.
        let slow = sh("sleep 0.2");
        let pid = slow.id();
        drop(
            slow.reap_in_background()
                .map_err(|(err, _)| err)
                .expect("reaper"),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while exists(pid) {
            assert!(Instant::now() < deadline, "{pid} was never reaped");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn wait_timeout_is_bounded_and_wait_or_kill_kills_a_child_that_stays() {
        let mut quick = sh("exit 5");
        let status = quick
            .wait_timeout(Duration::from_secs(10))
            .expect("wait")
            .expect("it exited");
        assert_eq!(status.code(), Some(5), "its own status");

        let mut slow = sh("sleep 30");
        let started = Instant::now();
        assert!(
            slow.wait_timeout(Duration::from_millis(100))
                .expect("wait")
                .is_none(),
            "still running"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "bounded");
        let pid = slow.id();
        let (status, how) = slow.wait_or_kill(Duration::from_millis(50)).expect("kill");
        assert_eq!(how, Exit::Killed, "it had to be killed");
        assert_eq!(status.signal(), Some(libc::SIGKILL), "by SIGKILL");
        assert!(!exists(pid), "and reaped");
    }

    #[test]
    fn a_reaper_that_cannot_start_keeps_the_child_and_a_later_call_reaps_it() {
        let child = sh("exit 4");
        let pid = child.id();
        let failed =
            child.reap_in_background_with(|_, child| Err((io::Error::other("no threads"), child)));
        let (_, child) = failed.expect_err("the thread start failed");
        assert_eq!(child.id(), pid, "the same child comes back, still owned");
        // The fallback keeps it rather than dropping it unreaped.
        reap_eventually_with(child, |child| Err((io::Error::other("no threads"), child)));
        assert!(unreaped_count() >= 1, "kept for later");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // Any later call reaps what has exited.
            reap_eventually_with(SpawnedChild::reaped_placeholder(), |child| {
                Err((io::Error::other("unused"), child))
            });
            if !exists(pid) {
                break;
            }
            assert!(Instant::now() < deadline, "{pid} was never reaped");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
