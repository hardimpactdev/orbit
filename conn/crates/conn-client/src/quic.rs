//! Cert-pinned QUIC (`quinn`) client transport with 3 prioritized bidirectional streams
//! (`0: Urgent RPC`, `1: Realtime LiveFrame`, `2: Bulk`), TLS 1.3 session-ticket resumption,
//! and live connection migration (`rebind`).

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use conn_proto::{
    ClientFrame, LENGTH_PREFIX_BYTES, MAX_WIRE_FRAME_BYTES, PROTOCOL_VERSION_V3, QUIC_ALPN,
    QuicEndpointInfo, ServerFrame, StreamLane, decode_frame_with_limit, encode_frame,
    parse_length_prefix,
};
use rustls::{
    CertificateError, DigitallySignedStruct, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;
use url::Url;

/// Environment toggle overriding QUIC transport (`CONN_QUIC=1` / `0`).
pub const QUIC_ENV: &str = "CONN_QUIC";

const LANE_OUTBOX_CAPACITY: usize = 32;
const LANE_INBOX_CAPACITY: usize = 64;

/// Reads the optional `CONN_QUIC` override from the process environment.
#[must_use]
pub fn quic_env_override() -> Option<bool> {
    let raw = std::env::var(QUIC_ENV).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Failure modes when establishing a [`QuicTransport`] session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuicConnectError {
    /// Server rejected the paired bearer token; caller should not silently downgrade.
    AuthRejected(String),
    /// Server certificate fingerprint did not match the pinned SHA-256 (or the pin itself was
    /// invalid); caller MUST NOT silently downgrade to unpinned WebSocket.
    TrustRejected(String),
    /// Network, UDP, or transport-level handshake error; caller may fall back to WS v3.
    Transport(String),
}

impl std::fmt::Display for QuicConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthRejected(msg) => write!(f, "quic auth rejected: {msg}"),
            Self::TrustRejected(msg) => write!(f, "quic certificate pin rejected: {msg}"),
            Self::Transport(msg) => write!(f, "quic transport error: {msg}"),
        }
    }
}

impl std::error::Error for QuicConnectError {}

/// Pure-Rust cert-pinned TLS server verifier matching the exact leaf X.509 SHA-256 fingerprint
/// discovered from the server's `/.well-known/conn/environment` descriptor.
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    supported: WebPkiSupportedAlgorithms,
}

