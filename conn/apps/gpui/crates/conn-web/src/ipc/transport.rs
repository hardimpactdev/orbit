//! The private, authenticated Unix socket between Commander and the CEF host.
//!
//! - The socket lives in a directory of its own that must be `0700` and owned by this user.
//! - A lock file beside it admits one server: a second `bind` fails with
//!   [`IpcError::AlreadyRunning`] instead of stealing the socket.
//! - A socket file left by a dead server is probed before it is removed: only a socket nobody
//!   accepts on is stale. A regular file in its place is never removed.
//! - Both ends authenticate the other (see [`super::auth`]) before any message is read.
//! - Messages are framed as an 8-byte header (`u32` little-endian length, `u8` descriptor count,
//!   three zero bytes) and the payload. A message carries at most one descriptor in
//!   `SCM_RIGHTS`, attached to its first byte. A message whose descriptors do not match its
//!   header, or that carries any other control data, is refused, and every descriptor that came
//!   with it is closed.
//!
//! macOS has no `SOCK_CLOEXEC` or `MSG_CMSG_CLOEXEC`: the listener, accepted sockets and received
//! descriptors get close-on-exec just after they are created, so a process spawned by another
//! thread in that window inherits them. The host must bind before it spawns helper processes,
//! or a helper could keep the socket alive (and the next host would see it as running).

use super::IpcError;
use super::auth::{self, PeerIdentity, PeerRequirement};
use conn_web_proto::{Hello, MAX_MESSAGE_BYTES, Preamble, ShutdownReason};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The socket file inside the socket directory.
pub const SOCKET_FILE: &str = "host.sock";
/// The lock file inside the socket directory.
pub const LOCK_FILE: &str = "host.lock";

const HEADER_LEN: usize = 8;
/// Descriptors one message may carry.
const MAX_FDS_PER_MESSAGE: u8 = 1;
/// Room in the control buffer: enough to see (and close) a few extra descriptors.
const RECV_FD_CAPACITY: usize = 8;

/// The socket directory for this build: `$TMPDIR/com.nckrtl.conn.cef-host` in release builds and
/// `$TMPDIR/com.nckrtl.conn.cef-host.dev` in development builds, so the two never meet.
#[must_use]
pub fn default_socket_dir() -> PathBuf {
    let name = if crate::official::COMPILED_OFFICIAL_RELEASE {
        "com.nckrtl.conn.cef-host"
    } else {
        "com.nckrtl.conn.cef-host.dev"
    };
    std::env::temp_dir().join(name)
}

