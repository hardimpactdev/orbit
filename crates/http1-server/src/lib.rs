//! The one accept loop and connection hardening of Orbit's standalone `hyper` HTTP/1 servers.
//!
//! Every node-local HTTP/1 server (the agent's `wake.sock`, `reports.sock` and GitHub credential socket, the
//! egress proxy and the model forwarder) runs [`serve`]. It applies the same four guards to each of them:
//!
//! 1. A failed `accept()` never ends the loop when the failure is transient. A connection error of one peer
//!    (`ECONNABORTED`, `ECONNRESET`, `EAGAIN`, …) retries at once; resource exhaustion (`EMFILE`, `ENFILE`,
//!    `ENOBUFS`, `ENOMEM`) or an unknown error waits a backoff that doubles up to [`MAX_ACCEPT_BACKOFF`]. Only an
//!    error that means the listener itself is unusable (`EBADF`, `EINVAL`, `ENOTSOCK`, `EFAULT`) returns.
//! 2. The peer filter runs before the connection takes a slot, so peers it refuses never hold one.
//! 3. At most [`Limits::max_connections`] connections are served at once. When every slot is taken the loop
//!    stops accepting until one frees, and the kernel's backlog holds the waiting peers.
//! 4. Every connection runs with hyper's timer, a header read timeout, an optional total timeout and the
//!    configured keep-alive.

use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::{Body, Incoming};
use hyper::server::conn::http1;
use hyper::service::HttpService;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The first wait after an `accept()` error that is not a single peer's connection error.
pub const MIN_ACCEPT_BACKOFF: Duration = Duration::from_millis(10);
/// The longest wait between `accept()` attempts while the error persists.
pub const MAX_ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// How a server's connections are bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// How many connections are served at once.
    pub max_connections: usize,
    /// How long a client may take to send a request's headers.
    pub header_read_timeout: Duration,
    /// How long one connection may last in total; `None` for no limit.
    pub connection_timeout: Option<Duration>,
    /// Whether a connection may carry more than one request.
    pub keep_alive: bool,
    /// Whether a response may upgrade the connection (`CONNECT` tunnels, websockets).
    pub upgrades: bool,
    /// Wait for all admitted connections, including upgraded tunnels, on shutdown.
    pub drain: Option<Duration>,
}

impl Limits {
    /// Limits with keep-alive, no total timeout and no upgrades.
    #[must_use]
    pub const fn new(max_connections: usize, header_read_timeout: Duration) -> Self {
        Self {
            max_connections,
            header_read_timeout,
            connection_timeout: None,
            keep_alive: true,
            upgrades: false,
            drain: None,
        }
    }

    /// Closes every connection after `timeout` in total.
    #[must_use]
    pub const fn connection_timeout(mut self, timeout: Duration) -> Self {
        self.connection_timeout = Some(timeout);
        self
    }

    /// Closes each connection after its first request.
    #[must_use]
    pub const fn one_request_per_connection(mut self) -> Self {
        self.keep_alive = false;
        self
    }

    /// Lets responses upgrade the connection. Use [`serve_with_slot`] and move a [`Slot`] clone into each spawned
    /// upgrade task so upgraded tunnels keep holding their concurrency slot.
    #[must_use]
    pub const fn with_upgrades(mut self) -> Self {
        self.upgrades = true;
        self
    }

    /// Both bridge listeners retire together. The process exits when the last
    /// slot is released or the fifteen minute drain budget expires.
    #[must_use]
    pub const fn drain_on_replacement(mut self) -> Self {
        self.drain = Some(Duration::from_mins(15));
        self
    }

    /// The HTTP/1 builder with these limits' timer, header read timeout and keep-alive.
    #[must_use]
    pub fn builder(&self) -> http1::Builder {
        #[expect(
            clippy::disallowed_methods,
            reason = "orbit-http1-server is the hardened wrapper around hyper HTTP/1 Builder"
        )]
        let mut builder = http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(self.header_read_timeout)
            .keep_alive(self.keep_alive);
        builder
    }
}

/// A listener [`serve`] accepts connections from.
pub trait Accept: Send {
    /// One accepted connection.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    /// The peer's address, as the peer filter sees it.
    type Addr: Send;

    /// Accepts the next connection.
    fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Stream, Self::Addr)>> + Send;
}

impl Accept for tokio::net::TcpListener {
    type Stream = tokio::net::TcpStream;
    type Addr = std::net::SocketAddr;

    fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Stream, Self::Addr)>> + Send {
        tokio::net::TcpListener::accept(self)
    }
}

#[cfg(unix)]
impl Accept for tokio::net::UnixListener {
    type Stream = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Stream, Self::Addr)>> + Send {
        tokio::net::UnixListener::accept(self)
    }
}

/// What the accept loop does after an `accept()` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AcceptFailure {
    /// One peer's connection failed before it was accepted: try the next at once.
    Retry,
    /// The node ran short of a resource, or the error is unknown: wait, then try again.
    Backoff,
    /// The listener cannot accept any more connections.
    Fatal,
}

impl AcceptFailure {
    /// Classifies an `accept()` error.
    #[must_use]
    pub fn of(error: &io::Error) -> Self {
        #[cfg(unix)]
        if let Some(code) = error.raw_os_error() {
            return Self::of_errno(code);
        }
        match error.kind() {
            io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut => Self::Retry,
            io::ErrorKind::InvalidInput => Self::Fatal,
            _ => Self::Backoff,
        }
    }

    #[cfg(unix)]
    fn of_errno(code: i32) -> Self {
        // accept(2): Linux passes a new connection's pending network error on from accept(); treat it as EAGAIN.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if code == libc::ENONET || code == libc::EHOSTDOWN {
            return Self::Retry;
        }
        // EWOULDBLOCK equals EAGAIN on Linux and macOS, not on every Unix.
        if code == libc::EWOULDBLOCK {
            return Self::Retry;
        }
        match code {
            libc::ECONNABORTED
            | libc::ECONNRESET
            | libc::ECONNREFUSED
            | libc::EINTR
            | libc::EAGAIN
            | libc::EPROTO
            | libc::EPERM
            | libc::ENETDOWN
            | libc::ENETUNREACH
            | libc::EHOSTUNREACH
            | libc::ENOPROTOOPT
            | libc::EOPNOTSUPP
            | libc::ETIMEDOUT => Self::Retry,
            libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EFAULT => Self::Fatal,
            _ => Self::Backoff,
        }
    }
}

/// The growing wait between `accept()` attempts while they fail for lack of a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptBackoff {
    next: Duration,
}

impl Default for AcceptBackoff {
    fn default() -> Self {
        Self {
            next: MIN_ACCEPT_BACKOFF,
        }
    }
}

impl AcceptBackoff {
    /// The wait before the next attempt; each call doubles the following wait up to [`MAX_ACCEPT_BACKOFF`].
    pub fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = (wait * 2).min(MAX_ACCEPT_BACKOFF);
        wait
    }

    /// Starts over after an accepted connection.
    pub fn reset(&mut self) {
        self.next = MIN_ACCEPT_BACKOFF;
    }
}

/// Why a served connection ended early.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConnectionError {
    /// The connection failed (including a header read timeout).
    Http(hyper::Error),
    /// The connection outlasted [`Limits::connection_timeout`].
    TimedOut,
}

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => error.fmt(f),
            Self::TimedOut => f.write_str("connection timed out"),
        }
    }
}

impl StdError for ConnectionError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::TimedOut => None,
        }
    }
}

/// Serves one connection under `limits`.
///
/// # Errors
///
/// Returns why the connection ended early: an HTTP error (a header read timeout among them) or the total timeout.
pub async fn serve_connection<I, S, B>(
    stream: I,
    limits: &Limits,
    service: S,
) -> Result<(), ConnectionError>
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: HttpService<Incoming, ResBody = B>,
    S::Error: Into<Box<dyn StdError + Send + Sync>>,
    B: Body + 'static,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let builder = limits.builder();
    let io = TokioIo::new(stream);
    let connection = async {
        if limits.upgrades {
            builder.serve_connection(io, service).with_upgrades().await
        } else {
            builder.serve_connection(io, service).await
        }
    };
    match limits.connection_timeout {
        Some(timeout) => match tokio::time::timeout(timeout, connection).await {
            Ok(result) => result.map_err(ConnectionError::Http),
            Err(_) => Err(ConnectionError::TimedOut),
        },
        None => connection.await.map_err(ConnectionError::Http),
    }
}

/// One concurrency slot held for a connection's lifetime, including across an HTTP upgrade (`CONNECT` tunnel,
/// websocket).
///
/// [`serve_with_slot`] keeps one handle until [`serve_connection`] returns and passes a clone to `make_service`. A
/// service that spawns a post-upgrade tunnel moves a clone into that task so the slot stays reserved until the tunnel
/// closes.
pub struct Slot(Arc<OwnedSemaphorePermit>);

