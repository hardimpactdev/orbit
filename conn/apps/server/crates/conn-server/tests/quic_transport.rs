//! M2.2 integration tests and repeatable same-clock `--state-dir <tmp>` benchmarks for
//! `conn-server`'s optional `quinn` QUIC transport:
//! 1. Head-of-line isolation: urgent `Stop` RPCs on Stream 0 and a LiveFrame token stream on
//!    Stream 1 complete while a 2 MiB bulk transfer on Stream 2 is held incomplete, unlike
//!    single-stream WS v3 (deterministic), plus a same-clock Stop latency benchmark.
//! 2. Pure-Rust `rcgen` cert persistence + SHA-256 cert pinning rejection + bearer auth check.
//! 3. Sleep/wake TLS 1.3 session-ticket reconnect + live UDP `rebind` connection migration.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use conn_proto::{
    ClientFrame, LENGTH_PREFIX_BYTES, LiveFrame, MAX_WIRE_FRAME_BYTES, PROTOCOL_VERSION_V3,
    QUIC_ALPN, QuicEndpointInfo, RpcExit, RpcRequest, ServerFrame, StreamChunkItem, StreamLane,
    WireRequestId, decode_frame_with_limit, encode_frame, parse_length_prefix,
};
use conn_server::{
    AppState,
    auth::{AuthStore, ClientInfo},
    environment::Environment,
    methods::Deps,
    quic::{QuicBinding, QuicListener, QuicSettings},
    router,
    session::{CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON, Shutdown},
    table::MethodTable,
};
use futures_util::{SinkExt, StreamExt};
use rustls::{
    CertificateError, DigitallySignedStruct, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

fn temp_state_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "conn-m22-{tag}-{}",
        conn_support::hex::random_hex(6)
    ));
    std::fs::create_dir_all(&dir).expect("create isolated state-dir");
    dir
}

/// Deterministic high-entropy payload so LZ4 does not compress the bulk data away.
fn incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    for chunk in out.chunks_mut(8) {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let val = state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&val[..n]);
    }
    out
}

#[derive(Debug)]
struct TestPinnedVerifier {
    expected_sha256: String,
    supported: WebPkiSupportedAlgorithms,
}

impl TestPinnedVerifier {
    fn new(expected_sha256: String) -> Self {
        Self {
            expected_sha256,
            supported: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for TestPinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = Sha256::digest(end_entity.as_ref());
        let actual = conn_support::hex::hex(digest.as_slice());
        if actual == self.expected_sha256 {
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

fn build_client_tls(cert_sha256: &str) -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(TestPinnedVerifier::new(cert_sha256.to_owned())))
        .with_no_client_auth();
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    tls.resumption = rustls::client::Resumption::in_memory_sessions(32);
    tls.enable_early_data = true;
    Arc::new(tls)
}

fn build_client_endpoint(tls: Arc<rustls::ClientConfig>) -> quinn::Endpoint {
    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quinn tls");
    let mut cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(15)));
    transport.stream_receive_window((4u32 * 1024 * 1024).into());
    transport.receive_window((16u32 * 1024 * 1024).into());
    cfg.transport_config(Arc::new(transport));
    let mut endpoint = quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("bind client udp");
    endpoint.set_default_client_config(cfg);
    endpoint
}

async fn write_framed(send: &mut quinn::SendStream, frame: &ClientFrame) {
    let bytes = encode_frame(frame).expect("encode client frame");
    let len = u32::try_from(bytes.len()).expect("len u32");
    send.write_all(&len.to_be_bytes())
        .await
        .expect("write length prefix");
    send.write_all(&bytes).await.expect("write frame body");
}

async fn read_framed(recv: &mut quinn::RecvStream) -> ServerFrame {
    let mut len_buf = [0u8; LENGTH_PREFIX_BYTES];
    recv.read_exact(&mut len_buf)
        .await
        .expect("read length prefix");
    let len = parse_length_prefix(len_buf, MAX_WIRE_FRAME_BYTES).expect("parse len");
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await.expect("read body");
    decode_frame_with_limit(&payload, MAX_WIRE_FRAME_BYTES).expect("decode server frame")
}

