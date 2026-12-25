//! The private, authenticated Unix socket between Commander and the CEF host.
//!
//! - The socket lives in a directory of its own that must be a real directory (never a symlink)
//!   owned by this user with exactly mode `0700` (no special bits). A directory that is not is
//!   refused, never repaired: by the server's bind, by [`connect`], by [`HostLock`] and by
//!   [`host_lock_is_held`].
//! - A lock file beside it ([`HostLock`], `host.lock`) admits one server: a second `bind` or
//!   [`HostLock::acquire`] fails with [`IpcError::AlreadyRunning`] instead of stealing the
//!   socket. The persistent host takes the lock before it starts Chromium and keeps it until
//!   Chromium has shut down and released its profile, then binds with
//!   [`IpcServer::bind_with_lock`].
//! - A socket file left by a dead server is probed before it is removed: only a socket nobody
//!   accepts on is stale. A regular file in its place is never removed.
//! - Both ends authenticate the other (see [`super::auth`]) before any message is read.
//! - Messages are framed as an 8-byte header (`u32` little-endian length, `u8` descriptor count,
//!   three zero bytes) and the payload. A message carries at most one descriptor in
//!   `SCM_RIGHTS`, attached to its first byte. A message whose descriptors do not match its
//!   header, or that carries any other control data, is refused, and every descriptor that came
//!   with it is closed.
//!
//! - Every send can carry an absolute deadline ([`Connection::set_write_timeout`],
//!   [`Connection::send_until`]). Before each write the time left is recomputed: `poll` waits
//!   for room for at most that long, and the write is cut to the socket's send low-water mark,
//!   which `POLLOUT` guarantees fits, so it never waits itself (`SO_SNDTIMEO`, set to the time
//!   left, backs that up). `SO_SNDTIMEO` alone would not do: inside one call it restarts
//!   whenever the peer drains a little, and xnu ignores `MSG_DONTWAIT` here, so a peer reading a
//!   few bytes at a time could hold a frame forever. A send that runs out of time fails with
//!   [`IpcError::Disconnected`].
//! - **Poisoning.** A send or receive that fails after the first byte of a frame went out or came
//!   in leaves the stream mid-frame, where it can never be framed again. The connection is then
//!   poisoned: it is shut down both ways, the call returns its own error, and every later send or
//!   receive on it or on any clone ([`Connection::try_clone`]) fails with
//!   [`IpcError::Poisoned`]. A read that times out or is cancelled before a byte of the frame
//!   arrived leaves the stream aligned and may be retried; so does a whole frame refused for what
//!   it holds (reserved header bytes, descriptors that do not match its header).
//! - Reads can carry an absolute deadline and a cancel flag too ([`ReadLimit`],
//!   [`Connection::recv_limited`], [`Connection::handshake_limited`]): before every `recvmsg`
//!   the socket is polled for `POLLIN` in short slices, so neither a peer that never answers nor
//!   one that stalls in the middle of a frame can hold the reader past its deadline, and a cancel
//!   is seen within one slice.
//! - [`Connection::shutdown_handle`] is an independent handle on the socket that closes it both
//!   ways without touching the connection itself, so it works while another thread is blocked
//!   writing on it.
//! - The server reads the client's first frame before it says anything
//!   ([`Connection::accept_preamble`]). A client's `HELLO` gets the server's `HELLO` back, as
//!   before; a first-frame `SHUTDOWN` (`replaced`) is read even when its sender closed the
//!   connection right after writing it.
//!
//! macOS has no `SOCK_CLOEXEC` or `MSG_CMSG_CLOEXEC`: the listener, accepted sockets and received
//! descriptors get close-on-exec just after they are created, so a process spawned by another
//! thread in that window inherits them. A helper that inherited the listener would keep the
//! socket answering after its host died; the next server still holds [`HostLock`] and refuses
//! such a socket as [`IpcError::AlreadyRunning`] rather than stealing it.

use super::IpcError;
use super::auth::{self, AuditToken, PeerIdentity, PeerRequirement, RunningCode};
use conn_web_proto::{Hello, MAX_MESSAGE_BYTES, Preamble, ShutdownReason};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The socket file inside the socket directory.
pub const SOCKET_FILE: &str = "host.sock";
/// The lock file inside the socket directory.
pub const LOCK_FILE: &str = "host.lock";

const HEADER_LEN: usize = 8;
/// Descriptors one message may carry.
const MAX_FDS_PER_MESSAGE: u8 = 1;
/// Room in the control buffer: enough to see (and close) a few extra descriptors.
const RECV_FD_CAPACITY: usize = 8;

/// The socket directory for this build: `$TMPDIR/dev.hardimpact.conn.cef-host` in release builds and
/// `$TMPDIR/dev.hardimpact.conn.cef-host.dev` in development builds, so the two never meet.
#[must_use]
pub fn default_socket_dir() -> PathBuf {
    let name = if crate::official::COMPILED_OFFICIAL_RELEASE {
        "dev.hardimpact.conn.cef-host"
    } else {
        "dev.hardimpact.conn.cef-host.dev"
    };
    std::env::temp_dir().join(name)
}

