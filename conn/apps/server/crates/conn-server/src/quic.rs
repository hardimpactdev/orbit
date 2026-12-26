//! Optional QUIC (`quinn`) transport over WireGuard with 3 prioritized bidirectional streams
//! (`0: Urgent RPC`, `1: Realtime LiveFrame`, `2: Bulk`) and pure-Rust `rcgen` self-signed
//! certificates pinned by SHA-256 fingerprint in `/.well-known/conn/environment`.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use conn_proto::{
    ClientFrame, LENGTH_PREFIX_BYTES, PROTOCOL_VERSION_V3, QUIC_ALPN, QUIC_ALPN_STR,
    QuicEndpointInfo, ServerFrame, StreamLane, decode_frame_with_limit, encode_frame,
    parse_length_prefix,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use tokio::{sync::mpsc, task::AbortHandle};

use crate::{
    auth::AuthStore,
    http::{MAX_MESSAGE_BYTES, revoked},
    session::{
        CLOSE_NORMAL, CLOSE_POLICY, CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON,
        SessionOptions, Shutdown,
    },
    session_v3::{self, BinaryIncoming, V3Transport},
    table::{CallContext, MethodTable},
};

/// Environment toggle for the server's QUIC listener (`CONN_QUIC=0` disables it).
pub const QUIC_ENV: &str = "CONN_QUIC";

/// Optional explicit UDP port for the server's QUIC listener (`CONN_QUIC_PORT=<port>`).
pub const QUIC_PORT_ENV: &str = "CONN_QUIC_PORT";

/// Optional IP address the UDP socket binds instead of the HTTP listener's (`CONN_QUIC_HOST=<ip>`).
pub const QUIC_HOST_ENV: &str = "CONN_QUIC_HOST";

/// Optional only source IP address QUIC handshakes are accepted from
/// (`CONN_QUIC_ALLOW_PEER=<ip>`).
pub const QUIC_ALLOW_PEER_ENV: &str = "CONN_QUIC_ALLOW_PEER";

/// How long [`QuicListener::stop`] waits for the close frames to reach the peers.
const STOP_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const LANE_PREAMBLE_TIMEOUT: Duration = Duration::from_secs(5);
const AUX_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const LANE_OUTBOX_CAPACITY: usize = 32;
const LANE_INBOX_CAPACITY: usize = 64;

/// Whether the optional QUIC listener is enabled (`true` unless `CONN_QUIC=0|false|off|no`).
pub fn enabled() -> bool {
    match std::env::var(QUIC_ENV) {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Optional explicit UDP port from `CONN_QUIC_PORT`.
pub fn configured_port() -> Option<u16> {
    std::env::var(QUIC_PORT_ENV).ok()?.trim().parse().ok()
}

/// Where the QUIC listener binds and whom it accepts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuicSettings {
    /// UDP bind address; `None` binds the HTTP listener's.
    pub host: Option<IpAddr>,
    /// UDP port; `None` binds the HTTP listener's.
    pub port: Option<u16>,
    /// The only source address handshakes are accepted from; `None` accepts any.
    pub allow_peer: Option<IpAddr>,
}

impl QuicSettings {
    /// Reads `CONN_QUIC_HOST`, `CONN_QUIC_PORT` and `CONN_QUIC_ALLOW_PEER`.
    ///
    /// # Errors
    /// `InvalidInput` when an address variable is set to anything but an IP address: neither
    /// another bind address nor an open listener may stand in for it.
    pub fn from_env() -> io::Result<Self> {
        Ok(Self {
            host: parse_ip(QUIC_HOST_ENV, std::env::var_os(QUIC_HOST_ENV))?,
            port: configured_port(),
            allow_peer: parse_ip(QUIC_ALLOW_PEER_ENV, std::env::var_os(QUIC_ALLOW_PEER_ENV))?,
        })
    }
}

fn parse_ip(name: &str, value: Option<std::ffi::OsString>) -> io::Result<Option<IpAddr>> {
    let Some(value) = value else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|text| text.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} is not an IP address: {value:?}"),
            )
        })
}

/// The bound UDP endpoint, not accepting yet: clients wait until
/// [`QuicListener::start_with_turn_hub`] serves it.
#[derive(Debug)]
pub struct QuicBinding {
    endpoint: quinn::Endpoint,
    info: QuicEndpointInfo,
    local_addr: SocketAddr,
    allow_peer: Option<IpAddr>,
}

