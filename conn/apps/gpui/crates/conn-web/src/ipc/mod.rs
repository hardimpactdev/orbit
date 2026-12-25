//! Desktop-private IPC between Commander and the persistent CEF host.
//!
//! - [`IpcServer`] / [`connect`]: a `0700` Unix socket with a single-server lock
//!   ([`HostLock`], [`host_lock_is_held`]), stale-socket recovery, and mutual peer
//!   authentication through `LOCAL_PEERTOKEN` and the Security framework ([`PeerRequirement`]).
//! - [`Connection`]: length-framed `conn-web-proto` messages, each with at most one
//!   `SCM_RIGHTS` descriptor, absolute send deadlines, and the exact-match `HELLO` handshake
//!   (the server reads first: [`Connection::accept_preamble`]).
//! - [`FrameRingWriter`] / [`FrameRingReader`]: a triple-buffered seqlock frame ring in
//!   `shm_open` memory, shared by descriptor.
//!
//! Nothing here is wired into Commander or the in-process browser yet; the host process uses it
//! first.

mod auth;
mod process;
mod retire;
mod ring;
mod sys;
mod transport;

pub use auth::{
    CEF_HOST_SIGNING_ID, COMMANDER_SIGNING_ID, PANEL_SERVICE_SIGNING_ID, PeerIdentity,
    PeerRejection, PeerRequirement, PeerRole, RunningCode, TEAM_ID, executable_cdhash, own_euid,
    own_signing_identifier,
};
pub use process::{ProcessIncarnation, process_incarnation};
pub use retire::{Retired, retire_server};
pub use ring::{
    FrameRingReader, FrameRingWriter, MAX_DIMENSION, ReadOutcome, RingGeometry, SLOTS,
    descriptor_is_read_only, probe_writable_mapping,
};
pub use transport::{
    Connection, FirstFrame, HostLock, IpcServer, LOCK_FILE, MAX_LOCK_PID_BYTES, ReadLimit,
    Received, SOCKET_FILE, ShutdownHandle, connect, default_socket_dir, ensure_private_dir,
    host_lock_holder_pid, host_lock_is_held, send_raw_for_tests,
};

use thiserror::Error;

/// Errors of the host socket and frame ring.
#[derive(Debug, Error)]
pub enum IpcError {
    /// Another host holds the socket directory's lock or still accepts on its socket.
    #[error("another CEF host is already serving this socket")]
    AlreadyRunning,
    /// The socket directory or socket path is not private to this user.
    #[error("insecure socket location: {0}")]
    InsecureDirectory(String),
    /// The peer failed authentication.
    #[error("peer rejected: {0}")]
    PeerRejected(#[from] PeerRejection),
    /// A limited read ran out of time ([`ReadLimit::deadline`]).
    #[error("timed out waiting for the peer")]
    TimedOut,
    /// A limited read was cancelled ([`ReadLimit::cancel`]).
    #[error("cancelled")]
    Cancelled,
    /// The peer closed the connection between messages.
    #[error("peer disconnected")]
    Disconnected,
    /// An earlier send or receive on this connection (or a clone of it) failed in the middle of
    /// a frame, so the stream can no longer be framed: it was shut down, and every later send
    /// and receive fails with this.
    #[error("the stream was cut mid-frame")]
    Poisoned,
    /// The peer sent an ill-formed frame; any descriptors it carried were closed.
    #[error("malformed message: {0}")]
    Malformed(&'static str),
    /// A message could not be encoded or decoded.
    #[error(transparent)]
    Codec(#[from] conn_web_proto::CodecError),
    /// The peers' `HELLO`s do not match; `SHUTDOWN` with this reason was sent.
    #[error("handshake refused: {0:?}")]
    Handshake(conn_web_proto::ShutdownReason),
    /// The peer refused the handshake or shut down.
    #[error("peer shut down: {0:?}")]
    PeerShutdown(conn_web_proto::ShutdownReason),
    /// A frame ring could not be created or attached.
    #[error("frame ring: {0}")]
    Ring(String),
    /// An operating-system error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