/// Checks that `dir` is a real directory (not a symlink) owned by this user with exactly mode
/// `0700`: no group or other bits and no special bits. Nothing is repaired.
pub(crate) fn check_private_dir(dir: &Path) -> Result<(), IpcError> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(IpcError::InsecureDirectory(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let euid = auth::own_euid();
    if meta.uid() != euid {
        return Err(IpcError::InsecureDirectory(format!(
            "{} is owned by uid {}",
            dir.display(),
            meta.uid()
        )));
    }
    if meta.mode() & 0o7777 != 0o700 {
        return Err(IpcError::InsecureDirectory(format!(
            "{} has mode {:o}, expected 700",
            dir.display(),
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

/// Creates `dir` (and any missing parent) as `0700` when it is absent, then checks it: it must
/// be a real directory (not a symlink) owned by this user with exactly mode `0700`. An existing
/// directory is never repaired.
///
/// # Errors
///
/// [`IpcError::InsecureDirectory`] for a directory that is not private to this user, or the I/O
/// error.
pub fn ensure_private_dir(dir: &Path) -> Result<(), IpcError> {
    match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    check_private_dir(dir)
}

/// The most bytes of `host.lock` read as the holder's pid ([`host_lock_holder_pid`]). The holder
/// writes its pid in decimal and a newline, far less than this.
pub const MAX_LOCK_PID_BYTES: usize = 32;

/// Checks an open `host.lock` with `fstat`: a regular file owned by this user with exactly one
/// link. A symlink never gets this far (`O_NOFOLLOW`); a FIFO, a device, another user's file or a
/// hard link to a file elsewhere is refused.
fn check_lock_file(file: &File, path: &Path) -> Result<(), IpcError> {
    let meta = file.metadata()?;
    let refuse = |why: &str| {
        Err(IpcError::InsecureDirectory(format!(
            "{} {why}",
            path.display()
        )))
    };
    if !meta.file_type().is_file() {
        return refuse("is not a regular file");
    }
    if meta.uid() != auth::own_euid() {
        return refuse(&format!("is owned by uid {}", meta.uid()));
    }
    if meta.nlink() != 1 {
        return refuse(&format!("has {} links", meta.nlink()));
    }
    Ok(())
}

/// An `open` error, with `ELOOP` (`O_NOFOLLOW` met a symlink) as
/// [`IpcError::InsecureDirectory`].
fn refuse_symlink(err: io::Error, path: &Path) -> IpcError {
    if err.raw_os_error() == Some(libc::ELOOP) {
        IpcError::InsecureDirectory(format!("{} is a symlink", path.display()))
    } else {
        err.into()
    }
}

/// Opens `host.lock` in `dir` for the server, creating it as `0600` when absent: without
/// following a symlink, close-on-exec, and without blocking on a FIFO planted in its place
/// (`O_NONBLOCK`, which changes nothing for a regular file). Then [`check_lock_file`].
fn open_lock_file_for_server(dir: &Path) -> Result<File, IpcError> {
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|err| refuse_symlink(err, &path))?;
    check_lock_file(&file, &path)?;
    Ok(file)
}

/// Opens `host.lock` in `dir` read-only for a probe (`O_RDONLY | O_NONBLOCK | O_NOFOLLOW |
/// O_CLOEXEC`), so a FIFO in its place never blocks the probe, then [`check_lock_file`].
/// `None` when the directory or the file does not exist; nothing is created.
fn open_lock_probe(dir: &Path) -> Result<Option<File>, IpcError> {
    match fs::symlink_metadata(dir) {
        Ok(_) => check_private_dir(dir)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let path = dir.join(LOCK_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(refuse_symlink(err, &path)),
    };
    check_lock_file(&file, &path)?;
    Ok(Some(file))
}

/// Whether a server holds the lock behind `file`: an exclusive non-blocking `flock` that fails
/// with `EWOULDBLOCK`. A lock this probe gets is released when `file` closes.
fn probe_holds(file: &File) -> Result<bool, IpcError> {
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => Err(err.into()),
    }
}

/// The server's exclusive hold on a socket directory (`host.lock`, `LOCK_EX | LOCK_NB`).
///
/// The persistent host takes it before anything else that could collide with another host
/// (Chromium's profile above all), binds its socket under it with [`IpcServer::bind_with_lock`],
/// and drops it last, after its socket is gone and Chromium released its profile. The lock file
/// is opened `O_CLOEXEC`, so no helper process ever holds it.
///
/// The lock file must be a regular file owned by this user with exactly one link; once the lock
/// is taken, the file is truncated and the holder's pid is written to it in decimal with a
/// trailing newline ([`host_lock_holder_pid`]).
#[derive(Debug)]
pub struct HostLock {
    /// Holds the lock for as long as it stays open.
    _file: File,
    dir: PathBuf,
    id: (u64, u64),
}

impl HostLock {
    /// Takes the lock of `dir`, creating `dir` as `0700` when it is absent.
    ///
    /// # Errors
    ///
    /// [`IpcError::AlreadyRunning`] when another process holds it,
    /// [`IpcError::InsecureDirectory`] for a directory that is not private to this user or a lock
    /// file that is not a single-link regular file of this user, or the I/O error.
    pub fn acquire(dir: &Path) -> Result<Self, IpcError> {
        ensure_private_dir(dir)?;
        let file = open_lock_file_for_server(dir)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(IpcError::AlreadyRunning),
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        // Only the holder writes: a probe that reads a partial pid sees contention, not a pid.
        file.set_len(0)?;
        let pid = format!("{}\n", std::process::id());
        std::os::unix::fs::FileExt::write_all_at(&file, pid.as_bytes(), 0)?;
        let meta = file.metadata()?;
        Ok(Self {
            _file: file,
            dir: dir.to_path_buf(),
            id: (meta.dev(), meta.ino()),
        })
    }

    /// The socket directory this lock holds.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Checks that the directory is still private and that its `host.lock` is still the file
    /// this lock holds.
    fn verify(&self) -> Result<(), IpcError> {
        check_private_dir(&self.dir)?;
        let meta = fs::symlink_metadata(self.dir.join(LOCK_FILE))?;
        if (meta.dev(), meta.ino()) != self.id {
            return Err(IpcError::InsecureDirectory(format!(
                "{} was replaced",
                self.dir.join(LOCK_FILE).display()
            )));
        }
        Ok(())
    }
}

/// Whether a server holds the lock of `dir`, without creating or changing anything: `false`
/// when the directory or its lock file does not exist. It takes the lock for an instant
/// (`LOCK_EX | LOCK_NB`; held means `EWOULDBLOCK`), so an [`HostLock::acquire`] racing with it
/// may see [`IpcError::AlreadyRunning`]. The answer never depends on the pid in the file.
///
/// # Errors
///
/// [`IpcError::InsecureDirectory`] for an existing directory that is not private to this user
/// or a lock file that is not a single-link regular file of this user, or the I/O error.
pub fn host_lock_is_held(dir: &Path) -> Result<bool, IpcError> {
    match open_lock_probe(dir)? {
        Some(file) => probe_holds(&file),
        None => Ok(false),
    }
}

/// The pid of the server holding the lock of `dir`, read from the same descriptor the probe
/// locked: `None` when nobody holds it, and also while the holder has not finished writing its
/// pid (an empty or partial file is transient contention, not an answer). At most
/// [`MAX_LOCK_PID_BYTES`] are read.
///
/// # Errors
///
/// As [`host_lock_is_held`].
pub fn host_lock_holder_pid(dir: &Path) -> Result<Option<u32>, IpcError> {
    let Some(file) = open_lock_probe(dir)? else {
        return Ok(None);
    };
    if !probe_holds(&file)? {
        return Ok(None);
    }
    let mut buf = [0u8; MAX_LOCK_PID_BYTES];
    let mut filled = 0;
    while filled < buf.len() {
        match std::os::unix::fs::FileExt::read_at(&file, &mut buf[filled..], filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(parse_lock_pid(&buf[..filled]))
}

/// A complete pid record: decimal digits and one trailing newline, nothing else.
fn parse_lock_pid(bytes: &[u8]) -> Option<u32> {
    let digits = bytes.strip_suffix(b"\n")?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits)
        .ok()?
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
}

/// Whether a socket option failed only because the connection is shut down both ways: macOS
/// refuses `setsockopt` with `EINVAL` then. Reads on such a socket return what is buffered and
/// then end of stream, and writes fail, so no timeout is needed.
fn is_shut_down_both_ways(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EINVAL)
}

fn set_nosigpipe(fd: BorrowedFd<'_>) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: `fd` is an open socket; `on` is a readable `c_int` of the size passed.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw const on).cast(),
            libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The host's listening socket. Dropping it stops accepting and removes the socket file (when
/// it is still the one this server bound), then releases the lock it took itself, if any.
#[derive(Debug)]
pub struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
    socket_id: (u64, u64),
    requirement: PeerRequirement,
    /// The lock [`IpcServer::bind`] took; `None` under [`IpcServer::bind_with_lock`].
    lock: Option<HostLock>,
}

impl IpcServer {
    /// Binds the socket in `dir` and admits clients that satisfy `requirement`.
    ///
    /// # Errors
    ///
    /// [`IpcError::AlreadyRunning`] when another server holds the lock or still accepts on the
    /// socket, [`IpcError::InsecureDirectory`] for a directory another user could reach or a
    /// non-socket file at the socket path, or the I/O error.
    pub fn bind(dir: &Path, requirement: PeerRequirement) -> Result<Self, IpcError> {
        let lock = HostLock::acquire(dir)?;
        Self::bind_in(dir, requirement, Some(lock))
    }

    /// Binds the socket in the directory `lock` holds. The lock stays the caller's: drop this
    /// server first (it removes the socket), then the lock.
    ///
    /// # Errors
    ///
    /// As [`IpcServer::bind`]; [`IpcError::InsecureDirectory`] also when the directory is no
    /// longer private or its `host.lock` is no longer the locked file.
    pub fn bind_with_lock(lock: &HostLock, requirement: PeerRequirement) -> Result<Self, IpcError> {
        lock.verify()?;
        Self::bind_in(lock.dir(), requirement, None)
    }

    fn bind_in(
        dir: &Path,
        requirement: PeerRequirement,
        lock: Option<HostLock>,
    ) -> Result<Self, IpcError> {
        let path = dir.join(SOCKET_FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_socket() => {
                // Something left a socket. Only remove it if nobody accepts on it.
                match UnixStream::connect(&path) {
                    Ok(_) => return Err(IpcError::AlreadyRunning),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                        ) =>
                    {
                        match fs::remove_file(&path) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err.into()),
                        }
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(_) => {
                return Err(IpcError::InsecureDirectory(format!(
                    "{} exists and is not a socket",
                    path.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        let meta = fs::symlink_metadata(&path)?;
        Ok(Self {
            listener,
            path,
            socket_id: (meta.dev(), meta.ino()),
            requirement,
            lock,
        })
    }

    /// The socket's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Waits for the next client and authenticates it. A refused client is disconnected and the
    /// server keeps listening; call `accept` again.
    ///
    /// # Errors
    ///
    /// [`IpcError::PeerRejected`] for a client that fails authentication, or the I/O error.
    pub fn accept(&self) -> Result<Connection, IpcError> {
        let (stream, _) = self.listener.accept()?;
        Connection::authenticated(stream, &self.requirement)
    }

    /// [`IpcServer::accept`] for a protocol of its own: the client is authenticated against
    /// this server's requirement and nothing else is read or written, so the caller speaks its
    /// own preamble over raw frames ([`Connection::recv_raw_frame_limited`],
    /// [`Connection::send_raw_frame_until`]) instead of the CEF host's
    /// ([`Connection::accept_preamble`]).
    ///
    /// # Errors
    ///
    /// As [`IpcServer::accept`].
    pub fn accept_raw(&self) -> Result<Connection, IpcError> {
        self.accept()
    }

    /// [`IpcServer::accept_raw`], waiting at most `timeout` for a client, so a caller can look
    /// at a stop flag between waits without connecting to its own socket.
    ///
    /// # Errors
    ///
    /// As [`IpcServer::accept_timeout`].
    pub fn accept_raw_timeout(&self, timeout: Duration) -> Result<Connection, IpcError> {
        self.accept_timeout(timeout)
    }

    /// [`IpcServer::accept`], waiting at most `timeout` for a client.
    ///
    /// # Errors
    ///
    /// An [`io::ErrorKind::TimedOut`] I/O error when no client arrived in time, otherwise as
    /// [`IpcServer::accept`].
    pub fn accept_timeout(&self, timeout: Duration) -> Result<Connection, IpcError> {
        let mut poll = libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
        loop {
            // SAFETY: `poll` is one valid `pollfd` for an open descriptor.
            let rc = unsafe { libc::poll(&raw mut poll, 1, millis) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err.into());
            }
            if rc == 0 {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
            return self.accept();
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        // Remove the socket only if it is still the one this server bound.
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && (meta.dev(), meta.ino()) == self.socket_id
        {
            let _ = fs::remove_file(&self.path);
        }
        // Only then may another server take the directory.
        drop(self.lock.take());
    }
}

/// Connects to the host socket in `dir` and authenticates the server against `requirement`.
///
/// # Errors
///
/// [`IpcError::InsecureDirectory`] when `dir` is not a private directory of this user,
/// [`IpcError::PeerRejected`] when the server fails authentication, or the I/O error.
pub fn connect(dir: &Path, requirement: &PeerRequirement) -> Result<Connection, IpcError> {
    check_private_dir(dir)?;
    let stream = UnixStream::connect(dir.join(SOCKET_FILE))?;
    Connection::authenticated(stream, requirement)
}

/// How long a read may take and what may cancel it: an absolute `deadline` (`None`: none) and
/// a `cancel` flag looked at between poll slices.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadLimit<'a> {
    /// When the read gives up with [`IpcError::TimedOut`].
    pub deadline: Option<Instant>,
    /// Set from another thread to give up with [`IpcError::Cancelled`].
    pub cancel: Option<&'a AtomicBool>,
}

impl<'a> ReadLimit<'a> {
    /// A read that must finish by `deadline` unless `cancel` is set first.
    #[must_use]
    pub fn new(deadline: Instant, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            deadline: Some(deadline),
            cancel,
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }
}

/// How long one poll slice of a limited read waits before it looks at the cancel flag again.
const READ_SLICE: Duration = Duration::from_millis(25);

/// An independent handle on a connection's socket that only closes it
/// ([`Connection::shutdown_handle`]). It shares no lock with the connection, so it closes the
/// socket even while another thread is blocked writing on it.
#[derive(Debug)]
pub struct ShutdownHandle {
    stream: UnixStream,
}

impl ShutdownHandle {
    /// Closes both directions of the socket: a blocked write fails, a blocked read ends, and the
    /// peer sees end of stream.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// One received message.
pub struct Received {
    /// The payload.
    pub payload: Vec<u8>,
    /// The descriptor that came with it, if any.
    pub fd: Option<OwnedFd>,
}

impl std::fmt::Debug for Received {
    // A payload may carry credentials or document secrets: only its length is shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Received")
            .field("payload", &format_args!("<{} bytes>", self.payload.len()))
            .field("fd", &self.fd)
            .finish()
    }
}

/// An authenticated connection. Use one thread to send and one to receive (see
/// [`Connection::try_clone`]); a single `Connection` must not send from two threads at once.
#[derive(Debug)]
pub struct Connection {
    stream: UnixStream,
    peer: PeerIdentity,
    /// The token `peer` was identified by. The socket no longer gives it once the peer closed.
    token: AuditToken,
    /// The time each send may take, end to end; `None` waits forever.
    write_timeout: Option<Duration>,
    /// `SO_SNDTIMEO` may be set on the socket (the option is shared with every clone).
    send_timeout_set: bool,
    /// Set once a send or receive was cut mid-frame; shared with every clone.
    poisoned: Arc<AtomicBool>,
}

/// What a client's first frame asked of the server ([`Connection::accept_preamble`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstFrame {
    /// A matching `HELLO`: the server answered with its own and control messages may flow.
    Hello,
    /// A `SHUTDOWN` instead of a `HELLO`, with its reason; the server said nothing back.
    Shutdown(ShutdownReason),
}

impl Connection {
    fn authenticated(stream: UnixStream, requirement: &PeerRequirement) -> Result<Self, IpcError> {
        match set_nosigpipe(stream.as_fd()) {
            // A peer that already left: every write fails with `EPIPE` before it could raise
            // `SIGPIPE`, which Rust programs (and the host, explicitly) ignore anyway.
            Err(err) if is_shut_down_both_ways(&err) => {}
            result => result?,
        }
        let (peer, token) = auth::authenticate(stream.as_fd(), requirement)?;
        Ok(Self {
            stream,
            peer,
            token,
            write_timeout: None,
            send_timeout_set: false,
            poisoned: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether a send or receive on this connection or a clone was cut mid-frame (see the module
    /// docs): every later one fails with [`IpcError::Poisoned`].
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    fn check_poisoned(&self) -> Result<(), IpcError> {
        if self.is_poisoned() {
            Err(IpcError::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Marks the stream cut mid-frame and shuts it down both ways, so the peer and every clone
    /// see it end, then hands back `err`, the failure that cut it.
    fn poison(&self, err: IpcError) -> IpcError {
        self.poisoned.store(true, Ordering::Release);
        self.shutdown();
        err
    }

    /// The authenticated peer.
    #[must_use]
    pub fn peer(&self) -> &PeerIdentity {
        &self.peer
    }

    /// The code the peer's process runs, as the kernel validated it (not as its executable on
    /// disk says now, which [`PeerIdentity::cdhash`] reflects: a binary rebuilt at the same path
    /// changes that one for a process still running the old build). Asked with the audit token
    /// the peer was authenticated by, so it answers only for that process, and still does after
    /// the peer closed the socket.
    #[must_use]
    pub fn peer_running_code(&self) -> RunningCode {
        auth::running_code(&self.token)
    }

    /// Whether the peer closed its end of the socket (its process may still run).
    #[must_use]
    pub fn peer_closed(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` is one valid `pollfd` for an open descriptor; a zero timeout never waits.
        let ready = unsafe { libc::poll(&raw mut poll, 1, 0) };
        ready > 0 && poll.revents & libc::POLLHUP != 0
    }

    /// A second handle on the same connection, for a dedicated receive thread.
    ///
    /// # Errors
    ///
    /// The I/O error from duplicating the socket.
    pub fn try_clone(&self) -> Result<Self, IpcError> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            peer: self.peer.clone(),
            token: self.token,
            write_timeout: self.write_timeout,
            // The option is shared: the clone cannot know whether it is set.
            send_timeout_set: true,
            poisoned: Arc::clone(&self.poisoned),
        })
    }

    /// Sets how long [`Connection::recv`] waits; `None` waits forever.
    ///
    /// # Errors
    ///
    /// The I/O error from `setsockopt`.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        match self.stream.set_read_timeout(timeout) {
            // A read can no longer block.
            Err(err) if is_shut_down_both_ways(&err) => Ok(()),
            result => Ok(result?),
        }
    }

    /// Sets how long each [`Connection::send`] may take in all, from its first write to its
    /// last; `None` waits forever. A send that runs out of time fails with
    /// [`IpcError::Disconnected`]; once part of its frame was written, the connection is
    /// poisoned (see the module docs).
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    /// Closes both directions; the peer's next `recv` reports [`IpcError::Disconnected`].
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// An independent handle that can close this connection from any thread without the
    /// connection itself ([`ShutdownHandle`]).
    ///
    /// # Errors
    ///
    /// The I/O error from duplicating the socket.
    pub fn shutdown_handle(&self) -> Result<ShutdownHandle, IpcError> {
        Ok(ShutdownHandle {
            stream: self.stream.try_clone()?,
        })
    }

    /// Sends `payload` with an optional descriptor.
    ///
    /// # Errors
    ///
    /// [`IpcError::Codec`] for a payload over the size limit, [`IpcError::Disconnected`] when the
    /// peer is gone, [`IpcError::Poisoned`] after an earlier cut frame, or the I/O error. A
    /// failure after part of the frame was written poisons the connection.
    pub fn send(&mut self, payload: &[u8], fd: Option<BorrowedFd<'_>>) -> Result<(), IpcError> {
        let deadline = self.write_timeout.map(|timeout| Instant::now() + timeout);
        self.send_until(payload, fd, deadline)
    }

    /// [`Connection::send`] that must finish by `deadline` (`None`: no deadline). The deadline
    /// is absolute: each write waits for room only for the time left, so partial writes cannot
    /// extend it.
    ///
    /// # Errors
    ///
    /// As [`Connection::send`]; [`IpcError::Disconnected`] also when the deadline passes before
    /// the whole frame is written (once part of it was, the connection is poisoned).
    pub fn send_until(
        &mut self,
        payload: &[u8],
        fd: Option<BorrowedFd<'_>>,
        deadline: Option<Instant>,
    ) -> Result<(), IpcError> {
        self.check_poisoned()?;
        if payload.len() > MAX_MESSAGE_BYTES {
            return Err(IpcError::Codec(conn_web_proto::CodecError::TooLarge(
                payload.len(),
            )));
        }
        let len = u32::try_from(payload.len()).map_err(|_| IpcError::Malformed("length"))?;
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(&len.to_le_bytes());
        header[4] = u8::from(fd.is_some());
        let raw_fd = fd.map(|fd| fd.as_raw_fd());
        match deadline {
            None if self.send_timeout_set => {
                // A send without a deadline waits as long as it takes.
                set_or_disconnected(self.stream.set_write_timeout(None))?;
                self.send_timeout_set = false;
            }
            None => {}
            Some(_) => self.send_timeout_set = true,
        }
        let mut sent = 0usize;
        send_frame(&self.stream, &header, payload, raw_fd, deadline, &mut sent)
            .map_err(|err| if sent > 0 { self.poison(err) } else { err })
    }

    /// Receives the next message.
    ///
    /// # Errors
    ///
    /// [`IpcError::Disconnected`] when the peer closed the connection between messages,
    /// [`IpcError::Malformed`] for a truncated or ill-formed message (its descriptors are closed),
    /// [`IpcError::Poisoned`] after an earlier cut frame, or the I/O error (a timeout as
    /// [`io::ErrorKind::WouldBlock`]). A failure after part of a frame was read poisons the
    /// connection; a whole frame refused for what it holds leaves it aligned on the next one.
    pub fn recv(&mut self) -> Result<Received, IpcError> {
        self.recv_limited(ReadLimit::default())
    }

    /// [`Connection::recv`] within `limit`: the whole frame, header and payload, must arrive by
    /// its deadline, however the peer splits it, and a cancel ends the wait within a poll slice.
    ///
    /// # Errors
    ///
    /// As [`Connection::recv`]; [`IpcError::TimedOut`] once the deadline passes and
    /// [`IpcError::Cancelled`] once the flag is set. Before the frame's first byte arrived either
    /// may be retried; after it, the connection is poisoned. Never resumes a partial frame.
    pub fn recv_limited(&mut self, limit: ReadLimit<'_>) -> Result<Received, IpcError> {
        self.check_poisoned()?;
        let mut progress = FrameProgress::default();
        self.recv_frame(limit, &mut progress).map_err(|err| {
            if progress.consumed > 0 && !progress.complete {
                self.poison(err)
            } else {
                err
            }
        })
    }

    /// One frame for [`Connection::recv_limited`], recording in `progress` how far it got.
    fn recv_frame(
        &self,
        limit: ReadLimit<'_>,
        progress: &mut FrameProgress,
    ) -> Result<Received, IpcError> {
        let mut fds = Vec::new();
        let mut header = [0u8; HEADER_LEN];
        let consumed = &mut progress.consumed;
        match recv_exact(self.stream.as_fd(), &mut header, &mut fds, limit, consumed)? {
            0 => return Err(IpcError::Disconnected),
            n if n < HEADER_LEN => return Err(IpcError::Malformed("truncated header")),
            _ => {}
        }
        let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let len = usize::try_from(len).map_err(|_| IpcError::Malformed("length"))?;
        if len > MAX_MESSAGE_BYTES {
            // The stream cannot be resynchronized past an absurd length; drop the connection.
            return Err(IpcError::Malformed("message over the size limit"));
        }
        // Read the whole frame before judging the rest of the header, so a refused message
        // leaves the stream aligned on the next one.
        let mut payload = vec![0u8; len];
        if recv_exact(self.stream.as_fd(), &mut payload, &mut fds, limit, consumed)? < len {
            return Err(IpcError::Malformed("truncated payload"));
        }
        // The whole frame is in: what follows refuses it but leaves the stream aligned.
        progress.complete = true;
        let declared = header[4];
        if header[5..] != [0, 0, 0] {
            return Err(IpcError::Malformed("reserved header bytes"));
        }
        if declared > MAX_FDS_PER_MESSAGE {
            return Err(IpcError::Malformed("too many descriptors declared"));
        }
        if fds.len() != usize::from(declared) {
            // `fds` drops here, closing whatever arrived.
            return Err(IpcError::Malformed(
                "descriptor count does not match the header",
            ));
        }
        Ok(Received {
            payload,
            fd: fds.pop(),
        })
    }

    /// Sends one raw frame of `payload` bytes, without a descriptor, that must be written whole
    /// by `deadline` (`None`: no deadline). The payload is opaque here: another protocol frames
    /// its own messages in it.
    ///
    /// # Errors
    ///
    /// As [`Connection::send_until`]: [`IpcError::Codec`] for a payload over the
    /// 4 MiB frame limit, [`IpcError::Disconnected`] when the peer is gone or the deadline passed
    /// (the stream is then cut mid-frame: drop the connection).
    pub fn send_raw_frame_until(
        &mut self,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), IpcError> {
        self.send_until(payload, None, deadline)
    }

    /// Receives one raw frame within `limit` ([`Connection::recv_limited`]) and returns its
    /// payload. A frame that carries a descriptor is refused (the descriptor is closed).
    ///
    /// # Errors
    ///
    /// As [`Connection::recv_limited`]; [`IpcError::Malformed`] for a frame with a descriptor.
    pub fn recv_raw_frame_limited(&mut self, limit: ReadLimit<'_>) -> Result<Vec<u8>, IpcError> {
        let received = self.recv_limited(limit)?;
        if received.fd.is_some() {
            return Err(IpcError::Malformed("unexpected descriptor"));
        }
        Ok(received.payload)
    }

    /// Encodes and sends `message` with an optional descriptor.
    ///
    /// # Errors
    ///
    /// As [`Connection::send`], or [`IpcError::Codec`] when encoding fails.
    pub fn send_message<T: Serialize>(
        &mut self,
        message: &T,
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<(), IpcError> {
        let bytes = conn_web_proto::encode(message)?;
        self.send(&bytes, fd)
    }

    /// Encodes and sends `message` by `deadline` ([`Connection::send_until`]).
    ///
    /// # Errors
    ///
    /// As [`Connection::send_until`], or [`IpcError::Codec`] when encoding fails.
    pub fn send_message_until<T: Serialize>(
        &mut self,
        message: &T,
        fd: Option<BorrowedFd<'_>>,
        deadline: Instant,
    ) -> Result<(), IpcError> {
        let bytes = conn_web_proto::encode(message)?;
        self.send_until(&bytes, fd, Some(deadline))
    }

    /// Sends the preamble's `SHUTDOWN` with `reason` and keeps the connection open. A client
    /// that replaces a host sends `SHUTDOWN` (`replaced`) as its first frame instead of a
    /// `HELLO` ([`Connection::accept_preamble`]).
    ///
    /// # Errors
    ///
    /// As [`Connection::send`].
    pub fn send_shutdown(&mut self, reason: ShutdownReason) -> Result<(), IpcError> {
        self.send_message(&Preamble::Shutdown { reason }, None)
    }

    /// Receives and decodes the next message.
    ///
    /// # Errors
    ///
    /// As [`Connection::recv`], or [`IpcError::Codec`] when decoding fails.
    pub fn recv_message<T: DeserializeOwned>(&mut self) -> Result<(T, Option<OwnedFd>), IpcError> {
        let received = self.recv()?;
        Ok((conn_web_proto::decode(&received.payload)?, received.fd))
    }

    /// Exchanges `HELLO`s and requires an exact match. On a mismatch it sends `SHUTDOWN` with the
    /// reason and fails; a peer that sends `SHUTDOWN` instead fails with its reason.
    ///
    /// # Errors
    ///
    /// [`IpcError::Handshake`] on a mismatch or a malformed `HELLO`,
    /// [`IpcError::PeerShutdown`] when the peer refused, or the transport error.
    pub fn handshake(&mut self, local: &Hello) -> Result<(), IpcError> {
        self.handshake_limited(local, ReadLimit::default())
    }

    /// [`Connection::handshake`] within `limit`: the `HELLO` must be written and the peer's
    /// answer read by the deadline, and a cancel ends it.
    ///
    /// # Errors
    ///
    /// As [`Connection::handshake`]; [`IpcError::TimedOut`] or [`IpcError::Cancelled`] (a
    /// `HELLO` not written in time as [`IpcError::Disconnected`]).
    pub fn handshake_limited(
        &mut self,
        local: &Hello,
        limit: ReadLimit<'_>,
    ) -> Result<(), IpcError> {
        let message = conn_web_proto::encode(&Preamble::Hello(local.clone()))?;
        match limit.deadline {
            Some(deadline) => self.send_until(&message, None, Some(deadline))?,
            None => self.send(&message, None)?,
        }
        let received = self.recv_limited(limit)?;
        if received.fd.is_some() {
            return self.refuse(ShutdownReason::MalformedHello);
        }
        match conn_web_proto::decode::<Preamble>(&received.payload) {
            Ok(Preamble::Hello(remote)) => match conn_web_proto::negotiate(local, &remote) {
                Ok(()) => Ok(()),
                Err(reason) => self.refuse(reason),
            },
            Ok(Preamble::Shutdown { reason }) => Err(IpcError::PeerShutdown(reason)),
            Err(_) => self.refuse(ShutdownReason::MalformedHello),
        }
    }

    fn refuse(&mut self, reason: ShutdownReason) -> Result<(), IpcError> {
        let _ = self.send_message(&Preamble::Shutdown { reason }, None);
        Err(IpcError::Handshake(reason))
    }

    /// The server's side of the handshake: reads the client's first frame, waiting at most
    /// `timeout`, before it sends anything, so a client that writes one frame and closes at
    /// once is still heard.
    ///
    /// - A `HELLO` gets this server's `HELLO` back (what [`Connection::handshake`] expects). On
    ///   a mismatch, or a first frame that is no preamble or carries a descriptor, the `HELLO`
    ///   is followed by `SHUTDOWN` with the reason and this fails.
    /// - A `SHUTDOWN` is returned as [`FirstFrame::Shutdown`] with nothing sent back; the caller
    ///   decides (the host acknowledges `replaced` with its own `SHUTDOWN`).
    ///
    /// The replies must be written within `timeout` of the call too. The read timeout is
    /// cleared again before this returns.
    ///
    /// # Errors
    ///
    /// [`IpcError::Handshake`] on a refused first frame, or the transport error (a client that
    /// sent nothing in time as an [`io::ErrorKind::WouldBlock`] I/O error).
    pub fn accept_preamble(
        &mut self,
        local: &Hello,
        timeout: Duration,
    ) -> Result<FirstFrame, IpcError> {
        let deadline = Instant::now() + timeout;
        self.set_read_timeout(Some(timeout))?;
        let received = self.recv();
        self.set_read_timeout(None)?;
        let received = received?;
        let verdict = if received.fd.is_some() {
            Err(ShutdownReason::MalformedHello)
        } else {
            match conn_web_proto::decode::<Preamble>(&received.payload) {
                Ok(Preamble::Hello(remote)) => conn_web_proto::negotiate(local, &remote),
                Ok(Preamble::Shutdown { reason }) => return Ok(FirstFrame::Shutdown(reason)),
                Err(_) => Err(ShutdownReason::MalformedHello),
            }
        };
        self.send_message_until(&Preamble::Hello(local.clone()), None, deadline)?;
        match verdict {
            Ok(()) => Ok(FirstFrame::Hello),
            Err(reason) => {
                let _ = self.send_message_until(&Preamble::Shutdown { reason }, None, deadline);
                Err(IpcError::Handshake(reason))
            }
        }
    }

    /// Sends `SHUTDOWN` and closes the connection.
    pub fn close(mut self, reason: ShutdownReason) {
        let _ = self.send_message(&Preamble::Shutdown { reason }, None);
        self.shutdown();
    }

    /// Sends `SHUTDOWN` if it can be written by `deadline`, then closes the connection either
    /// way. A deadline already past closes at once without writing.
    pub fn close_until(mut self, reason: ShutdownReason, deadline: Instant) {
        if Instant::now() < deadline {
            let _ = self.send_message_until(&Preamble::Shutdown { reason }, None, deadline);
        }
        self.shutdown();
    }
}

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// How far one [`Connection::recv_limited`] got into its frame.
#[derive(Default)]
struct FrameProgress {
    /// Bytes of the frame taken off the socket.
    consumed: usize,
    /// Header and payload were read whole.
    complete: bool,
}

/// `CMSG_SPACE` for `count` descriptors.
fn cmsg_space(count: usize) -> usize {
    let bytes = u32::try_from(count * size_of::<RawFd>()).unwrap_or(u32::MAX);
    // SAFETY: `CMSG_SPACE` is pure arithmetic on its argument.
    usize::try_from(unsafe { libc::CMSG_SPACE(bytes) }).unwrap_or(usize::MAX)
}

/// Waits until `socket` has room to write or `deadline` passes; `false` when it passed.
fn wait_writable(socket: BorrowedFd<'_>, deadline: Instant) -> Result<bool, IpcError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        // Rounded up, so the wait never ends just before the deadline and spins.
        let millis =
            libc::c_int::try_from(left.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: `poll` is one valid `pollfd` for an open descriptor.
        let rc = unsafe { libc::poll(&raw mut poll, 1, millis) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if rc > 0 {
            // Writable, or hung up: the next write says which.
            return Ok(true);
        }
    }
}

/// A socket option result, with a connection shut down both ways as [`IpcError::Disconnected`].
fn set_or_disconnected(result: io::Result<()>) -> Result<(), IpcError> {
    match result {
        Err(err) if is_shut_down_both_ways(&err) => Err(IpcError::Disconnected),
        result => Ok(result?),
    }
}

/// The socket's send low-water mark: `POLLOUT` means at least this much fits without waiting.
fn send_low_water(socket: BorrowedFd<'_>) -> usize {
    let mut value: libc::c_int = 0;
    let mut len = libc::socklen_t::try_from(size_of::<libc::c_int>()).unwrap_or(4);
    // SAFETY: `socket` is open; `value` is writable for `len` bytes.
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDLOWAT,
            (&raw mut value).cast(),
            &raw mut len,
        )
    };
    // One byte always fits after `POLLOUT`; the default mark is 2048.
    if rc == 0 {
        usize::try_from(value).unwrap_or(1).max(1)
    } else {
        1
    }
}

fn send_frame(
    stream: &UnixStream,
    header: &[u8; HEADER_LEN],
    payload: &[u8],
    fd: Option<RawFd>,
    deadline: Option<Instant>,
    sent: &mut usize,
) -> Result<(), IpcError> {
    let socket = stream.as_fd();
    // With a deadline, each write is cut to what `POLLOUT` promises fits.
    let chunk = if deadline.is_some() {
        send_low_water(socket)
    } else {
        usize::MAX
    };
    // `u64` storage keeps the control buffer aligned for `cmsghdr`.
    let mut control = [0u64; 4];
    let total = HEADER_LEN + payload.len();
    while *sent < total {
        if let Some(deadline) = deadline {
            // Absolute: whatever earlier writes took comes out of what is left.
            if !wait_writable(socket, deadline)? {
                return Err(IpcError::Disconnected);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(IpcError::Disconnected);
            }
            set_or_disconnected(stream.set_write_timeout(Some(left)))?;
        }
        let mut budget = chunk;
        let mut iov = [
            libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            },
            libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            },
        ];
        let mut iov_count = 0usize;
        if *sent < HEADER_LEN {
            let len = (HEADER_LEN - *sent).min(budget);
            iov[0] = libc::iovec {
                iov_base: header[*sent..].as_ptr().cast_mut().cast(),
                iov_len: len,
            };
            budget -= len;
            iov_count = 1;
        }
        let payload_start = sent.saturating_sub(HEADER_LEN);
        if payload_start < payload.len() && budget > 0 {
            iov[iov_count] = libc::iovec {
                iov_base: payload[payload_start..].as_ptr().cast_mut().cast(),
                iov_len: (payload.len() - payload_start).min(budget),
            };
            iov_count += 1;
        }
        // SAFETY: `msghdr` is plain data; all-zero is a valid empty header.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = libc::c_int::try_from(iov_count).unwrap_or(0);
        if let (0, Some(fd)) = (*sent, fd) {
            let space = cmsg_space(1);
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = libc::socklen_t::try_from(space).unwrap_or(0);
            // SAFETY: `msg_control` points at `control`, at least `space` bytes and aligned for
            // `cmsghdr`, so `CMSG_FIRSTHDR` is non-null and the header and one descriptor fit.
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(u32::try_from(size_of::<RawFd>()).unwrap_or(4));
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
            }
        }
        // SAFETY: `msg` describes live buffers (`header`, `payload`, `control`) that outlive the
        // call; `socket` is open.
        let n = unsafe { libc::sendmsg(socket.as_raw_fd(), &raw const msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                // `EAGAIN` is the `SO_SNDTIMEO` backstop: the time is up.
                io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut => {
                    return Err(IpcError::Disconnected);
                }
                _ => return Err(err.into()),
            }
        }
        *sent += usize::try_from(n).unwrap_or(0);
    }
    Ok(())
}

/// Waits until `socket` has something to read (or the peer hung up) within `limit`, polling in
/// slices of [`READ_SLICE`] so a cancel is seen promptly.
fn wait_readable(socket: BorrowedFd<'_>, limit: ReadLimit<'_>) -> Result<(), IpcError> {
    loop {
        if limit.cancelled() {
            return Err(IpcError::Cancelled);
        }
        let slice = match limit.deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(IpcError::TimedOut);
                }
                left.min(READ_SLICE)
            }
            None => READ_SLICE,
        };
        // Rounded up, so a slice never ends just before the deadline and spins.
        let millis =
            libc::c_int::try_from(slice.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX);
        let mut poll = libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` is one valid `pollfd` for an open descriptor.
        let rc = unsafe { libc::poll(&raw mut poll, 1, millis) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if rc > 0 {
            // Readable, or hung up: the next `recvmsg` says which, without blocking.
            return Ok(());
        }
    }
}

/// Fills `buf` from the socket, collecting every descriptor that arrives into `fds` (closed on
/// close-on-exec). Returns the bytes read: less than `buf.len()` only at end of stream. Every
/// byte taken off the socket is added to `consumed`, also when the call then fails.
fn recv_exact(
    socket: BorrowedFd<'_>,
    buf: &mut [u8],
    fds: &mut Vec<OwnedFd>,
    limit: ReadLimit<'_>,
    consumed: &mut usize,
) -> Result<usize, IpcError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if limit.deadline.is_some() || limit.cancel.is_some() {
            wait_readable(socket, limit)?;
        }
        let mut control = [0u64; 16];
        let space = cmsg_space(RECV_FD_CAPACITY);
        debug_assert!(space <= size_of_val(&control), "control buffer fits");
        let mut iov = libc::iovec {
            iov_base: buf[filled..].as_mut_ptr().cast(),
            iov_len: buf.len() - filled,
        };
        // SAFETY: `msghdr` is plain data; all-zero is a valid empty header.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::socklen_t::try_from(space).unwrap_or(0);
        // SAFETY: `msg` describes `buf[filled..]` and `control`, both live and writable for the
        // lengths given; `socket` is open.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::ConnectionReset => return Err(IpcError::Disconnected),
                _ => return Err(err.into()),
            }
        }
        let read = usize::try_from(n).unwrap_or(0);
        *consumed += read;
        let mut malformed = None;
        // SAFETY: after `recvmsg`, `msg.msg_control`/`msg_controllen` describe the control data
        // the kernel wrote into `control`; `CMSG_FIRSTHDR`/`CMSG_NXTHDR` stay within it. Each
        // `SCM_RIGHTS` descriptor is a fresh descriptor this process now owns, so it is wrapped
        // in `OwnedFd` exactly once.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let header = libc::CMSG_LEN(0) as usize;
                    let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(header);
                    let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                    for index in 0..data_len / size_of::<RawFd>() {
                        let raw = std::ptr::read_unaligned(data.add(index));
                        if raw >= 0 {
                            libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                } else {
                    malformed = Some("unexpected control message");
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            malformed = Some("descriptors truncated");
        }
        if let Some(reason) = malformed {
            return Err(IpcError::Malformed(reason));
        }
        if read == 0 {
            return Ok(filled);
        }
        filled += read;
    }
    Ok(filled)
}

/// Sends raw bytes and descriptors without framing, for tests that forge malformed messages.
#[doc(hidden)]
pub fn send_raw_for_tests(
    connection: &Connection,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<(), IpcError> {
    let mut control = [0u64; 16];
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: `msghdr` is plain data; all-zero is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let space = cmsg_space(fds.len());
        if space > size_of_val(&control) {
            return Err(IpcError::Malformed("too many descriptors"));
        }
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::socklen_t::try_from(space).unwrap_or(0);
        // SAFETY: `control` holds `space` bytes aligned for `cmsghdr`, enough for the header and
        // every descriptor written below.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len =
                libc::CMSG_LEN(u32::try_from(fds.len() * size_of::<RawFd>()).unwrap_or(0));
            let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
            for (index, fd) in fds.iter().enumerate() {
                std::ptr::write_unaligned(data.add(index), fd.as_raw_fd());
            }
        }
    }
    // SAFETY: `msg` describes live buffers that outlive the call; the socket is open.
    let n = unsafe { libc::sendmsg(connection.stream.as_raw_fd(), &raw const msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if usize::try_from(n).ok() != Some(bytes.len()) {
        return Err(IpcError::Malformed("short raw send"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