impl Clone for Slot {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slot").finish_non_exhaustive()
    }
}

/// Serves `listener` until `shutdown` resolves: each connection `admit` accepts gets a slot, then a service from
/// `make_service` on its own task. A connection `admit` refuses is closed at once and never takes a slot.
///
/// Servers that enable [`Limits::with_upgrades`] should use [`serve_with_slot`] so spawned upgrade tasks keep holding
/// their connection slot after the HTTP/1 handshake ends.
///
/// # Errors
///
/// Returns the `accept()` error once the listener cannot accept any more connections ([`AcceptFailure::Fatal`]).
pub async fn serve<L, P, A, M, S, B>(
    listener: L,
    limits: Limits,
    admit: A,
    mut make_service: M,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()>
where
    L: Accept,
    A: FnMut(&L::Stream, &L::Addr) -> Option<P>,
    M: FnMut(P) -> S,
    S: HttpService<Incoming, ResBody = B> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn StdError + Send + Sync>>,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    serve_with_slot(
        listener,
        limits,
        admit,
        move |peer, _slot| make_service(peer),
        shutdown,
    )
    .await
}

/// Like [`serve`], passing a cloneable [`Slot`] to `make_service` for each admitted connection.
///
/// The accept loop keeps one clone of the slot until [`serve_connection`] returns; services that spawn post-upgrade
/// tasks (`CONNECT` tunnels, websockets) move a clone into those tasks so the concurrency cap stays enforced until the
/// upgraded stream closes.
///
/// # Errors
///
/// Returns the `accept()` error once the listener cannot accept any more connections ([`AcceptFailure::Fatal`]).
pub async fn serve_with_slot<L, P, A, M, S, B>(
    mut listener: L,
    limits: Limits,
    mut admit: A,
    mut make_service: M,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()>
where
    L: Accept,
    A: FnMut(&L::Stream, &L::Addr) -> Option<P>,
    M: FnMut(P, Slot) -> S,
    S: HttpService<Incoming, ResBody = B> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn StdError + Send + Sync>>,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn StdError + Send + Sync>>,
{
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let mut backoff = AcceptBackoff::default();
    tokio::pin!(shutdown);
    let mut drain_deadline = None;
    loop {
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, addr) = match accepted {
            Ok(pair) => {
                backoff.reset();
                pair
            }
            Err(error) => match AcceptFailure::of(&error) {
                AcceptFailure::Retry => {
                    tracing::debug!(%error, "accept failed for one peer");
                    tokio::task::yield_now().await;
                    continue;
                }
                AcceptFailure::Backoff => {
                    let wait = backoff.next_wait();
                    tracing::warn!(%error, ?wait, "accept failed; backing off");
                    tokio::select! {
                        biased;
                        () = &mut shutdown => break,
                        () = tokio::time::sleep(wait) => continue,
                    }
                }
                AcceptFailure::Fatal => return Err(error),
            },
        };
        let Some(peer) = admit(&stream, &addr) else {
            continue;
        };
        let acquire = Arc::clone(&slots).acquire_owned();
        tokio::pin!(acquire);
        let permit = tokio::select! {
            biased;
            () = &mut shutdown => {
                let Some(budget) = limits.drain else { break };
                // This stream has left the shared kernel queue. Serve it here,
                // charging the slot wait to the same deadline as the drain.
                let deadline = tokio::time::Instant::now() + budget;
                drain_deadline = Some(deadline);
                let Ok(permit) = tokio::time::timeout_at(deadline, acquire).await else { break };
                permit
            }
            permit = &mut acquire => permit,
        };
        let Ok(permit) = permit else {
            // The semaphore is never closed.
            return Ok(());
        };
        let slot = Slot(Arc::new(permit));
        let service = make_service(peer, slot.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(error) = serve_connection(stream, &limits, service).await {
                tracing::debug!(%error, "HTTP/1 connection ended");
            }
        });
        if drain_deadline.is_some() {
            break;
        }
    }
    drop(listener);
    if let Some(budget) = limits.drain {
        let deadline = drain_deadline.unwrap_or_else(|| tokio::time::Instant::now() + budget);
        let count = u32::try_from(limits.max_connections).map_err(io::Error::other)?;
        if tokio::time::timeout_at(deadline, slots.acquire_many(count))
            .await
            .is_err()
        {
            tracing::warn!("proxy drain limit reached");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