struct QuicTestServer {
    http_addr: SocketAddr,
    quic_info: QuicEndpointInfo,
    quic_listener: Option<QuicListener>,
    auth: Arc<AuthStore>,
    bearer: String,
    session_id: String,
    state_dir: std::path::PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for QuicTestServer {
    fn drop(&mut self) {
        if let Some(q) = self.quic_listener.take() {
            tokio::spawn(q.stop());
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

/// A CLI session (subject `cli-issued-session`) with the standard scopes. It may enter incoming routes,
/// unlike a session an ordinary pairing code grants (plan 227).
fn cli_session(auth: &AuthStore) -> conn_server::auth::IssuedSession {
    auth.issue_session(conn_server::auth::SessionRequest {
        scopes: conn_server::auth::STANDARD_SCOPES
            .iter()
            .map(|scope| (*scope).to_owned())
            .collect(),
        label: Some("quic-test".to_owned()),
        subject: None,
        ttl_ms: 60 * 60 * 1000,
    })
    .expect("issue cli session")
}

async fn start_quic_and_http_server(tag: &str, table: MethodTable) -> QuicTestServer {
    let state_dir = temp_state_dir(tag);
    let env = Arc::new(
        Environment::load(
            &state_dir,
            Some(format!("m22-{tag}")),
            state_dir.clone(),
            Default::default(),
        )
        .expect("load isolated environment"),
    );
    let auth: Arc<AuthStore> = env.auth.clone();
    // Plan 227: an ordinary pairing session no longer enters, so the fixture uses a CLI session
    // with the standard scopes a paired device had.
    let exchanged = cli_session(&auth);

    let tcp = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tcp listener");
    let http_addr = tcp.local_addr().expect("http addr");
    let table = Arc::new(table);

    let quic_listener = QuicListener::start(
        &state_dir,
        http_addr,
        table.clone(),
        auth.clone(),
        None,
        env.environment_id().to_owned(),
    )
    .expect("start quic listener");
    let quic_info = quic_listener.endpoint_info();

    let deps = Deps {
        quic: Some(quic_info.clone()),
        ..Deps::default()
    };
    let state = AppState {
        table,
        auth: auth.clone(),
        descriptor: env.subscribe_descriptor(),
        engine: None,
        deps,
    };
    let app = router(state);
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let tcp = axum::serve::ListenerExt::tap_io(tcp, |s| {
            let _ = s.set_nodelay(true);
        });
        let _ = axum::serve(tcp, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    QuicTestServer {
        http_addr,
        quic_info,
        quic_listener: Some(quic_listener),
        auth,
        bearer: exchanged.token,
        session_id: exchanged.principal.session_id,
        state_dir,
        shutdown: Some(tx),
    }
}

struct ThreeStreamClient {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    urgent_send: quinn::SendStream,
    urgent_recv: quinn::RecvStream,
    _realtime_send: quinn::SendStream,
    realtime_recv: quinn::RecvStream,
    bulk_send: quinn::SendStream,
    bulk_recv: quinn::RecvStream,
}

async fn connect_three_streams(
    addr: SocketAddr,
    tls: Arc<rustls::ClientConfig>,
    bearer: &str,
) -> ThreeStreamClient {
    let endpoint = build_client_endpoint(tls);
    let conn = endpoint
        .connect(addr, "localhost")
        .expect("connect quic")
        .await
        .expect("quic handshake");

    let (mut urgent_send, mut urgent_recv) = conn.open_bi().await.expect("open urgent");
    let _ = urgent_send.set_priority(StreamLane::Urgent.quic_priority());
    urgent_send
        .write_all(&[StreamLane::Urgent as u8])
        .await
        .expect("write urgent preamble");
    write_framed(
        &mut urgent_send,
        &ClientFrame::Auth {
            bearer_token: bearer.to_owned(),
            protocol_version: PROTOCOL_VERSION_V3,
        },
    )
    .await;
    let reply = read_framed(&mut urgent_recv).await;
    assert!(
        matches!(
            reply,
            ServerFrame::AuthOk {
                protocol_version: 3,
                ..
            }
        ),
        "expected AuthOk, got {reply:?}"
    );

    let (mut realtime_send, realtime_recv) = conn.open_bi().await.expect("open realtime");
    let _ = realtime_send.set_priority(StreamLane::Realtime.quic_priority());
    realtime_send
        .write_all(&[StreamLane::Realtime as u8])
        .await
        .expect("write realtime preamble");

    let (mut bulk_send, bulk_recv) = conn.open_bi().await.expect("open bulk");
    let _ = bulk_send.set_priority(StreamLane::Bulk.quic_priority());
    bulk_send
        .write_all(&[StreamLane::Bulk as u8])
        .await
        .expect("write bulk preamble");

    ThreeStreamClient {
        endpoint,
        conn,
        urgent_send,
        urgent_recv,
        _realtime_send: realtime_send,
        realtime_recv,
        bulk_send,
        bulk_recv,
    }
}

fn percentile_ms(samples: &[f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Plan 227: a session an ordinary pairing code granted must not enter over QUIC, though the
/// code and the exchange still work. The handshake answers `invalid_credential`, as for a
/// forged bearer.
#[tokio::test]
async fn quic_refuses_an_ordinary_pairing_session() {
    let dir = temp_state_dir("pairing-refused");
    let auth = AuthStore::in_memory();
    let pairing = auth
        .issue_pairing_code(None, conn_server::auth::PAIRING_CODE_TTL_MS)
        .expect("issue pairing");
    let paired = auth
        .exchange(&pairing.code, None, ClientInfo::default())
        .expect("exchange");
    // Control: a CLI session on the same listener enters.
    let allowed = cli_session(&auth);

    let listener = QuicListener::start(
        &dir,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(MethodTable::new()),
        auth,
        None,
        "env-refuse".to_owned(),
    )
    .expect("start listener");
    let sha = listener.endpoint_info().cert_sha256;

    let endpoint = build_client_endpoint(build_client_tls(&sha));
    let conn = endpoint
        .connect(listener.local_addr(), "localhost")
        .expect("connect")
        .await
        .expect("tls verified");
    let (mut send, mut recv) = conn.open_bi().await.expect("open bi");
    send.write_all(&[StreamLane::Urgent as u8])
        .await
        .expect("preamble");
    write_framed(
        &mut send,
        &ClientFrame::Auth {
            bearer_token: paired.token.clone(),
            protocol_version: PROTOCOL_VERSION_V3,
        },
    )
    .await;
    let reply = read_framed(&mut recv).await;
    assert!(
        matches!(
            reply,
            ServerFrame::AuthErr { ref code, .. } if code == "invalid_credential"
        ),
        "an ordinary pairing session must be refused with invalid_credential, got {reply:?}"
    );
    conn.close(0u32.into(), b"done");

    let ok = connect_three_streams(
        listener.local_addr(),
        build_client_tls(&sha),
        &allowed.token,
    )
    .await;
    ok.conn.close(0u32.into(), b"done");

    listener.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quic_cert_pinning_rejects_mismatched_fingerprint_and_persists_across_restart() {
    let dir = temp_state_dir("cert-pin");
    let table = Arc::new(MethodTable::new());
    let auth = AuthStore::in_memory();
    let bearer = cli_session(&auth).token;

    // Start listener #1, record cert fingerprint, stop it.
    let q1 = QuicListener::start(
        &dir,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        table.clone(),
        auth.clone(),
        None,
        "env-pin".to_owned(),
    )
    .expect("start listener 1");
    let sha1 = q1.endpoint_info().cert_sha256;
    assert_eq!(sha1.len(), 64, "certSha256 must be 64 lowercase hex chars");
    q1.stop().await;

    // Restart listener #2 on same state_dir -> must reuse exact same rcgen cert & fingerprint.
    let q2 = QuicListener::start(
        &dir,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        table,
        auth,
        None,
        "env-pin".to_owned(),
    )
    .expect("start listener 2");
    let sha2 = q2.endpoint_info().cert_sha256;
    assert_eq!(
        sha1, sha2,
        "rcgen certificate fingerprint must persist across restarts in state_dir"
    );

    // Wrong SHA-256 pin must be rejected during TLS handshake.
    let wrong_tls = build_client_tls(&"0".repeat(64));
    let wrong_ep = build_client_endpoint(wrong_tls);
    let err = wrong_ep
        .connect(q2.local_addr(), "localhost")
        .expect("start connect")
        .await;
    assert!(
        err.is_err(),
        "mismatched certSha256 pin must fail QUIC TLS verification"
    );

    // Correct pin + invalid bearer must receive AuthErr.
    let good_tls = build_client_tls(&sha2);
    let good_ep = build_client_endpoint(good_tls);
    let conn = good_ep
        .connect(q2.local_addr(), "localhost")
        .expect("connect")
        .await
        .expect("tls verified");
    let (mut send, mut recv) = conn.open_bi().await.expect("open bi");
    send.write_all(&[StreamLane::Urgent as u8])
        .await
        .expect("preamble");
    write_framed(
        &mut send,
        &ClientFrame::Auth {
            bearer_token: "forged-token".to_owned(),
            protocol_version: PROTOCOL_VERSION_V3,
        },
    )
    .await;
    let reply = read_framed(&mut recv).await;
    assert!(
        matches!(
            reply,
            ServerFrame::AuthErr { ref code, .. } if code == "invalid_credential"
        ),
        "forged bearer must be rejected with invalid_credential, got {reply:?}"
    );
    conn.close(0u32.into(), b"done");

    // Valid bearer succeeds.
    let valid_client =
        connect_three_streams(q2.local_addr(), build_client_tls(&sha2), &bearer).await;
    valid_client.conn.close(0u32.into(), b"done");

    q2.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quic_sleep_wake_reconnect_with_session_resumption_and_ip_port_migration() {
    let mut table = MethodTable::new();
    table.unary("server.probe", |_, _: Value| async {
        Ok(json!({"alive": true}))
    });

    let server = start_quic_and_http_server("migrate", table).await;
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);

    // Verify /.well-known/conn/environment advertises quic discovery metadata.
    let mut raw_http = tokio::net::TcpStream::connect(server.http_addr)
        .await
        .expect("connect http");
    tokio::io::AsyncWriteExt::write_all(
        &mut raw_http,
        format!(
            "GET /.well-known/conn/environment HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            server.http_addr
        )
        .as_bytes(),
    )
    .await
    .expect("send discovery GET");
    let mut resp = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut raw_http, &mut resp)
        .await
        .expect("read discovery");
    let (_, body) = resp.split_once("\r\n\r\n").expect("body");
    let desc: Value = serde_json::from_str(body).expect("descriptor json");
    assert_eq!(
        desc["quic"]["port"].as_u64(),
        Some(u64::from(server.quic_info.port)),
        "descriptor must advertise quic.port"
    );
    assert_eq!(
        desc["quic"]["certSha256"].as_str(),
        Some(server.quic_info.cert_sha256.as_str()),
        "descriptor must advertise quic.certSha256"
    );

    // 1. Cold handshake with reusable TLS 1.3 ClientConfig (caches session ticket).
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let t_cold = Instant::now();
    let mut c1 = connect_three_streams(quic_addr, tls.clone(), &server.bearer).await;
    let cold_connect_ms = t_cold.elapsed().as_secs_f64() * 1e3;

    // Exercise RPC so TLS 1.3 NewSessionTicket arrives cleanly.
    write_framed(&mut c1.urgent_send, &ClientFrame::Ping { nonce: 1 }).await;
    assert_eq!(
        read_framed(&mut c1.urgent_recv).await,
        ServerFrame::Pong { nonce: 1 },
        "initial ping must succeed"
    );
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Simulate laptop sleep/wake: close first QUIC connection and reconnect with cached TLS ticket.
    c1.conn.close(0u32.into(), b"sleep");
    drop(c1);

    let t_resume = Instant::now();
    let mut c2 = connect_three_streams(quic_addr, tls, &server.bearer).await;
    let resumed_connect_ms = t_resume.elapsed().as_secs_f64() * 1e3;
    let stable_before = c2.conn.stable_id();
    let local_before = c2.endpoint.local_addr().expect("local addr before");

    write_framed(&mut c2.urgent_send, &ClientFrame::Ping { nonce: 2 }).await;
    assert_eq!(
        read_framed(&mut c2.urgent_recv).await,
        ServerFrame::Pong { nonce: 2 },
        "resumed ping must succeed"
    );
    let server_peer_before = server
        .quic_listener
        .as_ref()
        .expect("quic listener")
        .last_peer_addr()
        .expect("peer addr before migration");
    assert_eq!(
        server_peer_before, local_before,
        "server must observe client's initial UDP socket"
    );

    // 2. Live connection migration (Wi-Fi <-> 5G / WireGuard endpoint change via Endpoint::rebind).
    let migrated_udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("bind new udp socket");
    let local_after = migrated_udp.local_addr().expect("migrated local addr");
    assert_ne!(
        local_before, local_after,
        "migrated UDP socket must have a distinct local port"
    );
    let t_migrate = Instant::now();
    c2.endpoint
        .rebind(migrated_udp)
        .expect("rebind endpoint for migration");

    // Send urgent RPC + Ping on the EXACT SAME live QUIC connection after migration (zero reconnect!).
    write_framed(
        &mut c2.urgent_send,
        &ClientFrame::Request(RpcRequest {
            id: WireRequestId::Number(77),
            tag: "server.probe".to_owned(),
            payload_json: b"{}".to_vec(),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        }),
    )
    .await;
    let probe_reply = read_framed(&mut c2.urgent_recv).await;
    let migrate_rpc_ms = t_migrate.elapsed().as_secs_f64() * 1e3;
    let ServerFrame::Exit {
        request_id: WireRequestId::Number(77),
        exit: RpcExit::Success { value_json },
    } = probe_reply
    else {
        panic!("expected probe Success exit after migration, got {probe_reply:?}");
    };
    let val: Value = serde_json::from_slice(&value_json).expect("probe json");
    assert_eq!(val["alive"], true, "RPC must succeed across live migration");
    assert_eq!(
        c2.conn.stable_id(),
        stable_before,
        "QUIC stable_id must remain unchanged across live migration (zero reconnect)"
    );

    // Confirm the server observed the client's migrated UDP peer address on the live session.
    let server_peer_after = server
        .quic_listener
        .as_ref()
        .expect("quic listener")
        .last_peer_addr()
        .expect("peer addr after migration");
    assert_eq!(
        server_peer_after, local_after,
        "server must observe migrated UDP SocketAddr ({local_after}), saw {server_peer_after}"
    );

    println!(
        "\n=== M2.2 Reconnect & Migration Proof (isolated --state-dir={}) ===\n[Reconnect] cold_handshake={cold_connect_ms:.2}ms | session_ticket_resume={resumed_connect_ms:.2}ms\n[Migration] {local_before} -> {local_after} | stable_id={stable_before} (0 reconnects) | post_migration_rpc={migrate_rpc_ms:.2}ms | server_observed_peer={server_peer_after}\n",
        server.state_dir.display()
    );

    c2.conn.close(0u32.into(), b"done");
}

// -------------------------------------------------------------------------
// M2.2 head-of-line (HoL) fixtures shared by the gated proofs and the timing benchmark.
// -------------------------------------------------------------------------

/// Live tokens the `orchestration.subscribeThread` fixture streams, 2 ms apart.
const HOL_STREAM_TOKENS: usize = 40;
/// Bulk flood: 8 x 256 KiB = 2 MiB of incompressible `BulkPayload` data (> 1 MiB).
const HOL_BULK_CHUNKS: usize = 8;
const HOL_BULK_CHUNK_BYTES: usize = 256 * 1024;
const HOL_SUBSCRIBE_ID: i64 = 1000;
const HOL_BULK_FIRST_ID: i64 = 2000;
const HOL_STOP_FIRST_ID: i64 = 3000;
/// Bound on each wait in the gated proofs. Every awaited event happens in milliseconds; the
/// bound only turns a lost event into a failure instead of a hang.
const HOL_STEP: Duration = Duration::from_secs(10);

/// `orchestration.forceStopThread` answers `{"stopped":true}`; `orchestration.subscribeThread`
/// streams [`HOL_STREAM_TOKENS`] live preview deltas that spell [`hol_expected_live_text`].
fn hol_method_table() -> MethodTable {
    let mut table = MethodTable::new();
    table.unary("orchestration.forceStopThread", |_, _: Value| async {
        Ok(json!({"stopped": true}))
    });
    table.stream("orchestration.subscribeThread", |_, _: Value| async move {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            for i in 0..HOL_STREAM_TOKENS {
                let frame = if i == 0 {
                    json!({
                        "kind": "livePreview",
                        "action": "replace",
                        "itemId": "hol-item",
                        "itemType": "assistantMessage",
                        "epoch": 1,
                        "text": "tok0 "
                    })
                } else {
                    json!({
                        "kind": "livePreview",
                        "action": "append",
                        "itemId": "hol-item",
                        "itemType": "assistantMessage",
                        "epoch": 1,
                        "offset": i * 5,
                        "delta": format!("t{i:02}  "),
                    })
                };
                if tx.send(Ok(frame)).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        Ok(rx)
    });
    table
}

fn hol_expected_live_text() -> String {
    let mut text = "tok0 ".to_owned();
    for i in 1..HOL_STREAM_TOKENS {
        text.push_str(&format!("t{i:02}  "));
    }
    text
}

fn hol_subscribe(thread_id: &str) -> ClientFrame {
    ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(HOL_SUBSCRIBE_ID),
        tag: "orchestration.subscribeThread".to_owned(),
        payload_json: format!(r#"{{"threadId":"{thread_id}","acceptLivePreviews":true}}"#)
            .into_bytes(),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    })
}

fn hol_stop(id: i64, thread_id: &str) -> ClientFrame {
    ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(id),
        tag: "orchestration.forceStopThread".to_owned(),
        payload_json: format!(r#"{{"threadId":"{thread_id}"}}"#).into_bytes(),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    })
}

/// Encoded `BulkPayload` frame for bulk chunk `index` (request id `2000 + index`).
fn hol_bulk_frame(index: usize, blob: &[u8]) -> Vec<u8> {
    encode_frame(&ClientFrame::BulkPayload {
        request_id: WireRequestId::Number(HOL_BULK_FIRST_ID + index as i64),
        data: blob.to_vec(),
    })
    .expect("encode bulk payload")
}

fn length_prefix(frame: &[u8]) -> [u8; LENGTH_PREFIX_BYTES] {
    u32::try_from(frame.len()).expect("len u32").to_be_bytes()
}

/// Asserts a real `forceStopThread` success: `Exit::Success` carrying `{"stopped":true}`.
fn assert_stop_succeeded(id: i64, exit: &RpcExit) {
    let RpcExit::Success { value_json } = exit else {
        panic!("Stop {id} must succeed, got {exit:?}");
    };
    let value: Value = serde_json::from_slice(value_json).expect("Stop result json");
    assert_eq!(value, json!({"stopped": true}), "Stop {id} result");
}

/// Live preview text rebuilt from the `LiveFrame`s one subscription delivered.
#[derive(Debug, Default)]
struct LiveText {
    text: String,
    tokens: usize,
    frames: usize,
}

impl LiveText {
    fn apply(&mut self, frame: LiveFrame, thread_id: &str) {
        match frame {
            LiveFrame::Replace {
                thread_id: frame_thread,
                item_id,
                epoch,
                text,
                ..
            } => {
                assert_eq!(
                    (frame_thread.as_str(), item_id.as_str(), epoch),
                    (thread_id, "hol-item", 1),
                    "live frame must target the subscribed thread's item"
                );
                assert!(self.text.is_empty(), "replace must open the live item");
                self.text = text;
            }
            LiveFrame::Append {
                thread_id: frame_thread,
                item_id,
                epoch,
                offset,
                delta,
                ..
            } => {
                assert_eq!(
                    (frame_thread.as_str(), item_id.as_str(), epoch),
                    (thread_id, "hol-item", 1),
                    "live frame must target the subscribed thread's item"
                );
                assert_eq!(
                    offset,
                    self.text.len() as u64,
                    "append must continue the live text"
                );
                self.text.push_str(&delta);
            }
            other => panic!("unexpected live frame {other:?}"),
        }
        self.tokens += 1;
    }

    /// Applies a `Live` or all-`Live` `Chunk` server frame and returns its request id.
    fn apply_server_frame(&mut self, frame: ServerFrame, thread_id: &str) -> WireRequestId {
        self.frames += 1;
        match frame {
            ServerFrame::Live { request_id, frame } => {
                self.apply(frame, thread_id);
                request_id
            }
            ServerFrame::Chunk { request_id, items } => {
                for item in items {
                    let StreamChunkItem::Live(frame) = item else {
                        panic!("live subscription chunk carried a non-live item: {item:?}");
                    };
                    self.apply(frame, thread_id);
                }
                request_id
            }
            other => panic!("expected a live frame, got {other:?}"),
        }
    }
}

/// Reads one framed message, returning the read error (such as the connection's close code)
/// instead of panicking, so a reader task can report what it was still waiting for.
async fn try_read_framed(
    recv: &mut quinn::RecvStream,
) -> Result<ServerFrame, quinn::ReadExactError> {
    let mut len_buf = [0u8; LENGTH_PREFIX_BYTES];
    recv.read_exact(&mut len_buf).await?;
    let len = parse_length_prefix(len_buf, MAX_WIRE_FRAME_BYTES).expect("parse len");
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    Ok(decode_frame_with_limit(&payload, MAX_WIRE_FRAME_BYTES).expect("decode server frame"))
}

/// Stream 0 writer: the only owner of the urgent send stream, so `Stop` requests and live
/// `Ack`s from other tasks share it in the order they are queued.
///
/// Dropping the stream sends FIN and the server ends the session on Stream 0 EOF. Keep a
/// sender through the final `BulkAck`, then return the stream to the test for explicit teardown.
fn spawn_urgent_writer(
    mut send: quinn::SendStream,
) -> (
    mpsc::Sender<ClientFrame>,
    tokio::task::JoinHandle<quinn::SendStream>,
) {
    let (tx, mut rx) = mpsc::channel::<ClientFrame>(64);
    let task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            write_framed(&mut send, &frame).await;
        }
        send
    });
    (tx, task)
}

#[derive(Debug)]
struct ObservedExit {
    id: i64,
    exit: RpcExit,
    at: Instant,
}

/// One reply the Stream 0 reader saw. The reader forwards every frame and never judges it, so
/// the test task reports an unexpected reply instead of losing it to a reader panic.
#[derive(Debug)]
enum UrgentReply {
    Exit(ObservedExit),
    Pong(u64),
    Other(ServerFrame),
}

type UrgentRead = Result<UrgentReply, quinn::ReadExactError>;

/// Stream 0 reader: forwards every reply with the instant the client observed it. When the
/// stream ends it forwards the read error, so a wait that is cut short names the close code.
fn spawn_urgent_exit_reader(
    mut recv: quinn::RecvStream,
) -> (mpsc::Receiver<UrgentRead>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(64);
    let task = tokio::spawn(async move {
        loop {
            let read = try_read_framed(&mut recv).await.map(|frame| match frame {
                ServerFrame::Exit {
                    request_id: WireRequestId::Number(id),
                    exit,
                } => UrgentReply::Exit(ObservedExit {
                    id,
                    exit,
                    at: Instant::now(),
                }),
                ServerFrame::Pong { nonce } => UrgentReply::Pong(nonce),
                other => UrgentReply::Other(other),
            });
            let ended = read.is_err();
            if tx.send(read).await.is_err() || ended {
                return;
            }
        }
    });
    (rx, task)
}

/// Ping nonce of the Stream 0 completion barrier.
const HOL_BARRIER_NONCE: u64 = 0xB0B0;

fn hol_stop_ids(count: usize) -> std::ops::Range<i64> {
    HOL_STOP_FIRST_ID..HOL_STOP_FIRST_ID + count as i64
}

/// Exits observed on Stream 0, checked against the exact requests a test sends.
///
/// Each expected request may be answered once, across every read, including after its `Exit`
/// was consumed. A reply for any other request, a second reply, or any other frame fails the
/// test when it arrives. Results are kept in arrival order until consumed, so legitimate
/// out-of-order Exits still pass.
struct ExitLog {
    rx: mpsc::Receiver<UrgentRead>,
    reader: Option<tokio::task::JoinHandle<()>>,
    expected: std::collections::BTreeSet<i64>,
    answered: std::collections::BTreeSet<i64>,
    buffered: Vec<ObservedExit>,
    barrier_reached: bool,
}

impl ExitLog {
    fn new(
        (rx, reader): (mpsc::Receiver<UrgentRead>, tokio::task::JoinHandle<()>),
        expected: impl IntoIterator<Item = i64>,
    ) -> Self {
        Self {
            rx,
            reader: Some(reader),
            expected: expected.into_iter().collect(),
            answered: std::collections::BTreeSet::new(),
            buffered: Vec::new(),
            barrier_reached: false,
        }
    }

    /// Checks one reply as it arrives.
    fn accept(&mut self, read: UrgentRead) {
        match read {
            Ok(UrgentReply::Exit(exit)) => {
                assert!(
                    self.expected.contains(&exit.id),
                    "unexpected Exit for request {} on Stream 0: {:?}",
                    exit.id,
                    exit.exit
                );
                assert!(
                    self.answered.insert(exit.id),
                    "second Exit for request {} on Stream 0: {:?}",
                    exit.id,
                    exit.exit
                );
                self.buffered.push(exit);
            }
            Ok(UrgentReply::Pong(HOL_BARRIER_NONCE)) if !self.barrier_reached => {
                self.barrier_reached = true;
            }
            Ok(UrgentReply::Pong(nonce)) => panic!("unexpected Pong {nonce} on Stream 0"),
            Ok(UrgentReply::Other(frame)) => panic!("unexpected frame on Stream 0: {frame:?}"),
            Err(error) => panic!("Stream 0 closed early: {error:?}"),
        }
    }

    /// Receives and checks the next reply, bounded by [`HOL_STEP`].
    async fn receive(&mut self, waiting_for: &str) {
        let read = tokio::time::timeout(HOL_STEP, self.rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no {waiting_for} on Stream 0 within {HOL_STEP:?}"));
        match read {
            Some(read) => self.accept(read),
            None => self.reader_ended(waiting_for).await,
        }
    }

    /// The reader stopped without forwarding a read error: report its panic.
    async fn reader_ended(&mut self, waiting_for: &str) -> ! {
        let reader = self.reader.take().expect("Stream 0 reader handle");
        let joined = tokio::time::timeout(HOL_STEP, reader)
            .await
            .unwrap_or_else(|_| {
                panic!("Stream 0 reader hung while the test waited for {waiting_for}")
            });
        panic!("Stream 0 reader ended while the test waited for {waiting_for}: {joined:?}");
    }

    async fn wait(&mut self, id: i64) -> ObservedExit {
        assert!(
            self.expected.contains(&id),
            "the test waits for unexpected request {id}"
        );
        loop {
            if let Some(pos) = self.buffered.iter().position(|exit| exit.id == id) {
                return self.buffered.remove(pos);
            }
            assert!(
                !self.answered.contains(&id),
                "the Exit for request {id} was already consumed"
            );
            self.receive(&format!("Exit for request {id}")).await;
        }
    }

    /// Ids of the Exits received and not yet consumed, without waiting.
    fn ready_ids(&mut self) -> Vec<i64> {
        loop {
            match self.rx.try_recv() {
                Ok(read) => self.accept(read),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("Stream 0 reader ended without a read error")
                }
            }
        }
        self.buffered.iter().map(|exit| exit.id).collect()
    }

    /// Completion barrier on Stream 0. The server answers a Ping inline, behind every reply it
    /// already wrote to Stream 0, so every such reply is checked before the Pong. After it, each
    /// expected request must have exactly one consumed Exit and nothing may be left over.
    async fn barrier(&mut self, urgent_tx: &mpsc::Sender<ClientFrame>) {
        urgent_tx
            .send(ClientFrame::Ping {
                nonce: HOL_BARRIER_NONCE,
            })
            .await
            .expect("queue Stream 0 barrier Ping");
        while !self.barrier_reached {
            self.receive("barrier Pong").await;
        }
        let leftovers: Vec<_> = self.buffered.iter().map(|exit| exit.id).collect();
        assert!(
            leftovers.is_empty(),
            "Exits received but never consumed: {leftovers:?}"
        );
        assert_eq!(
            self.answered, self.expected,
            "every expected request must have exactly one Exit"
        );
    }

    /// Closes the connection and drains the reader until it ends, so it can never block on a
    /// full channel. Only the local close may end it; a late reply or another error fails.
    async fn close_and_drain(mut self, conn: &quinn::Connection) {
        conn.close(0u32.into(), b"done");
        loop {
            let read = tokio::time::timeout(HOL_STEP, self.rx.recv())
                .await
                .expect("Stream 0 reader ends after the local close");
            match read {
                None => break,
                Some(Err(quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(
                    quinn::ConnectionError::LocallyClosed,
                )))) => {}
                Some(Err(error)) => panic!("Stream 0 failed during teardown: {error:?}"),
                Some(Ok(reply)) => panic!("late Stream 0 reply after the barrier: {reply:?}"),
            }
        }
        let reader = self.reader.take().expect("Stream 0 reader handle");
        tokio::time::timeout(HOL_STEP, reader)
            .await
            .expect("Stream 0 reader finishes")
            .expect("Stream 0 reader");
    }
}

#[derive(Debug)]
struct ObservedAck {
    request_id: WireRequestId,
    received_bytes: u64,
    at: Instant,
}

/// Stream 2 reader: collects `expected` `BulkAck`s and publishes how many it has seen.
fn spawn_bulk_ack_reader(
    mut recv: quinn::RecvStream,
    expected: usize,
) -> (
    watch::Receiver<usize>,
    tokio::task::JoinHandle<Vec<ObservedAck>>,
) {
    let (count_tx, count_rx) = watch::channel(0usize);
    let task = tokio::spawn(async move {
        let mut acks = Vec::with_capacity(expected);
        while acks.len() < expected {
            let frame = try_read_framed(&mut recv).await.unwrap_or_else(|error| {
                panic!(
                    "bulk stream ended after {}/{expected} BulkAcks: {error:?}",
                    acks.len()
                )
            });
            match frame {
                ServerFrame::BulkAck {
                    request_id,
                    received_bytes,
                } => acks.push(ObservedAck {
                    request_id,
                    received_bytes,
                    at: Instant::now(),
                }),
                other => panic!("unexpected frame on the bulk stream: {other:?}"),
            }
            count_tx.send_replace(acks.len());
        }
        acks
    });
    (count_rx, task)
}

/// Asserts the server acked every bulk chunk once, in order, byte for byte.
fn assert_bulk_acks_exact(acks: &[ObservedAck]) {
    let ids: Vec<_> = acks.iter().map(|ack| ack.request_id.clone()).collect();
    let expected_ids: Vec<_> = (0..HOL_BULK_CHUNKS)
        .map(|i| WireRequestId::Number(HOL_BULK_FIRST_ID + i as i64))
        .collect();
    assert_eq!(
        ids, expected_ids,
        "every bulk chunk must be acked once, in order"
    );
    for ack in acks {
        assert_eq!(
            ack.received_bytes, HOL_BULK_CHUNK_BYTES as u64,
            "BulkAck {:?} must count the whole chunk",
            ack.request_id
        );
    }
}

#[derive(Debug)]
struct LiveRun {
    live: LiveText,
    gaps_ms: Vec<f64>,
}

/// Stream 1 reader: rebuilds the live text and acks each frame on Stream 0. The server sends at
/// most 8 unacked frames per subscription, so completing the stream also needs Stream 0.
fn spawn_live_reader(
    mut recv: quinn::RecvStream,
    thread_id: &'static str,
    acks: mpsc::Sender<ClientFrame>,
) -> tokio::task::JoinHandle<LiveRun> {
    tokio::spawn(async move {
        let mut live = LiveText::default();
        let mut gaps_ms = Vec::new();
        let mut last_at: Option<Instant> = None;
        while live.tokens < HOL_STREAM_TOKENS {
            let frame = try_read_framed(&mut recv).await.unwrap_or_else(|error| {
                panic!(
                    "live stream ended after {}/{HOL_STREAM_TOKENS} tokens: {error:?}",
                    live.tokens
                )
            });
            let now = Instant::now();
            if let Some(prev) = last_at {
                gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1e3);
            }
            last_at = Some(now);
            let request_id = live.apply_server_frame(frame, thread_id);
            assert_eq!(
                request_id,
                WireRequestId::Number(HOL_SUBSCRIBE_ID),
                "live frames must belong to the subscription"
            );
            acks.send(ClientFrame::Ack { request_id })
                .await
                .expect("queue live ack");
        }
        LiveRun { live, gaps_ms }
    })
}

async fn connect_ws_v3(
    server: &QuicTestServer,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let ws_url = format!("ws://{}/ws?orchestrationProtocol=3", server.http_addr);
    let mut req = ws_url.into_client_request().expect("ws url");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", server.bearer)).expect("auth header"),
    );
    let (ws, _) = connect_async(req).await.expect("connect ws v3");
    ws
}

/// Deterministic M2.2 HoL isolation proof, with no timing assertion.
///
/// The client writes bulk chunks 0-3 in full on Stream 2, then the length prefix and the first
/// half of chunk 4, and holds the rest. The server's real bulk reader cannot finish chunk 4, so
/// chunks 4-7 (1 MiB) stay outstanding. While they are held:
/// - 10 urgent `Stop` RPCs on Stream 0 each return `{"stopped":true}`;
/// - the subscription delivers all 40 live tokens on Stream 1, with its acks on Stream 0;
/// - the server acks chunks 0-3 and no later chunk.
///
/// Negative control: a `Stop` queued on Stream 2 behind the held remainder is the same RPC on the
/// same connection, but it is not answered until the gate opens. A gate that leaked bulk bytes
/// early would fail that check and the outstanding-bulk checks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_stop_and_live_complete_while_a_bulk_frame_is_held_incomplete() {
    const GATED_CHUNK: usize = HOL_BULK_CHUNKS / 2;
    const URGENT_STOPS: usize = 10;
    const CONTROL_STOP_ID: i64 = 4000;
    const THREAD: &str = "t-hol-gated";

    let server = start_quic_and_http_server("hol-gated", hol_method_table()).await;
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let ThreeStreamClient {
        endpoint: _endpoint,
        conn,
        urgent_send,
        urgent_recv,
        _realtime_send,
        realtime_recv,
        bulk_send,
        bulk_recv,
    } = connect_three_streams(quic_addr, tls, &server.bearer).await;

    let (urgent_tx, urgent_writer) = spawn_urgent_writer(urgent_send);
    // Exactly these requests get an Exit: the subscription, the urgent Stops and the control.
    let mut exits = ExitLog::new(
        spawn_urgent_exit_reader(urgent_recv),
        [HOL_SUBSCRIBE_ID, CONTROL_STOP_ID]
            .into_iter()
            .chain(hol_stop_ids(URGENT_STOPS)),
    );
    let (mut acked, bulk_reader) = spawn_bulk_ack_reader(bulk_recv, HOL_BULK_CHUNKS);

    let blob = incompressible_bytes(HOL_BULK_CHUNK_BYTES, 42);
    let (parked_tx, parked_rx) = oneshot::channel::<usize>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (control_tx, control_rx) = oneshot::channel::<ClientFrame>();
    let bulk_writer = tokio::spawn(async move {
        let mut send = bulk_send;
        let mut parked_tx = Some(parked_tx);
        let mut release_rx = Some(release_rx);
        for i in 0..HOL_BULK_CHUNKS {
            let frame = hol_bulk_frame(i, &blob);
            send.write_all(&length_prefix(&frame))
                .await
                .expect("write bulk length prefix");
            if i == GATED_CHUNK {
                let (head, tail) = frame.split_at(frame.len() / 2);
                send.write_all(head).await.expect("write held chunk head");
                if let Some(parked) = parked_tx.take() {
                    parked.send(tail.len()).expect("report parked bulk");
                }
                if let Some(release) = release_rx.take() {
                    release.await.expect("bulk gate release");
                }
                send.write_all(tail).await.expect("write held chunk tail");
            } else {
                send.write_all(&frame).await.expect("write bulk chunk");
            }
        }
        // Negative control: the same Stop RPC, queued on Stream 2 behind the held remainder.
        let control = control_rx.await.expect("Stop queued behind bulk");
        write_framed(&mut send, &control).await;
        send
    });

    let held_bytes = tokio::time::timeout(HOL_STEP, parked_rx)
        .await
        .expect("bulk writer parks inside chunk 4")
        .expect("bulk writer alive");

    // Establish that the server is consuming this transfer before testing either other lane.
    assert!(held_bytes > 0, "the gate must withhold actual bulk bytes");
    tokio::time::timeout(HOL_STEP, acked.wait_for(|n| *n >= GATED_CHUNK))
        .await
        .expect("server acks every chunk before the gate")
        .expect("bulk reader alive");
    // Queue the same RPC on the blocked writer before issuing any urgent Stop.
    control_tx
        .send(hol_stop(CONTROL_STOP_ID, THREAD))
        .expect("queue control Stop");
    let live_reader = spawn_live_reader(realtime_recv, THREAD, urgent_tx.clone());
    urgent_tx
        .send(hol_subscribe(THREAD))
        .await
        .expect("queue subscribe");
    for i in 0..URGENT_STOPS {
        let id = HOL_STOP_FIRST_ID + i as i64;
        let stop = hol_stop(id, THREAD);
        assert_eq!(StreamLane::for_client_frame(&stop), StreamLane::Urgent);
        urgent_tx.send(stop).await.expect("queue Stop");
        let observed = exits.wait(id).await;
        assert_stop_succeeded(id, &observed.exit);
    }
    let live_run = tokio::time::timeout(HOL_STEP, live_reader)
        .await
        .expect("all live tokens arrive while bulk is held")
        .expect("live reader");
    assert_eq!(live_run.live.tokens, HOL_STREAM_TOKENS, "live token count");
    assert_eq!(live_run.live.text, hol_expected_live_text(), "live text");
    let subscribe_exit = exits.wait(HOL_SUBSCRIBE_ID).await;
    assert!(
        matches!(subscribe_exit.exit, RpcExit::Success { .. }),
        "the live subscription must complete, got {:?}",
        subscribe_exit.exit
    );

    // The writer is still parked after all urgent and live responses have arrived.
    assert_eq!(
        *acked.borrow(),
        GATED_CHUNK,
        "no BulkAck may arrive for the held chunk or later chunks"
    );
    assert!(
        !bulk_writer.is_finished(),
        "the bulk writer must still hold {held_bytes} bytes of chunk {GATED_CHUNK}"
    );
    assert!(
        !exits.ready_ids().contains(&CONTROL_STOP_ID),
        "negative control: a Stop queued behind the held bulk bytes on Stream 2 must not be answered while they are held"
    );

    let released_at = Instant::now();
    release_tx.send(()).expect("release bulk gate");

    let _bulk_send = tokio::time::timeout(HOL_STEP, bulk_writer)
        .await
        .expect("bulk writer finishes after release")
        .expect("bulk writer");
    let acks = tokio::time::timeout(HOL_STEP, bulk_reader)
        .await
        .expect("every bulk chunk acked after release")
        .expect("bulk reader");
    assert_bulk_acks_exact(&acks);
    let control_exit = exits.wait(CONTROL_STOP_ID).await;
    assert_stop_succeeded(CONTROL_STOP_ID, &control_exit.exit);

    // All urgent and live replies and the first four acks were awaited before release.
    for ack in &acks[GATED_CHUNK..] {
        assert!(
            ack.at >= released_at,
            "bulk acknowledgement arrived before release"
        );
    }
    assert!(
        control_exit.at >= released_at,
        "control Stop bypassed the bulk gate"
    );

    println!(
        "\n=== M2.2 Gated HoL Isolation Proof (isolated --state-dir={}) ===\n[held] chunk {GATED_CHUNK} tail={held_bytes} B + {} later chunks outstanding | Stream 0: {URGENT_STOPS}/{URGENT_STOPS} Stop ok while held | Stream 1: {} tokens in {} frames while held | Stream 2 control Stop: answered only after release\n",
        server.state_dir.display(),
        HOL_BULK_CHUNKS - GATED_CHUNK - 1,
        live_run.live.tokens,
        live_run.live.frames,
    );

    // Every required response is read: now finish Stream 0 and surface any writer or reader error.
    exits.barrier(&urgent_tx).await;
    drop(urgent_tx);
    let _urgent_send = tokio::time::timeout(HOL_STEP, urgent_writer)
        .await
        .expect("urgent writer finishes")
        .expect("urgent writer");
    exits.close_and_drain(&conn).await;
}

/// Split one binary WS message at the same offset as the QUIC payload. A second data
/// message on this connection must wait for the final continuation frame.
fn ws_bulk_parts(bytes: &[u8]) -> [Message; 2] {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let (head, tail) = bytes.split_at(bytes.len() / 2);
    [
        Message::Frame(Frame::message(
            head.to_vec(),
            OpCode::Data(Data::Binary),
            false,
        )),
        Message::Frame(Frame::message(
            tail.to_vec(),
            OpCode::Data(Data::Continue),
            true,
        )),
    ]
}

/// Single-stream WS v3 contrast for the gated QUIC proof: the same Stop, issued while bulk chunk
/// 4 is held, waits behind it on the one TCP stream. The server answers it only after it has
/// read and acked every queued bulk chunk, so the order of replies is fixed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_v3_single_stream_answers_stop_only_after_the_held_bulk_chunk() {
    const GATED_CHUNK: usize = HOL_BULK_CHUNKS / 2;
    const STOP_ID: i64 = HOL_STOP_FIRST_ID;

