//! One connection with many two-way streams of frames, the same over QUIC and WSS.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use orbit_bus_proto::{ALPN, Endpoint, Frame, FrameError, MAX_FRAME, Refusal, Transport, WSS_PATH};
use rustls::pki_types::ServerName;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;

use crate::{Error, tls, wss};

const PREFIX: usize = 4;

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
            stream_window: 1 << 20,
            connection_window: 8 << 20,
            max_streams: 1024,
        }
    }
}

impl Tuning {
    /// The settings of a QUIC connection.
    #[must_use]
    pub fn quic(&self) -> Arc<quinn::TransportConfig> {
        let size = |bytes: usize| quinn::VarInt::from_u32(u32::try_from(bytes).unwrap_or(u32::MAX));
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

#[derive(Debug)]
enum Kind {
    Quic {
        connection: quinn::Connection,
        /// The socket of a connection this end dialed.
        socket: Option<quinn::Endpoint>,
    },
    Wss(wss::Owned),
}

/// One connection. Its last copy closes it.
#[derive(Debug, Clone)]
pub struct Link(Arc<Kind>);

impl Link {
    /// The server's end of a QUIC connection.
    #[must_use]
    pub fn accepted_quic(connection: quinn::Connection) -> Self {
        let socket = None;
        Self(Arc::new(Kind::Quic { connection, socket }))
    }

    /// The connection over a WebSocket whose handshake is done. `dialed` is true on the end that connected.
    #[must_use]
    fn wss<S>(socket: WebSocketStream<S>, dialed: bool, tuning: Tuning) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mux = wss::Mux::start(socket, dialed, tuning);
        Self(Arc::new(Kind::Wss(wss::Owned(mux))))
    }

    /// The server's end of a WebSocket: answers the client's upgrade on `io`, whose TLS handshake is done.
    ///
    /// # Errors
    /// [`Error::Lost`] when the client asks for something else.
    pub async fn accept_wss<S>(io: S, tuning: Tuning) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let path = |request: &Request, response: Response| {
            if request.uri().path() == WSS_PATH {
                return Ok(response);
            }
            let mut refused = ErrorResponse::new(None);
            *refused.status_mut() = StatusCode::NOT_FOUND;
            Err(refused)
        };
        let socket = tokio_tungstenite::accept_hdr_async_with_config(io, path, Some(wss::config()))
            .await
            .map_err(Error::lost)?;
        Ok(Self::wss(socket, false, tuning))
    }

    /// How the ends are connected.
    #[must_use]
    pub fn transport(&self) -> Transport {
        match &*self.0 {
            Kind::Quic { .. } => Transport::Quic,
            Kind::Wss(_) => Transport::Wss,
        }
    }

    /// Opens a stream. The other end learns of it with the first frame. On a closed connection only [`Self::closed`]
    /// tells whether an end refused to go on: here it is lost either way.
    ///
    /// # Errors
    /// [`Error::Lost`], or [`code::QUOTA`] when too many are open.
    pub async fn open(&self) -> Result<(Sender, Receiver), Error> {
        match &*self.0 {
            Kind::Quic { connection, .. } => connection
                .open_bi()
                .await
                .map(|(send, recv)| quic_halves(send, recv))
                .map_err(Error::lost),
            Kind::Wss(mux) => mux.0.open().map(wss_halves),
        }
    }

    /// The next stream the other end opened.
    ///
    /// # Errors
    /// [`Error::Lost`].
    pub async fn accept(&self) -> Result<(Sender, Receiver), Error> {
        match &*self.0 {
            Kind::Quic { connection, .. } => connection
                .accept_bi()
                .await
                .map(|(send, recv)| quic_halves(send, recv))
                .map_err(Error::lost),
            Kind::Wss(mux) => mux.0.accept().await.map(wss_halves),
        }
    }

    /// Ends the connection now: what waits to be sent or read is void. The other end learns `reason`.
    pub fn close(&self, reason: &Refusal) {
        match &*self.0 {
            Kind::Quic { connection, .. } => {
                connection.close(quinn::VarInt::from_u32(0), reason.to_string().as_bytes());
            }
            Kind::Wss(mux) => mux.0.close(reason),
        }
    }