impl QuicBinding {
    /// Binds the QUIC endpoint with a pure-Rust `rcgen` certificate stored in `state_dir`, on
    /// `http_addr` where `settings` names no other address or port. Port 0 takes a free port.
    ///
    /// # Errors
    /// When the certificate cannot be read or written, or the address cannot be bound. A port in
    /// use is an error: no other port is tried.
    pub fn bind(
        state_dir: &Path,
        http_addr: SocketAddr,
        settings: QuicSettings,
    ) -> io::Result<Self> {
        let (cert_der, key_der, cert_sha256) = load_or_create_cert(state_dir)?;
        let server_config = build_server_config(cert_der, key_der)?;
        let bind_addr = SocketAddr::new(
            settings.host.unwrap_or(http_addr.ip()),
            settings.port.unwrap_or(http_addr.port()),
        );
        let endpoint = quinn::Endpoint::server(server_config, bind_addr).map_err(|err| {
            io::Error::new(err.kind(), format!("cannot bind udp {bind_addr}: {err}"))
        })?;
        let local_addr = endpoint.local_addr()?;
        Ok(Self {
            endpoint,
            info: QuicEndpointInfo {
                port: local_addr.port(),
                cert_sha256,
                alpn: QUIC_ALPN_STR.to_owned(),
            },
            local_addr,
            allow_peer: settings.allow_peer,
        })
    }
}

/// What every connection of one listener shares.
struct Shared {
    table: Arc<MethodTable>,
    auth: Arc<AuthStore>,
    engine: Option<Arc<dyn conn_engine::Engine>>,
    turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
    environment_id: String,
    shutdown: Option<Shutdown>,
    last_peer_addr: Arc<Mutex<Option<SocketAddr>>>,
}

/// Running QUIC listener bound alongside the HTTP/WS server.
pub struct QuicListener {
    endpoint: quinn::Endpoint,
    info: QuicEndpointInfo,
    local_addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    last_peer_addr: Arc<Mutex<Option<SocketAddr>>>,
}

impl std::fmt::Debug for QuicListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicListener")
            .field("local_addr", &self.local_addr)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl QuicListener {
    /// Binds as the environment says ([`QuicSettings::from_env`]) and serves, without a turn hub
    /// or a server shutdown to follow.
    pub fn start(
        state_dir: &Path,
        http_addr: SocketAddr,
        table: Arc<MethodTable>,
        auth: Arc<AuthStore>,
        engine: Option<Arc<dyn conn_engine::Engine>>,
        environment_id: String,
    ) -> io::Result<Self> {
        let binding = QuicBinding::bind(state_dir, http_addr, QuicSettings::from_env()?)?;
        Ok(Self::start_with_turn_hub(
            binding,
            table,
            auth,
            engine,
            None,
            environment_id,
            None,
        ))
    }

    /// Serves `binding`: the same [`MethodTable`], [`AuthStore`], and [`session_v3`] loop as
    /// binary WS v3, routing frames across 3 prioritized QUIC streams. An optional M2.3
    /// [`conn_engine::ThreadActorHub`] backs native `FetchTurns` and `SyncThread`. Every session
    /// closes with `1012 service restart` once `shutdown` triggers.
    pub fn start_with_turn_hub(
        binding: QuicBinding,
        table: Arc<MethodTable>,
        auth: Arc<AuthStore>,
        engine: Option<Arc<dyn conn_engine::Engine>>,
        turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
        environment_id: String,
        shutdown: Option<Shutdown>,
    ) -> Self {
        let QuicBinding {
            endpoint,
            info,
            local_addr,
            allow_peer,
        } = binding;
        let last_peer_addr = Arc::new(Mutex::new(None));
        let shared = Arc::new(Shared {
            table,
            auth,
            engine,
            turn_hub,
            environment_id,
            shutdown,
            last_peer_addr: last_peer_addr.clone(),
        });
        let accept_endpoint = endpoint.clone();
        let task = tokio::spawn(async move {
            while let Some(incoming) = accept_endpoint.accept().await {
                if !peer_allowed(allow_peer, incoming.remote_address().ip()) {
                    incoming.refuse();
                    continue;
                }
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        handle_connection(conn, &shared).await;
                    }
                });
            }
        });

        Self {
            endpoint,
            info,
            local_addr,
            task,
            last_peer_addr,
        }
    }

    /// Endpoint discovery payload published under `"quic"` in `/.well-known/conn/environment`.
    #[must_use]
    pub fn endpoint_info(&self) -> QuicEndpointInfo {
        self.info.clone()
    }

    /// Local UDP socket address bound by this QUIC listener.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Most recently observed peer UDP socket address (tracks live QUIC connection migration).
    #[must_use]
    pub fn last_peer_addr(&self) -> Option<SocketAddr> {
        self.last_peer_addr.lock().ok().and_then(|slot| *slot)
    }

    /// Stops accepting new QUIC connections, closes the remaining ones with `1012 service
    /// restart` and waits, at most [`STOP_FLUSH_TIMEOUT`], until the peers can have been told.
    pub async fn stop(self) {
        self.endpoint.close(
            u32::from(CLOSE_SERVICE_RESTART).into(),
            CLOSE_SERVICE_RESTART_REASON.as_bytes(),
        );
        let _ = tokio::time::timeout(STOP_FLUSH_TIMEOUT, self.endpoint.wait_idle()).await;
        self.task.abort();
    }
}

