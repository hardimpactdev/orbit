//! Sockets and the length-prefixed JSON frames that open every bulk connection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::Error;
use crate::identity::{Identity, Principal, direct};

/// How long one endpoint has to accept a TCP connection, so a blackholed one does not hold up the next.
const CONNECT: Duration = Duration::from_secs(3);
/// How long a TLS handshake or one opening frame may take.
pub const HANDSHAKE: Duration = Duration::from_secs(10);
/// The longest opening frame: a ticket and a few fields.
const FRAME_MAX: usize = 16 * 1024;

/// A connection's bytes, whether TCP or TLS.
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}
pub type BoxIo = Box<dyn Io>;

pub(crate) fn transport(error: impl std::fmt::Display) -> Error {
    Error::Transport(error.to_string())
}

/// Runs `step` within `limit`; running out is a connection failure.
pub(crate) async fn within<T, E: std::fmt::Display>(
    limit: Duration,
    what: &str,
    step: impl Future<Output = Result<T, E>>,
) -> Result<T, Error> {
    tokio::time::timeout(limit, step)
        .await
        .map_err(|_| Error::Transport(format!("{what} timed out")))?
        .map_err(|e| Error::Transport(format!("{what}: {e}")))
}

/// A dead peer is noticed within a minute.
fn tune(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(15))
        .with_interval(Duration::from_secs(15));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
    let _ = stream.set_nodelay(true);
}

/// Dials `endpoint` and completes mutual TLS with `peer` there. A certificate for another principal fails.
///
/// # Errors
/// [`Error::Transport`].
pub async fn dial(
    endpoint: SocketAddr,
    peer: &Principal,
    identity: &Identity,
) -> Result<BoxIo, Error> {
    let tcp = within(CONNECT, "connect", TcpStream::connect(endpoint)).await?;
    tune(&tcp);
    Ok(Box::new(secure(tcp, peer, identity).await?))
}

/// The client side of mutual TLS with `peer` over `stream`.
///
/// # Errors
/// [`Error::Transport`].
pub async fn secure<S: Io>(
    stream: S,
    peer: &Principal,
    identity: &Identity,
) -> Result<tokio_rustls::client::TlsStream<S>, Error> {
    let name = peer.server_name().map_err(Error::Transport)?;
    let tls = within(
        HANDSHAKE,
        "TLS handshake",
        identity.connector().connect(name, stream),
    )
    .await?;
    if direct(tls.get_ref().1.peer_certificates()).is_none() {
        return Err(not_direct());
    }
    Ok(tls)
}

fn not_direct() -> Error {
    Error::Transport("the Fleet Root CA did not issue the other end's certificate itself".into())
}

/// The server side of mutual TLS over `stream`, with the certificates the other end proved.
///
/// # Errors
/// [`Error::Transport`].
pub async fn accept_secure<S: Io>(
    stream: S,
    identity: &Identity,
) -> Result<
    (
        tokio_rustls::server::TlsStream<S>,
        Vec<CertificateDer<'static>>,
    ),
    Error,
> {
    let tls = within(
        HANDSHAKE,
        "TLS handshake",
        identity.acceptor().accept(stream),
    )
    .await?;
    let leaf = direct(tls.get_ref().1.peer_certificates())
        .cloned()
        .ok_or_else(not_direct)?;
    Ok((tls, vec![leaf]))
}

/// Accepts connections until `listener` fails for good, at most `limit` at once. A connection past the limit waits in
/// the kernel's backlog, so a flood holds no memory here.
pub async fn serve<F>(listener: TcpListener, limit: usize, handle: impl Fn(TcpStream) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(limit));
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        match listener.accept().await {
            Ok((stream, _)) => {
                tune(&stream);
                let work = handle(stream);
                tokio::spawn(async move {
                    work.await;
                    drop(slot);
                });
            }
            Err(error) => {
                // Out of descriptors or a connection reset before accept: the next one may work.
                tracing::warn!(%error, "bulk listener could not accept a connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Sends one opening frame.
///
/// # Errors
/// [`Error::Transport`].
pub async fn send<T: Serialize>(io: &mut (impl Io + ?Sized), message: &T) -> Result<(), Error> {
    let body = serde_json::to_vec(message).map_err(transport)?;
    let length = u32::try_from(body.len()).map_err(transport)?;
    let frame = [&length.to_be_bytes()[..], &body].concat();
    within(HANDSHAKE, "send", async {
        io.write_all(&frame).await?;
        io.flush().await
    })
    .await
}

/// Reads one opening frame within `limit`.
///
/// # Errors
/// [`Error::Transport`], also for a frame that is too long or no `T`.
pub async fn receive<T: DeserializeOwned>(
    io: &mut (impl Io + ?Sized),
    limit: Duration,
) -> Result<T, Error> {
    within(limit, "receive", async {
        let length = io.read_u32().await? as usize;
        if length > FRAME_MAX {
            return Err(std::io::Error::other("the frame is too long"));
        }
        let mut body = vec![0; length];
        io.read_exact(&mut body).await?;
        // The parser's own message may quote the frame, and that holds a ticket.
        serde_json::from_slice(&body).map_err(|_| std::io::Error::other("the frame is malformed"))
    })
    .await
}