impl PinnedCertVerifier {
    fn from_hex(hex_digest: &str) -> Result<Self, QuicConnectError> {
        let expected_sha256 = decode_hex_32(hex_digest)?;
        let provider = rustls::crypto::ring::default_provider();
        Ok(Self {
            expected_sha256,
            supported: provider.signature_verification_algorithms,
        })
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref());
        if bool::from(actual.as_ref().ct_eq(&self.expected_sha256)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], QuicConnectError> {
    let bytes = hex.trim().as_bytes();
    if bytes.len() != 64 {
        return Err(QuicConnectError::TrustRejected(format!(
            "invalid certSha256 length: expected 64 hex chars, got {}",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, QuicConnectError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(QuicConnectError::TrustRejected(
            "invalid hex character in certSha256".to_owned(),
        )),
    }
}

fn is_tls_trust_alert_code(code: u64) -> bool {
    // RFC 9000 §20.1: CRYPTO_ERROR is 0x0100 + TLS alert description.
    // TLS certificate & handshake-signature alerts:
    //   42 bad_certificate (0x12a) ..= 48 unknown_ca (0x130)
    //   51 decrypt_error (0x133, signature verification failure)
    (0x12a..=0x130).contains(&code) || code == 0x133
}

/// Returns `true` when a Quinn handshake error indicates a TLS certificate-pin or signature
/// verification failure (`CRYPTO_ERROR` alerts 42..=51 -> QUIC error codes `0x12a..=0x133`).
///
/// These MUST NEVER trigger a silent downgrade to unpinned WebSocket.
fn is_quic_tls_trust_error(err: &quinn::ConnectionError) -> bool {
    let quinn::ConnectionError::TransportError(transport) = err else {
        return false;
    };
    is_tls_trust_alert_code(u64::from(transport.code))
}

/// Builds (or reuses from `cache`) a cert-pinned `rustls::ClientConfig` with in-memory TLS 1.3
/// session resumption enabled so reconnects reuse session tickets.
pub fn build_pinned_tls_config(
    cert_sha256: &str,
    alpn: &str,
) -> Result<Arc<rustls::ClientConfig>, QuicConnectError> {
    let verifier = Arc::new(PinnedCertVerifier::from_hex(cert_sha256)?);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| QuicConnectError::Transport(format!("rustls version error: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![if alpn.is_empty() {
        QUIC_ALPN.to_vec()
    } else {
        alpn.as_bytes().to_vec()
    }];
    tls.resumption = rustls::client::Resumption::in_memory_sessions(32);
    // Keep 0-RTT early data disabled: bearer auth and mutating RPCs must never be sent in
    // replayable early data; 1-RTT session-ticket resumption still accelerates reconnects.
    tls.enable_early_data = false;
    Ok(Arc::new(tls))
}

fn build_quinn_client_config(
    tls: Arc<rustls::ClientConfig>,
) -> Result<quinn::ClientConfig, QuicConnectError> {
    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|err| QuicConnectError::Transport(format!("quinn tls config error: {err}")))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    let mut transport = quinn::TransportConfig::default();
    // The application ping also keeps the QUIC mapping alive. Avoid a second
    // phone timer racing it. The server still has its own transport keepalive.
    if !cfg!(target_os = "ios") {
        transport.keep_alive_interval(Some(Duration::from_secs(15)));
    }
    if let Ok(idle) = Duration::from_secs(120).try_into() {
        transport.max_idle_timeout(Some(idle));
    }
    transport.stream_receive_window((4u32 * 1024 * 1024).into());
    transport.receive_window((16u32 * 1024 * 1024).into());
    // No path MTU probing: UDP payloads stay at the 1200 bytes every QUIC path must carry (RFC 9000
    // §14), so a WireGuard or cellular hop with a smaller MTU cannot swallow a grown packet.
    transport.mtu_discovery_config(None);
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}

async fn read_quic_frame(
    recv: &mut quinn::RecvStream,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; LENGTH_PREFIX_BYTES];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(err) => return Err(format!("quic read header failed: {err}")),
    }
    let len = parse_length_prefix(len_buf, max_bytes)
        .map_err(|err| format!("invalid quic frame header: {err}"))?;
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload)
        .await
        .map_err(|err| format!("quic read body failed: {err}"))?;
    Ok(Some(payload))
}

async fn write_quic_frame(send: &mut quinn::SendStream, payload: &[u8]) -> Result<(), String> {
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| format!("quic frame too large: {} bytes", payload.len()))?;
    send.write_all(&len_u32.to_be_bytes())
        .await
        .map_err(|err| format!("quic write header failed: {err}"))?;
    send.write_all(payload)
        .await
        .map_err(|err| format!("quic write body failed: {err}"))?;
    Ok(())
}

/// Cloneable sender half of a [`QuicTransport`] routing outbound frames to the 3 prioritized lanes.
#[derive(Clone, Debug)]
pub struct QuicSender {
    urgent_tx: mpsc::Sender<Vec<u8>>,
    realtime_tx: mpsc::Sender<Vec<u8>>,
    bulk_tx: mpsc::Sender<Vec<u8>>,
}

impl QuicSender {
    /// Encodes `frame` with `conn-proto` and sends it on its classified [`StreamLane`].
    pub async fn send_frame(&self, frame: &ClientFrame) -> Result<(), String> {
        let lane = StreamLane::for_client_frame(frame);
        self.send_on_lane(lane, frame).await
    }

    /// Encodes `frame` with `conn-proto` and sends it on `lane`.
    pub async fn send_on_lane(&self, lane: StreamLane, frame: &ClientFrame) -> Result<(), String> {
        let bytes = encode_frame(frame).map_err(|err| format!("conn-proto encode error: {err}"))?;
        self.send_raw(lane, bytes).await
    }

    /// Sends pre-encoded `conn-proto` frame bytes on `lane`.
    pub async fn send_raw(&self, lane: StreamLane, bytes: Vec<u8>) -> Result<(), String> {
        let tx = match lane {
            StreamLane::Urgent => &self.urgent_tx,
            StreamLane::Realtime => &self.realtime_tx,
            StreamLane::Bulk => &self.bulk_tx,
        };
        tx.send(bytes)
            .await
            .map_err(|_| format!("quic {lane:?} lane writer closed"))
    }
}

/// Authenticated 3-stream QUIC client transport (`0: Urgent`, `1: Realtime`, `2: Bulk`).
pub struct QuicTransport {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    sender: QuicSender,
    urgent_rx: mpsc::Receiver<Vec<u8>>,
    realtime_rx: mpsc::Receiver<Vec<u8>>,
    bulk_rx: mpsc::Receiver<Vec<u8>>,
    realtime_open: bool,
    bulk_open: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for QuicTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicTransport")
            .field("remote", &self.conn.remote_address())
            .field("stable_id", &self.conn.stable_id())
            .finish_non_exhaustive()
    }
}