/// Whether a handshake from `peer` may go on. An IPv4 peer of a dual-stack socket counts as its
/// IPv4 address.
fn peer_allowed(allow_peer: Option<IpAddr>, peer: IpAddr) -> bool {
    allow_peer.is_none_or(|allowed| allowed.to_canonical() == peer.to_canonical())
}

/// Loads `<state_dir>/quic-cert.der` and `quic-key.der`, or generates a fresh pure-Rust ECDSA
/// P-256 self-signed certificate via `rcgen`.
pub(crate) fn load_or_create_cert(
    state_dir: &Path,
) -> io::Result<(CertificateDer<'static>, PrivateKeyDer<'static>, String)> {
    fs::create_dir_all(state_dir)?;
    let cert_path = state_dir.join("quic-cert.der");
    let key_path = state_dir.join("quic-key.der");

    if let (Ok(cert_bytes), Ok(key_bytes)) = (fs::read(&cert_path), fs::read(&key_path))
        && !cert_bytes.is_empty()
        && !key_bytes.is_empty()
    {
        let sha = sha256_hex(&cert_bytes);
        return Ok((
            CertificateDer::from(cert_bytes),
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes)),
            sha,
        ));
    }

    let mut params =
        rcgen::CertificateParams::new(vec!["localhost".to_owned(), "conn-server.local".to_owned()])
            .map_err(|err| io::Error::other(format!("rcgen params failed: {err}")))?;
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST,
        )));
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress(IpAddr::V6(
            std::net::Ipv6Addr::LOCALHOST,
        )));

    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|err| io::Error::other(format!("rcgen keypair failed: {err}")))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| io::Error::other(format!("rcgen self-signed cert failed: {err}")))?;
    let cert_bytes = cert.der().to_vec();
    let key_bytes = key_pair.serialize_der();

    fs::write(&cert_path, &cert_bytes)?;
    write_private_file(&key_path, &key_bytes)?;

    let sha = sha256_hex(&cert_bytes);
    Ok((
        CertificateDer::from(cert_bytes),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes)),
        sha,
    ))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    conn_support::hex::hex(digest.as_slice())
}

fn build_server_config(
    cert_der: CertificateDer<'static>,
    key_der: PrivateKeyDer<'static>,
) -> io::Result<quinn::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| io::Error::other(format!("rustls version error: {err}")))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|err| io::Error::other(format!("rustls cert error: {err}")))?;
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    tls.max_early_data_size = u32::MAX;

    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .map_err(|err| io::Error::other(format!("quinn tls config error: {err}")))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(15)));
    if let Ok(idle) = Duration::from_secs(120).try_into() {
        transport.max_idle_timeout(Some(idle));
    }
    transport.max_concurrent_bidi_streams(16u32.into());
    transport.max_concurrent_uni_streams(4u32.into());
    // Keep per-stream receive windows bounded relative to connection receive window so a
    // saturated Bulk stream (Stream 2) cannot starve Urgent (Stream 0) or Realtime (Stream 1).
    transport.stream_receive_window((4u32 * 1024 * 1024).into());
    transport.receive_window((16u32 * 1024 * 1024).into());
    // Stay at the 1200-byte UDP payload every QUIC path carries (RFC 9000, section 14): a path
    // MTU found by probing turns into a black hole when WireGuard, cellular or a userspace proxy
    // later carries less.
    transport.mtu_discovery_config(None);
    server_config.transport_config(Arc::new(transport));
    // Allow seamless Wi-Fi <-> 5G / WireGuard IP-change connection migration.
    server_config.migration(true);
    Ok(server_config)
}