/// Creates `dir` as `0700`, or checks that an existing one is a real directory owned by this
/// user with exactly mode `0700`.
fn ensure_private_dir(dir: &Path) -> Result<(), IpcError> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    let meta = fs::symlink_metadata(dir)?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() {
        return Err(IpcError::InsecureDirectory(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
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

/// The host's listening socket. Dropping it removes the socket file (when it is still the one
/// this server bound) and releases the lock.
#[derive(Debug)]
pub struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
    socket_id: (u64, u64),
    requirement: PeerRequirement,
    _lock: File,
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
        ensure_private_dir(dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(dir.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(IpcError::AlreadyRunning),
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }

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
            _lock: lock,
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
    }
}

/// Connects to the host socket in `dir` and authenticates the server against `requirement`.
///
/// # Errors
///
/// [`IpcError::InsecureDirectory`] when `dir` is not a private directory of this user,
/// [`IpcError::PeerRejected`] when the server fails authentication, or the I/O error.
pub fn connect(dir: &Path, requirement: &PeerRequirement) -> Result<Connection, IpcError> {
    let meta = fs::symlink_metadata(dir)?;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || meta.uid() != euid || meta.mode() & 0o077 != 0 {
        return Err(IpcError::InsecureDirectory(format!(
            "{} is not a private directory of this user",
            dir.display()
        )));
    }
    let stream = UnixStream::connect(dir.join(SOCKET_FILE))?;
    Connection::authenticated(stream, requirement)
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
}

impl Connection {
    fn authenticated(stream: UnixStream, requirement: &PeerRequirement) -> Result<Self, IpcError> {
        set_nosigpipe(stream.as_fd())?;
        let peer = auth::authenticate(stream.as_fd(), requirement)?;
        Ok(Self { stream, peer })
    }

    /// The authenticated peer.
    #[must_use]
    pub fn peer(&self) -> &PeerIdentity {
        &self.peer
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
        })
    }

    /// Sets how long [`Connection::recv`] waits; `None` waits forever.
    ///
    /// # Errors
    ///
    /// The I/O error from `setsockopt`.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        Ok(self.stream.set_read_timeout(timeout)?)
    }

    /// Closes both directions; the peer's next `recv` reports [`IpcError::Disconnected`].
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// Sends `payload` with an optional descriptor.
    ///
    /// # Errors
    ///
    /// [`IpcError::Codec`] for a payload over the size limit, [`IpcError::Disconnected`] when the
    /// peer is gone, or the I/O error.
    pub fn send(&mut self, payload: &[u8], fd: Option<BorrowedFd<'_>>) -> Result<(), IpcError> {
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
        send_frame(self.stream.as_fd(), &header, payload, raw_fd)
    }

    /// Receives the next message.
    ///
    /// # Errors
    ///
    /// [`IpcError::Disconnected`] when the peer closed the connection between messages,
    /// [`IpcError::Malformed`] for a truncated or ill-formed message (its descriptors are closed),
    /// or the I/O error (a timeout as [`io::ErrorKind::WouldBlock`]).
    pub fn recv(&mut self) -> Result<Received, IpcError> {
        let mut fds = Vec::new();
        let mut header = [0u8; HEADER_LEN];
        match recv_exact(self.stream.as_fd(), &mut header, &mut fds)? {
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
        if recv_exact(self.stream.as_fd(), &mut payload, &mut fds)? < len {
            return Err(IpcError::Malformed("truncated payload"));
        }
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
        self.send_message(&Preamble::Hello(local.clone()), None)?;
        let received = self.recv()?;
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

    /// Sends `SHUTDOWN` and closes the connection.
    pub fn close(mut self, reason: ShutdownReason) {
        let _ = self.send_message(&Preamble::Shutdown { reason }, None);
        self.shutdown();
    }
}

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// `CMSG_SPACE` for `count` descriptors.
fn cmsg_space(count: usize) -> usize {
    let bytes = u32::try_from(count * size_of::<RawFd>()).unwrap_or(u32::MAX);
    // SAFETY: `CMSG_SPACE` is pure arithmetic on its argument.
    usize::try_from(unsafe { libc::CMSG_SPACE(bytes) }).unwrap_or(usize::MAX)
}

fn send_frame(
    socket: BorrowedFd<'_>,
    header: &[u8; HEADER_LEN],
    payload: &[u8],
    fd: Option<RawFd>,
) -> Result<(), IpcError> {
    // `u64` storage keeps the control buffer aligned for `cmsghdr`.
    let mut control = [0u64; 4];
    let total = HEADER_LEN + payload.len();
    let mut sent = 0usize;
    while sent < total {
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
        if sent < HEADER_LEN {
            iov[0] = libc::iovec {
                iov_base: header[sent..].as_ptr().cast_mut().cast(),
                iov_len: HEADER_LEN - sent,
            };
            iov_count = 1;
        }
        let payload_start = sent.saturating_sub(HEADER_LEN);
        if payload_start < payload.len() {
            iov[iov_count] = libc::iovec {
                iov_base: payload[payload_start..].as_ptr().cast_mut().cast(),
                iov_len: payload.len() - payload_start,
            };
            iov_count += 1;
        }
        // SAFETY: `msghdr` is plain data; all-zero is a valid empty header.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = libc::c_int::try_from(iov_count).unwrap_or(0);
        if let (0, Some(fd)) = (sent, fd) {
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
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                    return Err(IpcError::Disconnected);
                }
                _ => return Err(err.into()),
            }
        }
        sent += usize::try_from(n).unwrap_or(0);
    }
    Ok(())
}

/// Fills `buf` from the socket, collecting every descriptor that arrives into `fds` (closed on
/// close-on-exec). Returns the bytes read: less than `buf.len()` only at end of stream.
fn recv_exact(
    socket: BorrowedFd<'_>,
    buf: &mut [u8],
    fds: &mut Vec<OwnedFd>,
) -> Result<usize, IpcError> {
    let mut filled = 0usize;
    while filled < buf.len() {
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
        if n == 0 {
            return Ok(filled);
        }
        filled += usize::try_from(n).unwrap_or(0);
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