    /// After [`Self::close`], waits until nothing that was queued can leave any more.
    pub async fn cut(&self) {
        match &*self.0 {
            // Closing voided it.
            Kind::Quic { .. } => {}
            Kind::Wss(mux) => mux.0.cut().await,
        }
    }

    /// After [`Self::close`], waits until the other end was told, or for a second. A program that ends at once would
    /// leave it waiting for a sign of life.
    pub async fn flush(&self) {
        let told = async {
            match &*self.0 {
                Kind::Quic { socket, .. } => {
                    if let Some(socket) = socket {
                        socket.wait_idle().await;
                    }
                }
                Kind::Wss(mux) => mux.0.gone().await,
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(1), told).await;
    }

    /// Waits for the connection's end and answers why it ended: [`Error::Refused`] when an end closed it with a reason,
    /// [`Error::Lost`] when the network did.
    pub async fn closed(&self) -> Error {
        match &*self.0 {
            Kind::Quic { connection, .. } => ended(&connection.closed().await),
            Kind::Wss(mux) => {
                mux.0.closed().await;
                mux.0.reason()
            }
        }
    }
}

fn ended(error: &quinn::ConnectionError) -> Error {
    match error {
        quinn::ConnectionError::ApplicationClosed(close) if !close.reason.is_empty() => {
            let Ok(refusal) = String::from_utf8_lossy(&close.reason).parse();
            Error::Refused(refusal)
        }
        other => Error::lost(other),
    }
}

fn quic_halves(send: quinn::SendStream, recv: quinn::RecvStream) -> (Sender, Receiver) {
    let receiver = ReceiverKind::Quic {
        stream: recv,
        buffer: BytesMut::new(),
    };
    (Sender::new(SenderKind::Quic(send)), Receiver(receiver))
}

fn wss_halves((send, recv): (wss::Sender, wss::Receiver)) -> (Sender, Receiver) {
    (
        Sender::new(SenderKind::Wss(send)),
        Receiver(ReceiverKind::Wss(recv)),
    )
}

#[derive(Debug)]
enum SenderKind {
    Quic(quinn::SendStream),
    Wss(wss::Sender),
}

/// The sending half of a stream. Dropped before [`Sender::finish`], it tells the other end that the stream was given up.
#[derive(Debug)]
pub struct Sender {
    kind: SenderKind,
    finished: bool,
}

impl Sender {
    const fn new(kind: SenderKind) -> Self {
        Self {
            kind,
            finished: false,
        }
    }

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
        match &mut self.kind {
            SenderKind::Quic(stream) => {
                let length = u32::try_from(frame.len()).map_err(|_| FrameError::TooLarge)?;
                let mut chunks = [Bytes::copy_from_slice(&length.to_be_bytes()), frame.clone()];
                stream
                    .write_all_chunks(&mut chunks)
                    .await
                    .map_err(Error::lost)
            }
            SenderKind::Wss(stream) => stream.send(frame).await,
        }
    }

    /// Ends the stream after everything that was sent.
    pub fn finish(mut self) {
        self.finished = true;
        match &mut self.kind {
            SenderKind::Quic(stream) => {
                let _ = stream.finish();
            }
            SenderKind::Wss(stream) => stream.end(true),
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        // A reset would also take back what a finished stream did not deliver yet.
        if self.finished {
            return;
        }
        match &mut self.kind {
            SenderKind::Quic(stream) => {
                let _ = stream.reset(quinn::VarInt::from_u32(0));
            }
            SenderKind::Wss(stream) => stream.end(false),
        }
    }
}

#[derive(Debug)]
enum ReceiverKind {
    Quic {
        stream: quinn::RecvStream,
        /// The start of the next frame. It is here so that a [`Receiver::recv`] that is dropped loses nothing.
        buffer: BytesMut,
    },
    Wss(wss::Receiver),
}

/// The receiving half of a stream. Dropped, it tells the other end to stop.
#[derive(Debug)]
pub struct Receiver(ReceiverKind);

impl Receiver {
    /// The next frame; none at the stream's clean end. Dropping the future loses nothing.
    ///
    /// # Errors
    /// [`Error::Lost`] when the stream was given up or the connection is over, or [`Error::Frame`].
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
        let (stream, buffer) = match &mut self.0 {
            ReceiverKind::Quic { stream, buffer } => (stream, buffer),
            ReceiverKind::Wss(stream) => return stream.recv().await,
        };
        loop {
            if let Some(length) = buffer.first_chunk::<PREFIX>() {
                let length = usize::try_from(u32::from_be_bytes(*length))
                    .map_err(|_| FrameError::TooLarge)?;
                if length > MAX_FRAME {
                    return Err(FrameError::TooLarge.into());
                }
                if buffer.len() >= PREFIX + length {
                    let mut frame = buffer.split_to(PREFIX + length);
                    return Ok(Some(frame.split_off(PREFIX).freeze()));
                }
            }
            match stream.read_chunk(MAX_FRAME, true).await {
                Ok(Some(chunk)) => buffer.extend_from_slice(&chunk.bytes),
                Ok(None) if buffer.is_empty() => return Ok(None),
                Ok(None) => return Err(Error::lost("the stream ended inside a frame")),
                Err(error) => return Err(Error::lost(error)),
            }
        }
    }

