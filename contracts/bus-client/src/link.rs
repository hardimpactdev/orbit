//! One QUIC connection with many two-way streams of frames.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use orbit_bus_proto::stream::CANCELLED;
use orbit_bus_proto::{ALPN, Endpoint, Frame, FrameError, MAX_FRAME, Refusal, code};
use quinn::VarInt;
use serde::{Serialize, de::DeserializeOwned};

use crate::Error;

const PREFIX: usize = 4;

/// How many bytes of one stream may wait for its reader.
pub const STREAM_WINDOW: usize = 1 << 20;
/// How many bytes of a whole connection may wait. Streams that nobody reads stop all of it once they fill this, so whoever
/// opens or serves live logs keeps to fewer than fit.
pub const CONNECTION_WINDOW: usize = 8 << 20;

/// The limits of a connection.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// How often an idle connection shows that it lives.
    pub keep_alive: Duration,
    /// How long the other end may be silent before the connection counts as lost.
    pub idle: Duration,
    /// How many bytes of one stream may wait for its reader.
    pub stream_window: usize,
    /// How many bytes of the whole connection may wait.
    pub connection_window: usize,
    /// How many streams may be open.
    pub max_streams: usize,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            keep_alive: Duration::from_secs(5),
            idle: Duration::from_secs(15),
            stream_window: STREAM_WINDOW,
            connection_window: CONNECTION_WINDOW,
            max_streams: 1024,
        }
    }
}

impl Tuning {
    fn quic(&self) -> Arc<quinn::TransportConfig> {
        let size = |bytes: usize| VarInt::from_u32(u32::try_from(bytes).unwrap_or(u32::MAX));
        let mut config = quinn::TransportConfig::default();
        config
            .keep_alive_interval(Some(self.keep_alive))
            .max_idle_timeout(self.idle.try_into().ok())
            .stream_receive_window(size(self.stream_window))
            .receive_window(size(self.connection_window))
            .send_window(u64::try_from(self.connection_window).unwrap_or(u64::MAX))
            .max_concurrent_bidi_streams(size(self.max_streams))
            .max_concurrent_uni_streams(size(0))
            .datagram_receive_buffer_size(None);
        Arc::new(config)
    }
}

/// One connection. Its last copy closes it.
#[derive(Debug, Clone)]
pub struct Link {
    connection: quinn::Connection,
    /// The socket of a connection this end dialed.
    socket: Option<quinn::Endpoint>,
}

impl Link {
    /// The certificate the other end proved itself with, DER. None for one that presented none.
    pub(crate) fn peer_certificate(&self) -> Option<Vec<u8>> {
        let chain = self.connection.peer_identity()?;
        let chain = chain.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>();
        chain.ok()?.first().map(|own| own.to_vec())
    }

    /// The server's end of a connection.
    #[must_use]
    pub const fn accepted(connection: quinn::Connection) -> Self {
        Self {
            connection,
            socket: None,
        }
    }

    /// Opens a stream. The other end learns of it with the first frame. On a closed connection only [`Self::closed`]
    /// tells whether an end refused to go on: here it is lost either way.
    ///
    /// # Errors
    /// [`Error::Lost`].
    pub async fn open(&self) -> Result<(Sender, Receiver), Error> {
        let (send, recv) = self.connection.open_bi().await.map_err(ended)?;
        Ok(halves(send, recv))
    }

    /// The next stream the other end opened.
    ///
    /// # Errors
    /// [`Error::Lost`].
    pub async fn accept(&self) -> Result<(Sender, Receiver), Error> {
        let (send, recv) = self.connection.accept_bi().await.map_err(ended)?;
        Ok(halves(send, recv))
    }

    /// Ends the connection now: what waits to be sent or read is void. The other end learns `reason`.
    pub fn close(&self, reason: &Refusal) {
        self.connection
            .close(VarInt::from_u32(0), reason.to_string().as_bytes());
    }

    /// After [`Self::close`] of a connection this end dialed, waits until the other end was told, or for a second. A
    /// program that ends at once would leave it waiting for a sign of life.
    pub async fn flush(&self) {
        if let Some(socket) = &self.socket {
            let _ = tokio::time::timeout(Duration::from_secs(1), socket.wait_idle()).await;
        }
    }