impl Drop for QuicTransport {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl QuicTransport {
    /// Connects to the `conn-server` QUIC endpoint on `http_base_url`'s own host and port, verifies
    /// its pinned leaf cert SHA-256, authenticates Stream 0 with `bearer_token`, and opens all 3
    /// prioritized bidirectional streams (`Urgent`, `Realtime`, `Bulk`). UDP is published beside
    /// HTTP, so behind a port forward that port differs from the one the server bound (`info.port`).
    pub async fn connect(
        http_base_url: &Url,
        info: &QuicEndpointInfo,
        bearer_token: &str,
        tls_cache: &mut Option<(String, Arc<rustls::ClientConfig>)>,
        timeout: Duration,
    ) -> Result<Self, QuicConnectError> {
        let host = http_base_url
            .host_str()
            .ok_or_else(|| QuicConnectError::Transport("server url has no host".to_owned()))?;
        let port = http_base_url
            .port_or_known_default()
            .ok_or_else(|| QuicConnectError::Transport("server url has no port".to_owned()))?;
        let remote_addr = resolve_quic_addr(host, port, timeout).await?;

        let tls = match tls_cache {
            Some((cached_sha, cfg)) if cached_sha == &info.cert_sha256 => Arc::clone(cfg),
            _ => {
                let fresh = build_pinned_tls_config(&info.cert_sha256, &info.alpn)?;
                *tls_cache = Some((info.cert_sha256.clone(), Arc::clone(&fresh)));
                fresh
            }
        };
        Self::connect_addr(remote_addr, tls, bearer_token, timeout).await
    }