/// Reads one 4-byte length-prefixed `conn-proto` frame from a QUIC [`quinn::RecvStream`].
async fn read_quic_frame(
    recv: &mut quinn::RecvStream,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, BinaryIncoming> {
    let mut len_buf = [0u8; LENGTH_PREFIX_BYTES];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(_) => return Err(BinaryIncoming::Closed),
    }
    let len = parse_length_prefix(len_buf, max_bytes).map_err(|_| BinaryIncoming::TooLarge)?;
    let mut payload = vec![0u8; len];
    match recv.read_exact(&mut payload).await {
        Ok(()) => Ok(Some(payload)),
        Err(_) => Err(BinaryIncoming::Closed),
    }
}

/// Writes one 4-byte length-prefixed payload onto a QUIC [`quinn::SendStream`].
async fn write_quic_frame(send: &mut quinn::SendStream, payload: &[u8]) -> bool {
    let Ok(len_u32) = u32::try_from(payload.len()) else {
        return false;
    };
    if send.write_all(&len_u32.to_be_bytes()).await.is_err() {
        return false;
    }
    send.write_all(payload).await.is_ok()
}

/// Shared task registry so every spawned lane reader/writer (including auxiliary streams
/// accepted later by `lane_acceptor`) is aborted deterministically when the session drops.
#[derive(Default)]
struct TaskRegistry {
    closed: bool,
    handles: Vec<AbortHandle>,
}

impl TaskRegistry {
    fn register(&mut self, handle: AbortHandle) {
        if self.closed {
            handle.abort();
        } else {
            self.handles.push(handle);
        }
    }

    fn abort_all(&mut self) {
        self.closed = true;
        for handle in self.handles.drain(..) {
            handle.abort();
        }
    }
}

/// Server-side 3-stream prioritized [`V3Transport`] over a single authenticated QUIC connection.
struct QuicV3Transport {
    conn: quinn::Connection,
    peer_slot: Arc<Mutex<Option<SocketAddr>>>,
    urgent_tx: mpsc::Sender<Vec<u8>>,
    realtime_tx: mpsc::Sender<Vec<u8>>,
    bulk_tx: mpsc::Sender<Vec<u8>>,
    urgent_rx: mpsc::Receiver<BinaryIncoming>,
    realtime_rx: mpsc::Receiver<BinaryIncoming>,
    bulk_rx: mpsc::Receiver<BinaryIncoming>,
    realtime_open: bool,
    bulk_open: bool,
    closed: bool,
    tasks: Arc<Mutex<TaskRegistry>>,
}

impl Drop for QuicV3Transport {
    fn drop(&mut self) {
        if let Ok(mut reg) = self.tasks.lock() {
            reg.abort_all();
        }
        if !self.closed {
            self.conn
                .close(u32::from(CLOSE_NORMAL).into(), b"session ended");
        }
    }
}

impl V3Transport for QuicV3Transport {
    async fn recv(&mut self) -> BinaryIncoming {
        // Strictly prioritize Urgent (Stream 0) > Realtime (Stream 1) > Bulk (Stream 2).
        // Closing an auxiliary lane (Realtime or Bulk) stops reading that lane without
        // tearing down the whole session while Stream 0 (Urgent) remains open.
        let msg = loop {
            tokio::select! {
                biased;
                item = self.urgent_rx.recv() => break item.unwrap_or(BinaryIncoming::Closed),
                item = self.realtime_rx.recv(), if self.realtime_open => match item {
                    Some(msg) => break msg,
                    None => self.realtime_open = false,
                },
                item = self.bulk_rx.recv(), if self.bulk_open => match item {
                    Some(msg) => break msg,
                    None => self.bulk_open = false,
                },
            }
        };
        if let Ok(mut slot) = self.peer_slot.lock() {
            *slot = Some(self.conn.remote_address());
        }
        msg
    }