    /// Waits for the connection's end and answers why it ended: [`Error::Refused`] when an end closed it with a reason,
    /// [`Error::Lost`] when the network did.
    pub async fn closed(&self) -> Error {
        match self.connection.closed().await {
            quinn::ConnectionError::ApplicationClosed(close) if !close.reason.is_empty() => {
                let Ok(refusal) = String::from_utf8_lossy(&close.reason).parse();
                Error::Refused(refusal)
            }
            other => ended(other),
        }
    }
}

/// Why a connection is over, in this end's own words: a peer can write anything into its close, so that text goes into no
/// error and no log.
#[must_use]
pub fn ended(error: quinn::ConnectionError) -> Error {
    match error {
        quinn::ConnectionError::ApplicationClosed(_) => Error::lost("the other end closed it"),
        quinn::ConnectionError::ConnectionClosed(close) => Error::lost(format_args!(
            "the other end's transport closed it: {}",
            close.error_code
        )),
        other => Error::lost(other),
    }
}

fn halves(stream: quinn::SendStream, recv: quinn::RecvStream) -> (Sender, Receiver) {
    let sender = Sender {
        stream,
        ended: false,
    };
    let receiver = Receiver {
        stream: recv,
        buffer: BytesMut::new(),
    };
    (sender, receiver)
}

/// The sending half of a stream. Dropped before [`Sender::finish`], it tells the other end that this one left.
#[derive(Debug)]
pub struct Sender {
    stream: quinn::SendStream,
    ended: bool,
}

impl Sender {
    /// Sends a frame, as soon as the other end has room for it. A send that is dropped halfway ends the stream's use:
    /// drop the sender too.
    ///
    /// # Errors
    /// [`Error::Lost`] when the stream or the connection is over, or [`Error::Frame`].
    pub async fn send<H: Serialize>(&mut self, frame: Frame<H>) -> Result<(), Error> {
        self.send_encoded(&frame.encode()?).await
    }

    /// Sends a frame that [`Frame::encode`] wrote.
    ///
    /// # Errors
    /// As [`Self::send`].
    pub async fn send_encoded(&mut self, frame: &Bytes) -> Result<(), Error> {
        let length = u32::try_from(frame.len()).map_err(|_| FrameError::TooLarge)?;
        let mut chunks = [Bytes::copy_from_slice(&length.to_be_bytes()), frame.clone()];
        self.stream
            .write_all_chunks(&mut chunks)
            .await
            .map_err(Error::lost)
    }

    /// Ends the stream after everything that was sent.
    pub fn finish(mut self) {
        self.ended = true;
        let _ = self.stream.finish();
    }

    /// Ends the stream now and tells the other end that its work is not wanted any more.
    pub fn cancel(&mut self) {
        self.ended = true;
        let _ = self.stream.reset(VarInt::from_u32(CANCELLED));
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        // A reset would also take back what a finished stream did not deliver yet.
        if !self.ended {
            let _ = self.stream.reset(VarInt::from_u32(0));
        }
    }
}

/// How the other end ended its half of a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// It cancelled what the stream is for.
    Cancelled,
    /// It finished or gave up its half, or the connection is lost.
    Gone,
}

/// The receiving half of a stream. Dropped, it tells the other end to stop.
#[derive(Debug)]
pub struct Receiver {
    stream: quinn::RecvStream,
    /// The start of the next frame. It is here so that a [`Receiver::recv`] that is dropped loses nothing.
    buffer: BytesMut,
}

impl Receiver {
    /// The next frame; none at the stream's clean end. Dropping the future loses nothing.
    ///
    /// # Errors
    /// [`Error::Lost`] when the stream was given up or the connection is over, [`code::CANCELLED`] when the other end
    /// cancelled it, or [`Error::Frame`].
    pub async fn recv<H: DeserializeOwned>(&mut self) -> Result<Option<Frame<H>>, Error> {
        match self.recv_encoded().await? {
            Some(frame) => Ok(Some(Frame::decode(&frame)?)),
            None => Ok(None),
        }
    }

    /// The next frame's bytes, as [`Self::recv`].
    ///
    /// # Errors
    /// As [`Self::recv`].
    pub async fn recv_encoded(&mut self) -> Result<Option<Bytes>, Error> {
        let Some(length) = self.next_length().await? else {
            return Ok(None);
        };
        if !self.fill(PREFIX + length).await? {
            return Err(Error::lost("the stream ended inside a frame"));
        }
        let mut frame = self.buffer.split_to(PREFIX + length);
        Ok(Some(frame.split_off(PREFIX).freeze()))
    }