    /// Connects directly to `remote_addr` with a prebuilt pinned [`rustls::ClientConfig`].
    pub async fn connect_addr(
        remote_addr: SocketAddr,
        tls: Arc<rustls::ClientConfig>,
        bearer_token: &str,
        timeout: Duration,
    ) -> Result<Self, QuicConnectError> {
        let client_cfg = build_quinn_client_config(tls)?;
        let bind_ip: IpAddr = match remote_addr {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let mut endpoint = quinn::Endpoint::client(SocketAddr::new(bind_ip, 0))
            .map_err(|err| QuicConnectError::Transport(format!("udp bind failed: {err}")))?;
        endpoint.set_default_client_config(client_cfg);

        let connecting = endpoint
            .connect(remote_addr, "localhost")
            .map_err(|err| QuicConnectError::Transport(format!("quic connect error: {err}")))?;
        let conn = tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| QuicConnectError::Transport("quic handshake timed out".to_owned()))?
            .map_err(|err| {
                if is_quic_tls_trust_error(&err) {
                    QuicConnectError::TrustRejected(format!("quic handshake failed: {err}"))
                } else {
                    QuicConnectError::Transport(format!("quic handshake failed: {err}"))
                }
            })?;

        // Stream 0: Urgent RPC + authentication handshake.
        let (mut urgent_send, mut urgent_recv) = conn
            .open_bi()
            .await
            .map_err(|err| QuicConnectError::Transport(format!("open urgent stream: {err}")))?;
        let _ = urgent_send.set_priority(StreamLane::Urgent.quic_priority());
        urgent_send
            .write_all(&[StreamLane::Urgent as u8])
            .await
            .map_err(|err| QuicConnectError::Transport(format!("write urgent preamble: {err}")))?;
        let auth_bytes = encode_frame(&ClientFrame::Auth {
            bearer_token: bearer_token.to_owned(),
            protocol_version: PROTOCOL_VERSION_V3,
        })
        .map_err(|err| QuicConnectError::Transport(format!("encode auth frame: {err}")))?;
        write_quic_frame(&mut urgent_send, &auth_bytes)
            .await
            .map_err(QuicConnectError::Transport)?;

        let auth_reply = tokio::time::timeout(
            timeout,
            read_quic_frame(&mut urgent_recv, MAX_WIRE_FRAME_BYTES),
        )
        .await
        .map_err(|_| QuicConnectError::Transport("quic auth response timed out".to_owned()))?
        .map_err(QuicConnectError::Transport)?
        .ok_or_else(|| QuicConnectError::Transport("server closed before auth reply".to_owned()))?;

        match decode_frame_with_limit::<ServerFrame>(&auth_reply, MAX_WIRE_FRAME_BYTES)
            .map_err(|err| QuicConnectError::Transport(format!("decode auth reply: {err}")))?
        {
            ServerFrame::AuthOk { .. } => {}
            ServerFrame::AuthErr { code, message } => {
                conn.close(1008u32.into(), b"auth failed");
                if code == "invalid_credential" || code == "insufficient_scope" {
                    return Err(QuicConnectError::AuthRejected(message));
                }
                return Err(QuicConnectError::Transport(format!("{code}: {message}")));
            }
            other => {
                conn.close(1002u32.into(), b"unexpected auth reply");
                return Err(QuicConnectError::Transport(format!(
                    "unexpected auth reply: {other:?}"
                )));
            }
        }

        // Stream 1: Realtime LiveFrame lane.
        let (mut realtime_send, realtime_recv) = conn
            .open_bi()
            .await
            .map_err(|err| QuicConnectError::Transport(format!("open realtime stream: {err}")))?;
        let _ = realtime_send.set_priority(StreamLane::Realtime.quic_priority());
        realtime_send
            .write_all(&[StreamLane::Realtime as u8])
            .await
            .map_err(|err| {
                QuicConnectError::Transport(format!("write realtime preamble: {err}"))
            })?;

        // Stream 2: Bulk snapshot / diff / terminal / upload lane.
        let (mut bulk_send, bulk_recv) = conn
            .open_bi()
            .await
            .map_err(|err| QuicConnectError::Transport(format!("open bulk stream: {err}")))?;
        let _ = bulk_send.set_priority(StreamLane::Bulk.quic_priority());
        bulk_send
            .write_all(&[StreamLane::Bulk as u8])
            .await
            .map_err(|err| QuicConnectError::Transport(format!("write bulk preamble: {err}")))?;

        let (urgent_out_tx, urgent_out_rx) = mpsc::channel(LANE_OUTBOX_CAPACITY);
        let (realtime_out_tx, realtime_out_rx) = mpsc::channel(LANE_OUTBOX_CAPACITY);
        let (bulk_out_tx, bulk_out_rx) = mpsc::channel(LANE_OUTBOX_CAPACITY);

        let (urgent_in_tx, urgent_in_rx) = mpsc::channel(LANE_INBOX_CAPACITY);
        let (realtime_in_tx, realtime_in_rx) = mpsc::channel(LANE_INBOX_CAPACITY);
        let (bulk_in_tx, bulk_in_rx) = mpsc::channel(LANE_INBOX_CAPACITY);

        let tasks = vec![
            spawn_writer(urgent_send, urgent_out_rx),
            spawn_writer(realtime_send, realtime_out_rx),
            spawn_writer(bulk_send, bulk_out_rx),
            spawn_reader(urgent_recv, urgent_in_tx),
            spawn_reader(realtime_recv, realtime_in_tx),
            spawn_reader(bulk_recv, bulk_in_tx),
        ];

        Ok(Self {
            endpoint,
            conn,
            sender: QuicSender {
                urgent_tx: urgent_out_tx,
                realtime_tx: realtime_out_tx,
                bulk_tx: bulk_out_tx,
            },
            urgent_rx: urgent_in_rx,
            realtime_rx: realtime_in_rx,
            bulk_rx: bulk_in_rx,
            realtime_open: true,
            bulk_open: true,
            tasks,
        })
    }

    /// Returns a cloneable sender handle targeting the 3 prioritized QUIC streams.
    #[must_use]
    pub fn sender(&self) -> QuicSender {
        self.sender.clone()
    }

    /// Receives the next raw `conn-proto` frame bytes, strictly prioritizing Urgent (Stream 0)
    /// over Realtime (Stream 1) over Bulk (Stream 2). Returns `(lane, bytes)`.
    pub async fn recv_raw(&mut self) -> Option<(StreamLane, Vec<u8>)> {
        loop {
            tokio::select! {
                biased;
                item = self.urgent_rx.recv() => {
                    return item.map(|bytes| (StreamLane::Urgent, bytes));
                }
                item = self.realtime_rx.recv(), if self.realtime_open => match item {
                    Some(bytes) => return Some((StreamLane::Realtime, bytes)),
                    None => self.realtime_open = false,
                },
                item = self.bulk_rx.recv(), if self.bulk_open => match item {
                    Some(bytes) => return Some((StreamLane::Bulk, bytes)),
                    None => self.bulk_open = false,
                },
            }
        }
    }