    #[derive(Debug, PartialEq)]
    enum Reply {
        BulkAck(i64, u64),
        Exit(i64),
    }

    let server = start_quic_and_http_server("hol-gated-ws", hol_method_table()).await;
    let (mut ws_tx, mut ws_rx) = connect_ws_v3(&server).await.split();

    let blob = incompressible_bytes(HOL_BULK_CHUNK_BYTES, 42);
    let (parked_tx, parked_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (queued_tx, mut queued_rx) = mpsc::channel::<ClientFrame>(4);
    let writer = tokio::spawn(async move {
        let mut parked_tx = Some(parked_tx);
        let mut release_rx = Some(release_rx);
        for i in 0..HOL_BULK_CHUNKS {
            let frame = hol_bulk_frame(i, &blob);
            let remaining = if i == GATED_CHUNK {
                let [head, tail] = ws_bulk_parts(&frame);
                ws_tx.send(head).await.expect("send held WS chunk head");
                if let Some(parked) = parked_tx.take() {
                    parked.send(()).expect("report parked bulk");
                }
                if let Some(release) = release_rx.take() {
                    release.await.expect("bulk gate release");
                }
                tail
            } else {
                Message::Binary(frame.into())
            };
            ws_tx.send(remaining).await.expect("send bulk");
        }
        // One ordered stream: frames issued while the gate was closed follow the held bulk.
        while let Some(frame) = queued_rx.recv().await {
            let bytes = encode_frame(&frame).expect("encode queued frame");
            ws_tx
                .send(Message::Binary(bytes.into()))
                .await
                .expect("send queued frame");
        }
        ws_tx
    });

    tokio::time::timeout(HOL_STEP, parked_rx)
        .await
        .expect("ws writer parks inside chunk 4")
        .expect("ws writer alive");
    queued_tx
        .send(hol_stop(STOP_ID, "t-hol-gated-ws"))
        .await
        .expect("issue Stop while bulk is held");
    drop(queued_tx);

    let mut next_reply = async || -> Reply {
        let message = tokio::time::timeout(HOL_STEP, ws_rx.next())
            .await
            .expect("ws reply within bound")
            .expect("ws open")
            .expect("ws frame");
        let Message::Binary(bytes) = message else {
            panic!("expected a binary v3 frame, got {message:?}");
        };
        match decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode ws v3") {
            ServerFrame::BulkAck {
                request_id: WireRequestId::Number(id),
                received_bytes,
            } => Reply::BulkAck(id, received_bytes),
            ServerFrame::Exit {
                request_id: WireRequestId::Number(id),
                exit,
            } => {
                assert_stop_succeeded(id, &exit);
                Reply::Exit(id)
            }
            other => panic!("unexpected ws v3 frame: {other:?}"),
        }
    };