    async fn send(&mut self, lane: StreamLane, bytes: Vec<u8>) -> bool {
        match lane {
            StreamLane::Urgent => self.urgent_tx.send(bytes).await.is_ok(),
            StreamLane::Realtime => {
                // Live preview frames are ephemeral: never block Stream 0 if the client never
                // opened Stream 1 or fell behind reading it.
                let _ = self.realtime_tx.try_send(bytes);
                true
            }
            StreamLane::Bulk => match self.bulk_tx.try_send(bytes) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => true,
                Err(mpsc::error::TrySendError::Full(bytes)) => {
                    // Bound waiting on an unopened or stalled Bulk lane so Stream 0 cannot deadlock.
                    tokio::time::timeout(AUX_SEND_TIMEOUT, self.bulk_tx.send(bytes))
                        .await
                        .is_ok_and(|res| res.is_ok())
                }
            },
        }
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        self.closed = true;
        self.conn.close(u32::from(code).into(), reason.as_bytes());
    }
}

fn spawn_lane_writer(
    mut send: quinn::SendStream,
    mut rx: mpsc::Receiver<Vec<u8>>,
    lane: StreamLane,
) -> tokio::task::JoinHandle<()> {
    let _ = send.set_priority(lane.quic_priority());
    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if !write_quic_frame(&mut send, &bytes).await {
                break;
            }
        }
        let _ = send.finish();
    })
}

fn spawn_lane_reader(
    mut recv: quinn::RecvStream,
    tx: mpsc::Sender<BinaryIncoming>,
    max_bytes: usize,
    lane: StreamLane,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match read_quic_frame(&mut recv, max_bytes).await {
                Ok(Some(bytes)) => {
                    if tx.send(BinaryIncoming::Frame(bytes)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    if lane == StreamLane::Urgent {
                        let _ = tx.send(BinaryIncoming::Closed).await;
                    }
                    break;
                }
                Err(incoming) => {
                    if lane == StreamLane::Urgent || matches!(incoming, BinaryIncoming::TooLarge) {
                        let _ = tx.send(incoming).await;
                    }
                    break;
                }
            }
        }
    })
}