    /// Waits until the other end leaves the stream: it ended, or gave up, its own half. Frames it still sends are void.
    pub async fn left(&mut self) {
        while let Ok(Some(_)) = self.recv_encoded().await {}
    }
}

/// Connects to `endpoint`. The TLS handshake proves the server; who the client is comes after.
///
/// # Errors
/// [`Error::Lost`] says what failed.
pub async fn dial(
    endpoint: &Endpoint,
    tls: &tls::PerTransport<rustls::ClientConfig>,
    tuning: Tuning,
) -> Result<Link, Error> {
    let connect = async {
        let mut last = Error::lost("the name has no address");
        let addresses = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
            .await
            .map_err(Error::lost)?;
        for address in addresses {
            let dialed = match endpoint.transport {
                Transport::Quic => dial_quic(address, endpoint, tls, tuning).await,
                Transport::Wss => dial_wss(address, endpoint, tls, tuning).await,
            };
            match dialed {
                Ok(link) => return Ok(link),
                Err(error) => last = error,
            }
        }
        Err(last)
    };
    connect
        .await
        .map_err(|error| Error::lost(format_args!("{endpoint}: {error}")))
}

async fn dial_quic(
    address: SocketAddr,
    endpoint: &Endpoint,
    tls: &tls::PerTransport<rustls::ClientConfig>,
    tuning: Tuning,
) -> Result<Link, Error> {
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::clone(&tls.quic))
        .map_err(Error::lost)?;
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
        .map_err(Error::lost)?;
    let socket = Some(socket);
    Ok(Link(Arc::new(Kind::Quic { connection, socket })))
}

async fn dial_wss(
    address: SocketAddr,
    endpoint: &Endpoint,
    tls: &tls::PerTransport<rustls::ClientConfig>,
    tuning: Tuning,
) -> Result<Link, Error> {
    let name = ServerName::try_from(endpoint.host.clone()).map_err(Error::lost)?;
    let tcp = TcpStream::connect(address).await.map_err(Error::lost)?;
    tcp.set_nodelay(true).map_err(Error::lost)?;
    let io = TlsConnector::from(Arc::clone(&tls.wss))
        .connect(name, tcp)
        .await
        .map_err(Error::lost)?;
    let (socket, _) = tokio_tungstenite::client_async_with_config(
        format!("{endpoint}{WSS_PATH}"),
        io,
        Some(wss::config()),
    )
    .await
    .map_err(Error::lost)?;
    Ok(Link::wss(socket, true, tuning))
}

/// The settings a bus server accepts QUIC connections with.
///
/// # Errors
/// The TLS settings do not fit QUIC.
pub fn quic_server(
    tls: &tls::PerTransport<rustls::ServerConfig>,
    tuning: Tuning,
) -> Result<quinn::ServerConfig, String> {
    debug_assert_eq!(tls.quic.alpn_protocols, [ALPN.to_vec()]);
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::clone(&tls.quic))
        .map_err(|e| format!("bus server TLS: {e}"))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(tuning.quic());
    Ok(config)
}