    let mut replies = Vec::new();
    while replies.len() < GATED_CHUNK {
        replies.push(next_reply().await);
    }
    release_tx.send(()).expect("release bulk gate");
    while replies.last() != Some(&Reply::Exit(STOP_ID)) {
        replies.push(next_reply().await);
    }

    let mut expected: Vec<Reply> = (0..HOL_BULK_CHUNKS)
        .map(|i| Reply::BulkAck(HOL_BULK_FIRST_ID + i as i64, HOL_BULK_CHUNK_BYTES as u64))
        .collect();
    expected.push(Reply::Exit(STOP_ID));
    assert_eq!(
        replies, expected,
        "single-stream WS v3 answers the Stop only after every held bulk chunk is acked"
    );

    let _ws_tx = tokio::time::timeout(HOL_STEP, writer)
        .await
        .expect("ws writer finishes")
        .expect("ws writer");
}

/// Paired benchmark rounds. Each round runs one WS and one QUIC 2 MiB transfer, so the pooled
/// comparison has 5 x 8 = 40 matched Stop samples per transport.
const HOL_BENCH_ROUNDS: usize = 5;
/// Fewest matched samples the pooled tail check accepts. At 40, the nearest-rank p95 is the 38th
/// smallest sample, so up to two isolated slow Stops cannot decide it.
const HOL_MIN_TAIL_SAMPLES: usize = 40;