async fn handle_connection(conn: quinn::Connection, shared: &Shared) {
    let auth = &shared.auth;
    if let Ok(mut slot) = shared.last_peer_addr.lock() {
        *slot = Some(conn.remote_address());
    }

    // Stream 0 (Urgent) must be the first bidirectional stream and carry ClientFrame::Auth
    // within a single combined AUTH_TIMEOUT budget.
    let auth_phase = tokio::time::timeout(AUTH_TIMEOUT, async {
        let (urgent_send, mut urgent_recv) = conn
            .accept_bi()
            .await
            .map_err(|_| (1008u32, b"auth timeout".as_slice()))?;
        let _ = urgent_send.set_priority(StreamLane::Urgent.quic_priority());

        let mut preamble = [0u8; 1];
        if urgent_recv.read_exact(&mut preamble).await.is_err()
            || StreamLane::from_byte(preamble[0]) != Some(StreamLane::Urgent)
        {
            return Err((1002u32, b"expected urgent lane preamble".as_slice()));
        }

        let first_bytes = match read_quic_frame(&mut urgent_recv, MAX_MESSAGE_BYTES).await {
            Ok(Some(bytes)) => bytes,
            _ => return Err((1008u32, b"missing auth frame".as_slice())),
        };
        Ok((urgent_send, urgent_recv, first_bytes))
    })
    .await;

    let (mut urgent_send, urgent_recv, first_bytes) = match auth_phase {
        Ok(Ok(parts)) => parts,
        Ok(Err((code, reason))) => {
            conn.close(code.into(), reason);
            return;
        }
        Err(_) => {
            conn.close(1008u32.into(), b"auth timeout");
            return;
        }
    };

    let Ok(ClientFrame::Auth {
        bearer_token,
        protocol_version,
    }) = decode_frame_with_limit::<ClientFrame>(&first_bytes, MAX_MESSAGE_BYTES)
    else {
        let _ = send_auth_err(&mut urgent_send, "invalid_request", "expected Auth frame").await;
        conn.close(1008u32.into(), b"expected auth");
        return;
    };

    if protocol_version != PROTOCOL_VERSION_V3 {
        let _ = send_auth_err(
            &mut urgent_send,
            "orchestration_protocol_incompatible",
            "QUIC transport requires conn-proto v3",
        )
        .await;
        conn.close(1002u32.into(), b"incompatible protocol");
        return;
    }

    let token_check = bearer_token.clone();
    let principal = match auth
        .blocking(move |store| store.authenticate_bearer(&token_check))
        .await
    {
        Ok(Ok(Some(principal))) => principal,
        Ok(Ok(None)) => {
            let _ = send_auth_err(&mut urgent_send, "invalid_credential", "invalid bearer").await;
            conn.close(1008u32.into(), b"invalid credential");
            return;
        }
        _ => {
            let _ = send_auth_err(
                &mut urgent_send,
                "internal_error",
                "auth verification failed",
            )
            .await;
            conn.close(1011u32.into(), b"auth error");
            return;
        }
    };

    let auth_ok = ServerFrame::AuthOk {
        protocol_version: PROTOCOL_VERSION_V3,
        environment_id: shared.environment_id.clone(),
    };
    let Ok(ok_bytes) = encode_frame(&auth_ok) else {
        return;
    };
    if !write_quic_frame(&mut urgent_send, &ok_bytes).await {
        return;
    }

    let session_id = principal.session_id.clone();
    let _connected = auth.connect(&session_id);
    // Shutdown waits for this session's close, as it does for a WebSocket's.
    let _shutdown_guard = shared.shutdown.as_ref().map(Shutdown::track);

    let (urgent_out_tx, urgent_out_rx) = mpsc::channel::<Vec<u8>>(LANE_OUTBOX_CAPACITY);
    let (realtime_out_tx, realtime_out_rx) = mpsc::channel::<Vec<u8>>(LANE_OUTBOX_CAPACITY);
    let (bulk_out_tx, bulk_out_rx) = mpsc::channel::<Vec<u8>>(LANE_OUTBOX_CAPACITY);

    let (urgent_in_tx, urgent_in_rx) = mpsc::channel::<BinaryIncoming>(LANE_INBOX_CAPACITY);
    let (realtime_in_tx, realtime_in_rx) = mpsc::channel::<BinaryIncoming>(LANE_INBOX_CAPACITY);
    let (bulk_in_tx, bulk_in_rx) = mpsc::channel::<BinaryIncoming>(LANE_INBOX_CAPACITY);

    let tasks = Arc::new(Mutex::new(TaskRegistry::default()));
    if let Ok(mut reg) = tasks.lock() {
        reg.register(
            spawn_lane_writer(urgent_send, urgent_out_rx, StreamLane::Urgent).abort_handle(),
        );
        reg.register(
            spawn_lane_reader(
                urgent_recv,
                urgent_in_tx,
                MAX_MESSAGE_BYTES,
                StreamLane::Urgent,
            )
            .abort_handle(),
        );
    }

    // Accept the Realtime (Stream 1) and Bulk (Stream 2) lanes asynchronously as the client opens them.
    let accept_conn = conn.clone();
    let acceptor_tasks = Arc::clone(&tasks);
    let mut realtime_out_rx = Some(realtime_out_rx);
    let mut bulk_out_rx = Some(bulk_out_rx);
    let lane_acceptor = tokio::spawn(async move {
        while let Ok((send, mut recv)) = accept_conn.accept_bi().await {
            let mut byte = [0u8; 1];
            if tokio::time::timeout(LANE_PREAMBLE_TIMEOUT, recv.read_exact(&mut byte))
                .await
                .ok()
                .and_then(Result::ok)
                .is_none()
            {
                continue;
            }
            match StreamLane::from_byte(byte[0]) {
                Some(StreamLane::Realtime) => {
                    if let Some(rx) = realtime_out_rx.take() {
                        let writer = spawn_lane_writer(send, rx, StreamLane::Realtime);
                        let reader = spawn_lane_reader(
                            recv,
                            realtime_in_tx.clone(),
                            MAX_MESSAGE_BYTES,
                            StreamLane::Realtime,
                        );
                        if let Ok(mut reg) = acceptor_tasks.lock() {
                            reg.register(writer.abort_handle());
                            reg.register(reader.abort_handle());
                        }
                    }
                }
                Some(StreamLane::Bulk) => {
                    if let Some(rx) = bulk_out_rx.take() {
                        let writer = spawn_lane_writer(send, rx, StreamLane::Bulk);
                        let reader = spawn_lane_reader(
                            recv,
                            bulk_in_tx.clone(),
                            MAX_MESSAGE_BYTES,
                            StreamLane::Bulk,
                        );
                        if let Ok(mut reg) = acceptor_tasks.lock() {
                            reg.register(writer.abort_handle());
                            reg.register(reader.abort_handle());
                        }
                    }
                }
                _ => {}
            }
        }
    });
    if let Ok(mut reg) = tasks.lock() {
        reg.register(lane_acceptor.abort_handle());
    }

    let conn_for_revoke = conn.clone();
    let transport = QuicV3Transport {
        conn,
        peer_slot: shared.last_peer_addr.clone(),
        urgent_tx: urgent_out_tx,
        realtime_tx: realtime_out_tx,
        bulk_tx: bulk_out_tx,
        urgent_rx: urgent_in_rx,
        realtime_rx: realtime_in_rx,
        bulk_rx: bulk_in_rx,
        realtime_open: true,
        bulk_open: true,
        closed: false,
        tasks,
    };

    let options = SessionOptions {
        frame_parts: false,
        max_message_bytes: MAX_MESSAGE_BYTES,
        context: CallContext {
            headers: Vec::new(),
            principal: Some(Arc::new(principal)),
            ..CallContext::default()
        },
        gate: None,
        engine: shared.engine.clone(),
        turn_hub: shared.turn_hub.clone(),
        shutdown: shared.shutdown.as_ref().map(Shutdown::watch),
    };

    tokio::select! {
        _ = session_v3::run(transport, shared.table.clone(), options) => {}
        _ = async {
            revoked(auth, &session_id).await;
            conn_for_revoke.close(u32::from(CLOSE_POLICY).into(), b"access revoked");
        } => {}
    }
}