    /// Migrates this live QUIC connection onto a new local UDP socket (simulating Wi-Fi <-> 5G
    /// or WireGuard endpoint change) without dropping streams or re-handshaking.
    pub fn rebind(&self, socket: std::net::UdpSocket) -> std::io::Result<()> {
        self.endpoint.rebind(socket)
    }

    /// Rebinds this live QUIC connection onto a fresh ephemeral UDP socket matching the remote
    /// address family (used on iOS foreground or network-path changes where the OS may have
    /// reclaimed the previous UDP socket).
    pub fn rebind_ephemeral(&self) -> std::io::Result<()> {
        let bind_ip: IpAddr = match self.conn.remote_address() {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let socket = std::net::UdpSocket::bind(SocketAddr::new(bind_ip, 0))?;
        self.endpoint.rebind(socket)
    }

    /// Current local UDP address of the QUIC endpoint.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Remote UDP address of the connected server.
    #[must_use]
    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Stable Quinn connection identifier (preserved across [`Self::rebind`] migration).
    #[must_use]
    pub fn stable_id(&self) -> usize {
        self.conn.stable_id()
    }

    /// Why the connection ended, or `None` while it is open. [`Self::close`] replaces the server's
    /// reason with [`quinn::ConnectionError::LocallyClosed`], so read this first.
    #[must_use]
    pub fn close_reason(&self) -> Option<quinn::ConnectionError> {
        self.conn.close_reason()
    }

    /// Closes the QUIC connection cleanly.
    pub fn close(&self) {
        self.conn.close(0u32.into(), b"client close");
    }
}

fn spawn_writer(
    mut send: quinn::SendStream,
    mut rx: mpsc::Receiver<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if write_quic_frame(&mut send, &bytes).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    })
}

fn spawn_reader(
    mut recv: quinn::RecvStream,
    tx: mpsc::Sender<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(Some(bytes)) = read_quic_frame(&mut recv, MAX_WIRE_FRAME_BYTES).await {
            if tx.send(bytes).await.is_err() {
                break;
            }
        }
    })
}

async fn resolve_quic_addr(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<SocketAddr, QuicConnectError> {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    let mut addrs = tokio::time::timeout(timeout, tokio::net::lookup_host((trimmed, port)))
        .await
        .map_err(|_| QuicConnectError::Transport("quic DNS lookup timed out".to_owned()))?
        .map_err(|err| QuicConnectError::Transport(format!("quic DNS lookup failed: {err}")))?;
    addrs
        .next()
        .ok_or_else(|| QuicConnectError::Transport("quic host resolved to no addresses".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_cert_pin_is_classified_as_trust_rejected() {
        assert!(matches!(
            build_pinned_tls_config("short", "conn-v3"),
            Err(QuicConnectError::TrustRejected(_))
        ));
        let bad_hex = "z".repeat(64);
        assert!(matches!(
            build_pinned_tls_config(&bad_hex, "conn-v3"),
            Err(QuicConnectError::TrustRejected(_))
        ));
        let good_hex = "a".repeat(64);
        let tls = build_pinned_tls_config(&good_hex, "conn-v3").expect("valid pin");
        assert!(
            !tls.enable_early_data,
            "0-RTT early data must stay disabled so bearer auth cannot be replayed"
        );
    }

    /// No path MTU probing: UDP payloads stay at 1200 bytes.
    #[test]
    fn the_client_never_probes_the_path_mtu() {
        let tls = build_pinned_tls_config(&"a".repeat(64), "conn-v3").expect("valid pin");
        let config = format!("{:?}", build_quinn_client_config(tls).expect("config"));
        assert!(config.contains("initial_mtu: 1200"), "{config}");
        assert!(config.contains("mtu_discovery_config: None"), "{config}");
    }

    #[test]
    fn quic_crypto_cert_alerts_map_to_trust_rejected_while_alpn_does_not() {
        // TLS alert 48 (unknown_ca) -> 0x130, alert 42 (bad_certificate) -> 0x12a, alert 51 (decrypt_error) -> 0x133
        assert!(is_tls_trust_alert_code(0x130));
        assert!(is_tls_trust_alert_code(0x12a));
        assert!(is_tls_trust_alert_code(0x133));
        // TLS alert 120 (no_application_protocol / ALPN) -> 0x178 is not a cert-pin failure.
        assert!(!is_tls_trust_alert_code(0x178));
        assert!(!is_quic_tls_trust_error(&quinn::ConnectionError::TimedOut));
    }
}