/// Nearest-rank percentile: the smallest sample with at least `pct` of all samples at or below it.
fn nearest_rank_ms(samples: &[f64], pct: f64) -> f64 {
    assert!(!samples.is_empty(), "nearest rank needs samples");
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (pct * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[derive(Debug, Clone, Copy)]
struct RelativeStopLatency {
    ws_p50: f64,
    ws_p95: f64,
    quic_p50: f64,
    quic_p95: f64,
}

/// Compares matched QUIC and WS Stop latencies. QUIC must be faster at the median and at the
/// nearest-rank p95. With at least [`HOL_MIN_TAIL_SAMPLES`] samples, a sustained tail regression
/// (more than 5% of QUIC Stops slower than the WS p95) fails, while one or two isolated stalls
/// do not.
fn check_relative_stop_latency(ws: &[f64], quic: &[f64]) -> Result<RelativeStopLatency, String> {
    if ws.len() != quic.len() || quic.len() < HOL_MIN_TAIL_SAMPLES {
        return Err(format!(
            "need {HOL_MIN_TAIL_SAMPLES}+ matched samples, got WS {} and QUIC {}",
            ws.len(),
            quic.len()
        ));
    }
    let stats = RelativeStopLatency {
        ws_p50: nearest_rank_ms(ws, 0.50),
        ws_p95: nearest_rank_ms(ws, 0.95),
        quic_p50: nearest_rank_ms(quic, 0.50),
        quic_p95: nearest_rank_ms(quic, 0.95),
    };
    if stats.quic_p50 >= stats.ws_p50 {
        return Err(format!(
            "QUIC Stop p50 {:.2}ms is not below single-stream WS p50 {:.2}ms",
            stats.quic_p50, stats.ws_p50
        ));
    }
    if stats.quic_p95 >= stats.ws_p95 {
        return Err(format!(
            "QUIC Stop p95 {:.2}ms is not below single-stream WS p95 {:.2}ms over {} matched samples",
            stats.quic_p95,
            stats.ws_p95,
            quic.len()
        ));
    }
    Ok(stats)
}

/// Deterministic check of the pooled tail rule, with sample shapes from local runs of the
/// benchmark (WS 41-56 ms, QUIC 3-6.5 ms).
#[test]
fn relative_stop_tail_check_tolerates_isolated_stalls_and_fails_sustained_regressions() {
    let ws: Vec<f64> = (0..40)
        .map(|i| 41.0 + ((i * 7) % 40) as f64 * 0.375)
        .collect();
    let quic: Vec<f64> = (0..40)
        .map(|i| 3.0 + ((i * 11) % 40) as f64 * 0.0875)
        .collect();
    check_relative_stop_latency(&ws, &quic).expect("typical samples pass");

    let with_stalls = |indices: &[usize], ms: f64| {
        let mut samples = quic.clone();
        for &i in indices {
            samples[i] = ms;
        }
        samples
    };
    // The 10-sample max failed on one ~60 ms stall; the pooled p95 tolerates one or two.
    check_relative_stop_latency(&ws, &with_stalls(&[17], 60.0)).expect("one isolated stall");
    check_relative_stop_latency(&ws, &with_stalls(&[5, 30], 80.0)).expect("two isolated stalls");

    // Three of 40 Stops (7.5%) slower than the WS p95 is a sustained tail regression.
    let error = check_relative_stop_latency(&ws, &with_stalls(&[5, 17, 30], 60.0))
        .expect_err("three stalls must fail");
    assert!(error.contains("p95"), "tail failure names p95: {error}");
    // One slow Stop per 8-Stop round (12.5%), each 80 ms, still under the absolute 150 ms bound.
    let error = check_relative_stop_latency(&ws, &with_stalls(&[7, 15, 23, 31, 39], 80.0))
        .expect_err("a stall in every round must fail");
    assert!(error.contains("p95"), "tail failure names p95: {error}");
    // A QUIC that is no faster than WS fails at the median.
    let regressed: Vec<f64> = ws.iter().map(|ms| ms + 1.0).collect();
    let error = check_relative_stop_latency(&ws, &regressed).expect_err("median regression");
    assert!(error.contains("p50"), "median failure names p50: {error}");
    // Too few samples would turn p95 back into the maximum.
    check_relative_stop_latency(&ws[..8], &quic[..8]).expect_err("8 samples are refused");
    check_relative_stop_latency(&ws, &quic[..39]).expect_err("samples must be matched");
}

/// One transport's Stop latencies for one 2 MiB round, indexed by bulk chunk.
#[derive(Debug)]
struct HolRound {
    stop_ms: Vec<f64>,
    live_gaps_ms: Vec<f64>,
    stops_ahead_of_ack: usize,
    total_ms: f64,
}

/// One single-stream WS v3 round: bulk, live tokens and urgent Stops share one TCP stream.
/// Stop `i` is queued once bulk message `i` is half written; its clock starts there, and it can
/// only be sent after the message's final frame.
async fn ws_hol_round(server: &QuicTestServer, bulk_frames: &Arc<[Vec<u8>]>) -> HolRound {
    let expected_bulk = (HOL_BULK_CHUNKS * HOL_BULK_CHUNK_BYTES) as u64;
    let (mut ws_tx, mut ws_rx) = connect_ws_v3(server).await.split();

    let ws_start = Instant::now();
    let mut ws_stop_sent = std::collections::BTreeMap::new();
    let mut ws_stop_latencies = std::collections::BTreeMap::new();
    let mut ws_stop_exit_at = Vec::with_capacity(HOL_BULK_CHUNKS);
    let mut ws_acks = Vec::with_capacity(HOL_BULK_CHUNKS);

    let ws_bulk_frames = bulk_frames.clone();
    let (ws_ack_tx, mut ws_ack_rx) = mpsc::channel::<WireRequestId>(64);
    let (ws_sent_tx, mut ws_sent_rx) = mpsc::channel::<(i64, Instant)>(32);
    let ws_write_task = tokio::spawn(async move {
        let sub = encode_frame(&hol_subscribe("t-hol")).expect("encode sub");
        ws_tx
            .send(Message::Binary(sub.into()))
            .await
            .expect("send sub");

        for (i, frame) in ws_bulk_frames.iter().enumerate() {
            let [head, tail] = ws_bulk_parts(frame);
            let stop_id = HOL_STOP_FIRST_ID + i as i64;
            let stop = encode_frame(&hol_stop(stop_id, "t-hol")).expect("encode stop");
            ws_tx.send(head).await.expect("send WS bulk head");
            ws_sent_tx
                .send((stop_id, Instant::now()))
                .await
                .expect("record Stop start");
            ws_tx.send(tail).await.expect("send WS bulk tail");
            ws_tx
                .send(Message::Binary(stop.into()))
                .await
                .expect("send stop");
        }
        while let Some(ack_id) = ws_ack_rx.recv().await {
            let ack = encode_frame(&ClientFrame::Ack { request_id: ack_id }).expect("ack");
            ws_tx
                .send(Message::Binary(ack.into()))
                .await
                .expect("send live ack");
        }
    });

    let mut ws_live = LiveText::default();
    let mut ws_live_gaps_ms = Vec::new();
    let mut ws_last_live_at: Option<Instant> = None;
    let mut ws_stream_done = false;
    while ws_acks.len() < HOL_BULK_CHUNKS
        || ws_stop_latencies.len() < HOL_BULK_CHUNKS
        || !ws_stream_done
    {
        let message = tokio::time::timeout(HOL_STEP, ws_rx.next())
            .await
            .expect("WS benchmark reply within bound")
            .expect("WS closed early")
            .expect("WS read");
        let Message::Binary(bytes) = message else {
            panic!("expected binary v3 frame, got {message:?}");
        };
        let frame: ServerFrame =
            decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode ws v3");
        match frame {
            ServerFrame::BulkAck {
                request_id,
                received_bytes,
            } => {
                ws_acks.push(ObservedAck {
                    request_id,
                    received_bytes,
                    at: Instant::now(),
                });
            }
            frame @ (ServerFrame::Live { .. } | ServerFrame::Chunk { .. }) => {
                let now = Instant::now();
                if let Some(prev) = ws_last_live_at {
                    ws_live_gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1e3);
                }
                ws_last_live_at = Some(now);
                let request_id = ws_live.apply_server_frame(frame, "t-hol");
                assert_eq!(
                    request_id,
                    WireRequestId::Number(HOL_SUBSCRIBE_ID),
                    "WS live frames must belong to the subscription"
                );
                ws_ack_tx.try_send(request_id).expect("queue WS live ack");
            }
            ServerFrame::Exit {
                request_id: WireRequestId::Number(HOL_SUBSCRIBE_ID),
                exit,
            } => {
                assert!(
                    matches!(exit, RpcExit::Success { .. }),
                    "WS subscription failed: {exit:?}"
                );
                ws_stream_done = true;
            }
            ServerFrame::Exit {
                request_id: WireRequestId::Number(id),
                exit,
            } if id >= HOL_STOP_FIRST_ID => {
                let now = Instant::now();
                assert_stop_succeeded(id, &exit);
                while let Ok((sid, at)) = ws_sent_rx.try_recv() {
                    ws_stop_sent.insert(sid, at);
                }
                let sent_at = ws_stop_sent
                    .remove(&id)
                    .expect("unknown or duplicate WS Stop");
                ws_stop_latencies.insert(id, now.duration_since(sent_at).as_secs_f64() * 1e3);
                ws_stop_exit_at.push((id, now));
            }
            other => panic!("unexpected WS frame: {other:?}"),
        }
    }
    drop(ws_ack_tx);
    tokio::time::timeout(HOL_STEP, ws_write_task)
        .await
        .expect("WS writer finishes")
        .expect("WS writer");
    let total_ms = ws_start.elapsed().as_secs_f64() * 1e3;

    assert_bulk_acks_exact(&ws_acks);
    let ws_bulk_bytes: u64 = ws_acks.iter().map(|ack| ack.received_bytes).sum();
    assert_eq!(ws_bulk_bytes, expected_bulk, "WS bulk bytes must match");
    assert_eq!(ws_live.tokens, HOL_STREAM_TOKENS, "WS live token count");
    assert_eq!(ws_live.text, hol_expected_live_text(), "WS live text");
    let stop_ids: Vec<i64> = ws_stop_latencies.keys().copied().collect();
    let expected_ids: Vec<i64> = (0..HOL_BULK_CHUNKS)
        .map(|i| HOL_STOP_FIRST_ID + i as i64)
        .collect();
    assert_eq!(stop_ids, expected_ids, "every WS Stop must succeed once");

    let stops_ahead_of_ack = ws_stop_exit_at
        .iter()
        .filter(|(id, at)| {
            let chunk = (*id - HOL_STOP_FIRST_ID) as usize;
            *at < ws_acks[chunk].at
        })
        .count();
    HolRound {
        stop_ms: ws_stop_latencies.into_values().collect(),
        live_gaps_ms: ws_live_gaps_ms,
        stops_ahead_of_ack,
        total_ms,
    }
}

/// One 3-stream QUIC round (0: Urgent Stop, 1: Realtime LiveFrame, 2: 2 MiB Bulk). Stop `i` is
/// issued on Stream 0 once bulk chunk `i` is half written on Stream 2; its clock starts there.
async fn quic_hol_round(server: &QuicTestServer, bulk_frames: &Arc<[Vec<u8>]>) -> HolRound {
    let expected_bulk = (HOL_BULK_CHUNKS * HOL_BULK_CHUNK_BYTES) as u64;
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let ThreeStreamClient {
        endpoint: _quic_endpoint,
        conn: quic_conn,
        urgent_send,
        urgent_recv,
        _realtime_send: _quic_realtime_send,
        realtime_recv,
        mut bulk_send,
        bulk_recv,
    } = connect_three_streams(quic_addr, tls, &server.bearer).await;

    let quic_start = Instant::now();
    let (urgent_tx, urgent_writer) = spawn_urgent_writer(urgent_send);
    // Exactly these requests get an Exit: the subscription and one Stop per bulk chunk.
    let mut exits = ExitLog::new(
        spawn_urgent_exit_reader(urgent_recv),
        std::iter::once(HOL_SUBSCRIBE_ID).chain(hol_stop_ids(HOL_BULK_CHUNKS)),
    );
    let (_acked, bulk_reader) = spawn_bulk_ack_reader(bulk_recv, HOL_BULK_CHUNKS);
    let live_reader = spawn_live_reader(realtime_recv, "t-hol-quic", urgent_tx.clone());
    urgent_tx
        .send(hol_subscribe("t-hol-quic"))
        .await
        .expect("queue subscribe");

    let mut quic_stop_sent = Vec::with_capacity(HOL_BULK_CHUNKS);
    for (i, frame) in bulk_frames.iter().enumerate() {
        let (head, tail) = frame.split_at(frame.len() / 2);
        bulk_send
            .write_all(&length_prefix(frame))
            .await
            .expect("write bulk length prefix");
        bulk_send.write_all(head).await.expect("write bulk head");
        let stop_id = HOL_STOP_FIRST_ID + i as i64;
        quic_stop_sent.push((stop_id, Instant::now()));
        urgent_tx
            .send(hol_stop(stop_id, "t-hol-quic"))
            .await
            .expect("queue Stop");
        bulk_send.write_all(tail).await.expect("write bulk tail");
    }

    let mut stop_ms = Vec::with_capacity(HOL_BULK_CHUNKS);
    let mut quic_stop_exit_at = Vec::with_capacity(HOL_BULK_CHUNKS);
    for &(stop_id, sent_at) in &quic_stop_sent {
        let observed = exits.wait(stop_id).await;
        assert_stop_succeeded(stop_id, &observed.exit);
        stop_ms.push(observed.at.duration_since(sent_at).as_secs_f64() * 1e3);
        quic_stop_exit_at.push((stop_id, observed.at));
    }
    let quic_live_run = tokio::time::timeout(HOL_STEP, live_reader)
        .await
        .expect("quic realtime stream timeout")
        .expect("quic realtime join");
    let quic_acks = tokio::time::timeout(HOL_STEP, bulk_reader)
        .await
        .expect("quic bulk transfer timeout")
        .expect("quic bulk join");
    let quic_subscribe_exit = exits.wait(HOL_SUBSCRIBE_ID).await;
    let total_ms = quic_start.elapsed().as_secs_f64() * 1e3;
    // Every required response, including the last BulkAck, is read: only now finish Stream 0.
    exits.barrier(&urgent_tx).await;
    drop(urgent_tx);
    let _urgent_send = tokio::time::timeout(HOL_STEP, urgent_writer)
        .await
        .expect("quic urgent writer timeout")
        .expect("quic urgent writer");

    assert_bulk_acks_exact(&quic_acks);
    let quic_bulk_bytes: u64 = quic_acks.iter().map(|ack| ack.received_bytes).sum();
    assert_eq!(quic_bulk_bytes, expected_bulk, "QUIC bulk bytes must match");
    assert_eq!(
        quic_live_run.live.tokens, HOL_STREAM_TOKENS,
        "QUIC live token count"
    );
    assert_eq!(
        quic_live_run.live.text,
        hol_expected_live_text(),
        "QUIC live text"
    );
    assert!(
        matches!(quic_subscribe_exit.exit, RpcExit::Success { .. }),
        "QUIC live subscription must complete"
    );
    assert_eq!(
        stop_ms.len(),
        HOL_BULK_CHUNKS,
        "all QUIC Stop RPCs must succeed"
    );

    let stops_ahead_of_ack = quic_stop_exit_at
        .iter()
        .filter(|(id, at)| {
            let chunk = (*id - HOL_STOP_FIRST_ID) as usize;
            *at < quic_acks[chunk].at
        })
        .count();

    exits.close_and_drain(&quic_conn).await;
    HolRound {
        stop_ms,
        live_gaps_ms: quic_live_run.gaps_ms,
        stops_ahead_of_ack,
        total_ms,
    }
}

/// Repeatable M2.2 same-clock HoL timing benchmark (`--state-dir <tmp>`) on one isolated
/// `conn-server`. Each round carries the same 2 MiB incompressible bulk flood as 8 x 256 KiB
/// `BulkPayload` frames, the same 40-token live stream, and 8 urgent `Stop`
/// (`orchestration.forceStopThread`) RPCs on each transport. Stop `i` is paired with bulk chunk `i`
/// and issued while that chunk is half written. The latency clock starts at that same point on
/// both transports. WS must finish the message before sending Stop. QUIC can use Stream 0
/// immediately. Latency ends when the client observes the Stop's `Exit`.
///
/// [`HOL_BENCH_ROUNDS`] rounds alternate which transport goes first, giving 40 matched samples
/// per transport. Each round keeps the original absolute bounds; the pooled samples carry the
/// relative median and tail checks.
///
/// Ignored in default `cargo test` runs because shared CI VMs add wall-clock CPU/QUIC loss-recovery
/// jitter that cannot be bounded reliably in merge gates. The HoL-isolation property itself is
/// proven deterministically without timing by
/// `quic_stop_and_live_complete_while_a_bulk_frame_is_held_incomplete`. Run this benchmark
/// explicitly on dedicated hardware with `cargo test --test quic_transport -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "wall-clock latency benchmark; run explicitly on dedicated hardware (-- --ignored --nocapture); HoL isolation is gated deterministically by quic_stop_and_live_complete_while_a_bulk_frame_is_held_incomplete"]
async fn bench_m22_1mib_bulk_hol_blocking_quic_vs_single_stream_ws() {
    let server = start_quic_and_http_server("hol-bench", hol_method_table()).await;
    // Encode every bulk frame before any clock starts, so no sample includes client encoding.
    let bulk_blob = incompressible_bytes(HOL_BULK_CHUNK_BYTES, 42);
    let bulk_frames: Arc<[Vec<u8>]> = (0..HOL_BULK_CHUNKS)
        .map(|i| hol_bulk_frame(i, &bulk_blob))
        .collect();

    println!(
        "\n=== M2.2 Same-Clock 2 MiB Bulk HoL-Blocking Benchmark (isolated --state-dir={}) ===",
        server.state_dir.display()
    );
    let mut ws_pooled = Vec::with_capacity(HOL_BENCH_ROUNDS * HOL_BULK_CHUNKS);
    let mut quic_pooled = Vec::with_capacity(HOL_BENCH_ROUNDS * HOL_BULK_CHUNKS);
    for round in 0..HOL_BENCH_ROUNDS {
        let (ws, quic) = if round % 2 == 0 {
            let ws = ws_hol_round(&server, &bulk_frames).await;
            (ws, quic_hol_round(&server, &bulk_frames).await)
        } else {
            let quic = quic_hol_round(&server, &bulk_frames).await;
            (ws_hol_round(&server, &bulk_frames).await, quic)
        };

        let ws_stop_p50 = percentile_ms(&ws.stop_ms, 0.50);
        let ws_stop_p95 = percentile_ms(&ws.stop_ms, 0.95);
        let quic_stop_p50 = percentile_ms(&quic.stop_ms, 0.50);
        let quic_stop_p95 = percentile_ms(&quic.stop_ms, 0.95);
        let ws_gap_p95 = percentile_ms(&ws.live_gaps_ms, 0.95);
        let quic_gap_p95 = percentile_ms(&quic.live_gaps_ms, 0.95);
        println!(
            "[round {round}] WS v3   Stop p50/max={ws_stop_p50:.2}/{ws_stop_p95:.2}ms | Stops answered before their chunk's BulkAck={}/{HOL_BULK_CHUNKS} | LiveFrame gap p95={ws_gap_p95:.2}ms | total={:.2}ms",
            ws.stops_ahead_of_ack, ws.total_ms,
        );
        println!(
            "[round {round}] QUIC v3 Stop p50/max={quic_stop_p50:.2}/{quic_stop_p95:.2}ms | Stops answered before their chunk's BulkAck={}/{HOL_BULK_CHUNKS} | LiveFrame gap p95={quic_gap_p95:.2}ms | total={:.2}ms",
            quic.stops_ahead_of_ack, quic.total_ms,
        );
        // The original per-run absolute bounds, now applied to every round. With 8 samples the
        // nearest-rank p95 is the slowest Stop of the round.
        assert!(
            quic_stop_p50 < 60.0,
            "round {round}: QUIC Stream 0 Urgent Stop RPC p50 ({quic_stop_p50:.2}ms) must stay bounded under 2 MiB Stream 2 bulk load"
        );
        assert!(
            quic_stop_p95 < 150.0,
            "round {round}: QUIC Stream 0 Urgent Stop RPC p95 ({quic_stop_p95:.2}ms) must stay bounded under 2 MiB Stream 2 bulk load"
        );
        ws_pooled.extend(ws.stop_ms);
        quic_pooled.extend(quic.stop_ms);
    }

    // Relative median and tail over the pooled matched samples (sample `8r + i` is Stop `i` of
    // round `r` on both transports).
    let relative = check_relative_stop_latency(&ws_pooled, &quic_pooled).unwrap_or_else(|error| {
        panic!(
            "{error} under 2 MiB Stream 2 bulk load (WS {ws_pooled:.2?}, QUIC {quic_pooled:.2?})"
        )
    });
    println!(
        "[pooled {} matched Stops] WS p50/p95={:.2}/{:.2}ms | QUIC p50/p95={:.2}/{:.2}ms ({:.1}x faster p50) | lanes=0:Urgent(100),1:Realtime(50),2:Bulk(0)\n",
        quic_pooled.len(),
        relative.ws_p50,
        relative.ws_p95,
        relative.quic_p50,
        relative.quic_p95,
        relative.ws_p50 / relative.quic_p50.max(0.001),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_stream_mixing_large_and_small_chunks_preserves_fifo_before_exit() {
    let mut table = MethodTable::new();
    // Register a Bulk-pinned stream (`terminal.observe`) and an Urgent-pinned stream
    // (`orchestration.subscribeThread`), each emitting alternating >8 KiB and small chunks
    // followed immediately by Exit.
    for tag in ["terminal.observe", "orchestration.subscribeThread"] {
        table.stream(tag, |_ctx, _payload: Value| async move {
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                let big_a = "A".repeat(12 * 1024);
                let big_c = "C".repeat(12 * 1024);
                for (seq, text) in [
                    (0u64, big_a),
                    (1, "small-b".to_owned()),
                    (2, big_c),
                    (3, "small-d".to_owned()),
                ] {
                    let _ = tx.send(Ok(json!({ "seq": seq, "body": text }))).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            Ok(rx)
        });
    }

    let server = start_quic_and_http_server("fifo-single-lane", table).await;
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let mut qc = connect_three_streams(quic_addr, tls, &server.bearer).await;

    // 1. Bulk-pinned stream (`terminal.observe`): every Chunk (large & small) + Exit must arrive
    //    on Stream 2 (`bulk_recv`) in strict FIFO order [0, 1, 2, 3] before Exit.
    let bulk_req_id = WireRequestId::Number(101);
    write_framed(
        &mut qc.bulk_send,
        &ClientFrame::Request(RpcRequest {
            id: bulk_req_id.clone(),
            tag: "terminal.observe".to_owned(),
            payload_json: b"{}".to_vec(),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        }),
    )
    .await;
    let mut bulk_seqs = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), read_framed(&mut qc.bulk_recv))
            .await
            .expect("bulk stream frame timeout")
        {
            ServerFrame::Chunk { request_id, items } if request_id == bulk_req_id => {
                write_framed(
                    &mut qc.urgent_send,
                    &ClientFrame::Ack {
                        request_id: bulk_req_id.clone(),
                    },
                )
                .await;
                for item in items {
                    if let StreamChunkItem::JsonBytes(bytes) = item {
                        let v: Value = serde_json::from_slice(&bytes).expect("json item");
                        bulk_seqs.push(v["seq"].as_u64().expect("seq"));
                    }
                }
            }
            ServerFrame::Exit { request_id, .. } if request_id == bulk_req_id => break,
            other => panic!("unexpected frame on bulk lane: {other:?}"),
        }
    }
    assert_eq!(
        bulk_seqs,
        vec![0, 1, 2, 3],
        "all large & small bulk chunks must arrive in strict FIFO order before Exit"
    );

    // 2. Urgent-pinned stream (`orchestration.subscribeThread`): every Chunk (large & small) +
    //    Exit must arrive on Stream 0 (`urgent_recv`) in strict FIFO order [0, 1, 2, 3] before Exit.
    let urgent_req_id = WireRequestId::Number(102);
    write_framed(
        &mut qc.urgent_send,
        &ClientFrame::Request(RpcRequest {
            id: urgent_req_id.clone(),
            tag: "orchestration.subscribeThread".to_owned(),
            payload_json: b"{}".to_vec(),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        }),
    )
    .await;
    let mut urgent_seqs = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), read_framed(&mut qc.urgent_recv))
            .await
            .expect("urgent stream frame timeout")
        {
            ServerFrame::Chunk { request_id, items } if request_id == urgent_req_id => {
                write_framed(
                    &mut qc.urgent_send,
                    &ClientFrame::Ack {
                        request_id: urgent_req_id.clone(),
                    },
                )
                .await;
                for item in items {
                    if let StreamChunkItem::JsonBytes(bytes) = item {
                        let v: Value = serde_json::from_slice(&bytes).expect("json item");
                        urgent_seqs.push(v["seq"].as_u64().expect("seq"));
                    }
                }
            }
            ServerFrame::Exit { request_id, .. } if request_id == urgent_req_id => break,
            other => panic!("unexpected frame on urgent lane: {other:?}"),
        }
    }
    assert_eq!(
        urgent_seqs,
        vec![0, 1, 2, 3],
        "all large & small urgent chunks must arrive in strict FIFO order before Exit"
    );

    qc.conn.close(0u32.into(), b"done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_fetch_turns_enforces_orchestration_read_scope() {
    let server = start_quic_and_http_server("fetch-turns-scope", MethodTable::new()).await;
    let restricted = server
        .auth
        .issue_session(conn_server::auth::SessionRequest {
            scopes: vec!["filesystem:read".to_owned()],
            label: Some("no-orchestration-read".to_owned()),
            subject: Some("test-restricted".to_owned()),
            ttl_ms: 60_000,
        })
        .expect("issue restricted session");

    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let mut qc = connect_three_streams(quic_addr, tls, &restricted.token).await;

    let req_id = WireRequestId::Number(77);
    write_framed(
        &mut qc.bulk_send,
        &ClientFrame::FetchTurns {
            request_id: req_id.clone(),
            thread_id: "t-secret".to_owned(),
            before_turn_idx: None,
            limit: 20,
        },
    )
    .await;

    let reply = tokio::time::timeout(Duration::from_secs(5), read_framed(&mut qc.bulk_recv))
        .await
        .expect("FetchTurns reply timeout");
    match reply {
        ServerFrame::Exit {
            request_id,
            exit: RpcExit::Failure { cause },
        } => {
            assert_eq!(request_id, req_id);
            let err_json: Value = match cause.first() {
                Some(conn_proto::RpcCause::Fail { error_json }) => {
                    serde_json::from_slice(error_json).expect("valid error json")
                }
                other => panic!("expected RpcCause::Fail, got {other:?}"),
            };
            assert_eq!(err_json["_tag"], "EnvironmentAuthorizationError");
            assert_eq!(err_json["requiredPermission"], "orchestration:read");
        }
        other => panic!("expected authorization Exit::Failure, got {other:?}"),
    }

    qc.conn.close(0u32.into(), b"done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_sync_thread_enforces_orchestration_read_scope() {
    let server = start_quic_and_http_server("sync-thread-scope", MethodTable::new()).await;
    let restricted = server
        .auth
        .issue_session(conn_server::auth::SessionRequest {
            scopes: vec!["filesystem:read".to_owned()],
            label: Some("no-orchestration-read".to_owned()),
            subject: Some("test-restricted".to_owned()),
            ttl_ms: 60_000,
        })
        .expect("issue restricted session");

    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let mut qc = connect_three_streams(quic_addr, tls, &restricted.token).await;

    let req_id = WireRequestId::Number(78);
    write_framed(
        &mut qc.urgent_send,
        &ClientFrame::SyncThread {
            request_id: req_id.clone(),
            thread_id: "t-secret".to_owned(),
            have_turn_idx: None,
        },
    )
    .await;

    // SyncThread exits on StreamLane::Realtime so Exit can never overtake trailing SyncCatchup/Live frames.
    let reply = tokio::time::timeout(Duration::from_secs(5), read_framed(&mut qc.realtime_recv))
        .await
        .expect("SyncThread reply timeout on realtime lane");
    match reply {
        ServerFrame::Exit {
            request_id,
            exit: RpcExit::Failure { cause },
        } => {
            assert_eq!(request_id, req_id);
            let err_json: Value = match cause.first() {
                Some(conn_proto::RpcCause::Fail { error_json }) => {
                    serde_json::from_slice(error_json).expect("valid error json")
                }
                other => panic!("expected RpcCause::Fail, got {other:?}"),
            };
            assert_eq!(err_json["_tag"], "EnvironmentAuthorizationError");
            assert_eq!(err_json["requiredPermission"], "orchestration:read");
        }
        other => panic!("expected authorization Exit::Failure on realtime lane, got {other:?}"),
    }

    qc.conn.close(0u32.into(), b"done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_rejects_oversized_bulk_frame_and_closes_revoked_sessions() {
    let server = start_quic_and_http_server("dos-and-revoke", MethodTable::new()).await;
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);

    // Part A: Claiming a 20 MiB (> 16 MiB MAX_MESSAGE_BYTES) frame on Stream 2 (Bulk) must be
    // rejected immediately at the 4-byte length prefix without allocating 20 MiB.
    {
        let mut qc = connect_three_streams(quic_addr, tls.clone(), &server.bearer).await;
        let oversized_len: u32 = 20 * 1024 * 1024;
        qc.bulk_send
            .write_all(&oversized_len.to_be_bytes())
            .await
            .expect("write oversized bulk length prefix");
        let close_err = tokio::time::timeout(Duration::from_secs(5), qc.conn.closed())
            .await
            .expect("server must close QUIC connection on >16 MiB bulk prefix");
        assert!(
            matches!(
                close_err,
                quinn::ConnectionError::ApplicationClosed(ref app) if app.error_code == 1009u32.into()
            ),
            "expected CLOSE_TOO_LARGE (1009), got {close_err:?}"
        );
    }

    // Part B: Revoking an active session must promptly close the QUIC connection with CLOSE_POLICY (1008).
    {
        let qc = connect_three_streams(quic_addr, tls, &server.bearer).await;
        let revoked = server
            .auth
            .revoke_session(None, &server.session_id)
            .expect("revoke io")
            .expect("revoke ok");
        assert!(revoked, "session must be revoked");
        let close_err = tokio::time::timeout(Duration::from_secs(5), qc.conn.closed())
            .await
            .expect("server must close QUIC connection promptly on revocation");
        assert!(
            matches!(
                close_err,
                quinn::ConnectionError::ApplicationClosed(ref app) if app.error_code == 1008u32.into()
            ),
            "expected CLOSE_POLICY (1008), got {close_err:?}"
        );
    }
}

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// A listener with `settings` over an HTTP address of 192.0.2.1 (TEST-NET-1), which no machine
/// here can bind: only `settings.host` can make it start.
fn listen(
    dir: &std::path::Path,
    settings: QuicSettings,
    auth: &Arc<AuthStore>,
    shutdown: Option<Shutdown>,
) -> std::io::Result<QuicListener> {
    let http_addr = SocketAddr::from(([192, 0, 2, 1], 0));
    let binding = QuicBinding::bind(dir, http_addr, settings)?;
    Ok(QuicListener::start_with_turn_hub(
        binding,
        Arc::new(MethodTable::new()),
        auth.clone(),
        None,
        None,
        "env-listen".to_owned(),
        shutdown,
    ))
}

/// A wanted port that is in use is an error, never another port. Port 0 still takes a free one,
/// on the QUIC host and not the HTTP one.
#[tokio::test]
async fn quic_binds_the_wanted_address_or_fails() {
    let dir = temp_state_dir("bind");
    let taken = UdpSocket::bind((LOOPBACK, 0)).expect("occupied port");
    let error = QuicListener::start(
        &dir,
        taken.local_addr().expect("address"),
        Arc::new(MethodTable::new()),
        AuthStore::in_memory(),
        None,
        "env-bind".to_owned(),
    )
    .expect_err("the port is in use");
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse, "{error}");

    let auth = AuthStore::in_memory();
    listen(&dir, QuicSettings::default(), &auth, None).expect_err("HTTP address cannot be bound");
    let settings = QuicSettings {
        host: Some(LOOPBACK),
        ..Default::default()
    };
    let listener = listen(&dir, settings, &auth, None).expect("QUIC host");
    assert_eq!(listener.local_addr().ip(), LOOPBACK);
    assert_ne!(listener.local_addr().port(), 0);
    assert_eq!(listener.endpoint_info().port, listener.local_addr().port());
    listener.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quic_refuses_handshakes_from_any_other_peer() {
    let dir = temp_state_dir("peer");
    let auth = AuthStore::in_memory();
    let bearer = cli_session(&auth).token;
    for (allowed, enters) in [("192.0.2.9", false), ("127.0.0.1", true)] {
        let settings = QuicSettings {
            host: Some(LOOPBACK),
            allow_peer: Some(allowed.parse().expect("ip")),
            ..Default::default()
        };
        let listener = listen(&dir, settings, &auth, None).expect("listener");
        let tls = build_client_tls(&listener.endpoint_info().cert_sha256);
        if enters {
            connect_three_streams(listener.local_addr(), tls, &bearer).await;
        } else {
            let error = build_client_endpoint(tls)
                .connect(listener.local_addr(), "localhost")
                .expect("connect")
                .await
                .expect_err("another peer is refused");
            assert!(
                matches!(
                    error,
                    quinn::ConnectionError::ConnectionClosed(ref close)
                        if close.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
                ),
                "{error:?}"
            );
            assert_eq!(listener.last_peer_addr(), None);
        }
        listener.stop().await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A restart reaches a connected client as `1012 service restart`: from its session when the
/// server's shutdown triggers, and from the listener's stop for a connection still open then.
#[tokio::test]
async fn quic_restart_closes_connections_with_service_restart() {
    let dir = temp_state_dir("restart");
    let auth = AuthStore::in_memory();
    let bearer = cli_session(&auth).token;
    let settings = QuicSettings {
        host: Some(LOOPBACK),
        ..Default::default()
    };
    let assert_restart = async |conn: &quinn::Connection, from: &str| {
        let close = tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .expect("a prompt close");
        let quinn::ConnectionError::ApplicationClosed(close) = close else {
            panic!("{from}: {close:?}");
        };
        assert_eq!(close.error_code, u32::from(CLOSE_SERVICE_RESTART).into());
        assert_eq!(close.reason, CLOSE_SERVICE_RESTART_REASON.as_bytes());
    };

    let shutdown = Shutdown::new();
    let listener = listen(&dir, settings, &auth, Some(shutdown.clone())).expect("listener");
    let tls = build_client_tls(&listener.endpoint_info().cert_sha256);
    let client = connect_three_streams(listener.local_addr(), tls.clone(), &bearer).await;
    shutdown.trigger();
    assert_restart(&client.conn, "session").await;
    tokio::time::timeout(Duration::from_secs(5), shutdown.wait_drained())
        .await
        .expect("the session ends");
    listener.stop().await;

    let listener = listen(&dir, settings, &auth, None).expect("listener");
    let client = connect_three_streams(listener.local_addr(), tls, &bearer).await;
    listener.stop().await;
    assert_restart(&client.conn, "listener").await;
    let _ = std::fs::remove_dir_all(&dir);
}