async fn send_auth_err(send: &mut quinn::SendStream, code: &str, message: &str) -> bool {
    let frame = ServerFrame::AuthErr {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    let Ok(bytes) = encode_frame(&frame) else {
        return false;
    };
    let ok = write_quic_frame(send, &bytes).await;
    let _ = send.finish();
    // Wait briefly for the peer to ack the AuthErr stream FIN before CONNECTION_CLOSE.
    let _ = tokio::time::timeout(Duration::from_millis(100), send.stopped()).await;
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An address variable that holds no IP address stops the start; it never means "unset".
    #[test]
    fn an_address_variable_is_an_ip_address_or_an_error() {
        let parse = |value: Option<&str>| parse_ip(QUIC_ALLOW_PEER_ENV, value.map(Into::into));
        assert_eq!(parse(None).unwrap(), None);
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        assert_eq!(parse(Some(" 192.0.2.1 ")).unwrap(), Some(ip));
        for invalid in ["", "gateway.example", "192.0.2.1:3773", "192.0.2.0/24"] {
            let error = parse(Some(invalid)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{invalid:?}");
            assert!(error.to_string().contains(QUIC_ALLOW_PEER_ENV), "{error}");
        }
    }

    #[test]
    fn a_dual_stack_socket_sees_an_ipv4_peer_as_itself() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        assert!(peer_allowed(None, ip("198.51.100.7")));
        let allowed = Some(ip("192.0.2.1"));
        assert!(peer_allowed(allowed, ip("192.0.2.1")));
        assert!(peer_allowed(allowed, ip("::ffff:192.0.2.1")));
        assert!(!peer_allowed(allowed, ip("192.0.2.2")));
    }

    /// No path MTU probing: UDP payloads stay at 1200 bytes.
    #[test]
    fn the_server_never_probes_the_path_mtu() {
        let dir = std::env::temp_dir().join(format!("conn-quic-mtu-{}", conn_support::uuid_v4()));
        let (cert, key, _) = load_or_create_cert(&dir).unwrap();
        let config = build_server_config(cert, key).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let transport = format!("{:?}", config.transport);
        assert!(transport.contains("initial_mtu: 1200"), "{transport}");
        assert!(
            transport.contains("mtu_discovery_config: None"),
            "{transport}"
        );
    }
}