    /// How long the next frame is, before any more of it is read; none at the stream's clean end. The caller can make
    /// room for it, or not take it.
    ///
    /// # Errors
    /// As [`Self::recv`].
    pub async fn next_length(&mut self) -> Result<Option<usize>, Error> {
        if !self.fill(PREFIX).await? {
            return if self.buffer.is_empty() {
                Ok(None)
            } else {
                Err(Error::lost("the stream ended inside a frame"))
            };
        }
        let prefix = self.buffer.first_chunk::<PREFIX>();
        let length = prefix.map_or(0, |prefix| u32::from_be_bytes(*prefix));
        let length = usize::try_from(length).map_err(|_| FrameError::TooLarge)?;
        if length > MAX_FRAME {
            return Err(FrameError::TooLarge.into());
        }
        Ok(Some(length))
    }

    /// Reads until the buffer holds `length` bytes, and never more. False when the stream ended before.
    async fn fill(&mut self, length: usize) -> Result<bool, Error> {
        while let Some(missing) = length.checked_sub(self.buffer.len()).filter(|n| *n > 0) {
            match self.stream.read_chunk(missing, true).await {
                Ok(Some(chunk)) => self.buffer.extend_from_slice(&chunk.bytes),
                Ok(None) => return Ok(false),
                Err(error) if cancelled(&error) => {
                    let why = Refusal::new(code::CANCELLED, "the other end cancelled it");
                    return Err(why.into());
                }
                Err(error) => return Err(Error::lost(error)),
            }
        }
        Ok(true)
    }

    /// Waits until the other end ends its half of the stream, and answers how. What it still sends is void.
    pub async fn left(&mut self) -> Left {
        loop {
            match self.stream.read_chunk(PREFIX * 1024, true).await {
                Ok(Some(_)) => {}
                Err(error) if cancelled(&error) => return Left::Cancelled,
                Ok(None) | Err(_) => return Left::Gone,
            }
        }
    }
}

fn cancelled(error: &quinn::ReadError) -> bool {
    matches!(error, quinn::ReadError::Reset(code) if *code == VarInt::from_u32(CANCELLED))
}

/// Connects to `endpoint`. The TLS handshake proves the server; who the client is comes after.
///
/// # Errors
/// [`Error::Lost`] says what failed.
pub async fn dial(
    endpoint: &Endpoint,
    tls: &Arc<rustls::ClientConfig>,
    tuning: Tuning,
) -> Result<Link, Error> {
    let connect = async {
        let addresses = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
            .await
            .map_err(Error::lost)?;
        // All at once: nothing tells soon that nobody answers at one of them.
        first(addresses.map(|address| dial_address(address, endpoint, tls, tuning))).await
    };
    connect
        .await
        .map_err(|error| Error::lost(format_args!("{endpoint}: {error}")))
}

/// The first of `attempts` that connects, or why the last one did not.
pub(crate) async fn first<T>(
    attempts: impl Iterator<Item = impl Future<Output = Result<T, Error>>>,
) -> Result<T, Error> {
    let mut attempts: FuturesUnordered<_> = attempts.collect();
    let mut failed = Error::lost("there is no address to connect to");
    while let Some(attempt) = attempts.next().await {
        match attempt {
            Ok(connected) => return Ok(connected),
            Err(error) => failed = error,
        }
    }
    Err(failed)
}

async fn dial_address(
    address: SocketAddr,
    endpoint: &Endpoint,
    tls: &Arc<rustls::ClientConfig>,
    tuning: Tuning,
) -> Result<Link, Error> {
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(Arc::clone(tls)).map_err(Error::lost)?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(tuning.quic());
    let local: SocketAddr = if address.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = quinn::Endpoint::client(local).map_err(Error::lost)?;
    let connection = socket
        .connect_with(config, address, &endpoint.host)
        .map_err(Error::lost)?
        .await
        .map_err(ended)?;
    Ok(Link {
        connection,
        socket: Some(socket),
    })
}

/// The settings a bus server accepts connections with.
///
/// # Errors
/// The TLS settings do not fit QUIC.
pub fn server(
    tls: &Arc<rustls::ServerConfig>,
    tuning: Tuning,
) -> Result<quinn::ServerConfig, String> {
    debug_assert_eq!(tls.alpn_protocols, [ALPN.to_vec()]);
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::clone(tls))
        .map_err(|e| format!("bus server TLS: {e}"))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(tuning.quic());
    Ok(config)
}
