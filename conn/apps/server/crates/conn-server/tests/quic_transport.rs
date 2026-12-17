//! M2.2 integration tests and repeatable same-clock `--state-dir <tmp>` benchmarks for
//! `conn-server`'s optional `quinn` QUIC transport:
//! 1. Concurrent 1 MiB bulk transfer on Stream 2 + LiveFrame token stream on Stream 1 +
//!    urgent `Stop` RPC on Stream 0 (proving zero HoL blocking vs single-stream WS v3).
//! 2. Pure-Rust `rcgen` cert persistence + SHA-256 cert pinning rejection + bearer auth check.
//! 3. Sleep/wake TLS 1.3 session-ticket reconnect + live UDP `rebind` connection migration.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use conn_proto::{
    ClientFrame, LENGTH_PREFIX_BYTES, MAX_WIRE_FRAME_BYTES, PROTOCOL_VERSION_V3, QUIC_ALPN,
    QuicEndpointInfo, RpcExit, RpcRequest, ServerFrame, StreamChunkItem, StreamLane, WireRequestId,
    decode_frame_with_limit, encode_frame, parse_length_prefix,
};
use conn_server::{
    AppState,
    auth::{AuthStore, ClientInfo},
    environment::Environment,
    methods::Deps,
    quic::QuicListener,
    router,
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
    sync::{mpsc, oneshot},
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

/// Deterministic high-entropy payload so LZ4 does not collapse the 1 MiB bulk flood.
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
            q.stop();
        }
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

/// A CLI session (subject `cli-session`) with the standard scopes. It may enter incoming routes,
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

    listener.stop();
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
    q1.stop();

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

    q2.stop();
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

    // Verify /.well-known/t3/environment advertises quic discovery metadata.
    let mut raw_http = tokio::net::TcpStream::connect(server.http_addr)
        .await
        .expect("connect http");
    tokio::io::AsyncWriteExt::write_all(
        &mut raw_http,
        format!(
            "GET /.well-known/t3/environment HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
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

/// Repeatable M2.2 same-clock HoL-blocking benchmark (`--state-dir <tmp>`):
/// Runs a concurrent 1 MiB incompressible bulk transfer on Stream 2 alongside a live token stream
/// on Stream 1 and urgent `Stop` (`orchestration.forceStopThread`) RPCs on Stream 0, comparing
/// 3-stream QUIC against single-stream WS v3 on the same isolated `conn-server`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bench_m22_1mib_bulk_hol_blocking_quic_vs_single_stream_ws() {
    const BULK_CHUNKS: usize = 8;
    const BULK_CHUNK_BYTES: usize = 256 * 1024; // 8 * 256 KiB = 2 MiB total bulk flood (> 1 MiB)
    const STREAM_TOKENS: usize = 40;
    const URGENT_STOPS: usize = 10;

    let mut table = MethodTable::new();
    table.unary("orchestration.forceStopThread", |_, _: Value| async {
        Ok(json!({"stopped": true}))
    });
    table.stream("orchestration.subscribeThread", |_, _: Value| async move {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            for i in 0..STREAM_TOKENS {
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

    let server = start_quic_and_http_server("hol-bench", table).await;
    let bulk_blob = Arc::new(incompressible_bytes(BULK_CHUNK_BYTES, 42));

    // -------------------------------------------------------------------------
    // Baseline: Single-stream WS v3 (bulk + live tokens + urgent Stop share 1 TCP stream)
    // -------------------------------------------------------------------------
    let ws_url = format!("ws://{}/ws?orchestrationProtocol=3", server.http_addr);
    let mut req = ws_url.into_client_request().expect("ws url");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", server.bearer)).expect("auth header"),
    );
    let (ws, _) = connect_async(req).await.expect("connect ws v3");
    let (mut ws_tx, mut ws_rx) = ws.split();

    // Queue 8 x 256 KiB = 2 MiB bulk payloads into the single TCP/WS pipe, immediately followed
    // by subscribeThread + urgent Stop RPCs so they experience real single-stream HoL queueing.
    let ws_start = Instant::now();
    let mut ws_stop_sent = Vec::with_capacity(URGENT_STOPS);
    let mut ws_stop_latencies_ms = Vec::with_capacity(URGENT_STOPS);

    let ws_sender_blob = bulk_blob.clone();
    let (ws_ack_tx, mut ws_ack_rx) = mpsc::channel::<WireRequestId>(64);
    let (ws_sent_tx, mut ws_sent_rx) = mpsc::channel::<(i64, Instant)>(32);
    let ws_write_task = tokio::spawn(async move {
        // Interleave bulk chunks with urgent Stop RPCs & subscribeThread on the single stream.
        let sub = encode_frame(&ClientFrame::Request(RpcRequest {
            id: WireRequestId::Number(1000),
            tag: "orchestration.subscribeThread".to_owned(),
            payload_json: br#"{"threadId":"t-hol","acceptLivePreviews":true}"#.to_vec(),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        }))
        .expect("encode sub");
        ws_tx
            .send(Message::Binary(sub.into()))
            .await
            .expect("send sub");

        for i in 0..BULK_CHUNKS {
            let bulk = encode_frame(&ClientFrame::BulkPayload {
                request_id: WireRequestId::Number(2000 + i as i64),
                data: (*ws_sender_blob).clone(),
            })
            .expect("encode bulk");
            ws_tx
                .send(Message::Binary(bulk.into()))
                .await
                .expect("send bulk");
            if i < URGENT_STOPS {
                let stop_id = 3000 + i as i64;
                let sent_at = Instant::now();
                let _ = ws_sent_tx.send((stop_id, sent_at)).await;
                let stop = encode_frame(&ClientFrame::Request(RpcRequest {
                    id: WireRequestId::Number(stop_id),
                    tag: "orchestration.forceStopThread".to_owned(),
                    payload_json: br#"{"threadId":"t-hol"}"#.to_vec(),
                    headers: Vec::new(),
                    is_notification: false,
                    discard: false,
                }))
                .expect("encode stop");
                ws_tx
                    .send(Message::Binary(stop.into()))
                    .await
                    .expect("send stop");
            }
        }
        for i in BULK_CHUNKS..URGENT_STOPS {
            let stop_id = 3000 + i as i64;
            let sent_at = Instant::now();
            let _ = ws_sent_tx.send((stop_id, sent_at)).await;
            let stop = encode_frame(&ClientFrame::Request(RpcRequest {
                id: WireRequestId::Number(stop_id),
                tag: "orchestration.forceStopThread".to_owned(),
                payload_json: br#"{"threadId":"t-hol"}"#.to_vec(),
                headers: Vec::new(),
                is_notification: false,
                discard: false,
            }))
            .expect("encode stop");
            ws_tx
                .send(Message::Binary(stop.into()))
                .await
                .expect("send stop");
        }
        while let Some(ack_id) = ws_ack_rx.recv().await {
            let ack = encode_frame(&ClientFrame::Ack { request_id: ack_id }).expect("ack");
            if ws_tx.send(Message::Binary(ack.into())).await.is_err() {
                break;
            }
        }
    });

    let mut ws_bulk_bytes: u64 = 0;
    let mut ws_live_count: usize = 0;
    let mut ws_live_gaps_ms = Vec::new();
    let mut ws_last_live_at: Option<Instant> = None;
    let mut ws_stream_done = false;
    while ws_bulk_bytes < (BULK_CHUNKS * BULK_CHUNK_BYTES) as u64
        || ws_stop_latencies_ms.len() < URGENT_STOPS
        || !ws_stream_done
    {
        while let Ok(pair) = ws_sent_rx.try_recv() {
            ws_stop_sent.push(pair);
        }
        let Some(Ok(Message::Binary(bytes))) = ws_rx.next().await else {
            break;
        };
        let frame: ServerFrame =
            decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode ws v3");
        match frame {
            ServerFrame::BulkAck { received_bytes, .. } => ws_bulk_bytes += received_bytes,
            ServerFrame::Live { request_id, .. } => {
                let now = Instant::now();
                if let Some(prev) = ws_last_live_at {
                    ws_live_gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1e3);
                }
                ws_last_live_at = Some(now);
                ws_live_count += 1;
                let _ = ws_ack_tx.try_send(request_id);
            }
            ServerFrame::Chunk { request_id, items } => {
                let now = Instant::now();
                if let Some(prev) = ws_last_live_at {
                    ws_live_gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1e3);
                }
                ws_last_live_at = Some(now);
                ws_live_count += items
                    .iter()
                    .filter(|it| matches!(it, StreamChunkItem::Live(_)))
                    .count();
                let _ = ws_ack_tx.try_send(request_id);
            }
            ServerFrame::Exit {
                request_id: WireRequestId::Number(1000),
                ..
            } => ws_stream_done = true,
            ServerFrame::Exit {
                request_id: WireRequestId::Number(id),
                ..
            } if id >= 3000 => {
                while let Ok(pair) = ws_sent_rx.try_recv() {
                    ws_stop_sent.push(pair);
                }
                if let Some((_, sent_at)) = ws_stop_sent.iter().find(|(sid, _)| *sid == id) {
                    ws_stop_latencies_ms.push(sent_at.elapsed().as_secs_f64() * 1e3);
                }
            }
            _ => {}
        }
    }
    drop(ws_ack_tx);
    let _ = ws_write_task.await;
    let ws_total_ms = ws_start.elapsed().as_secs_f64() * 1e3;

    // -------------------------------------------------------------------------
    // M2.2 QUIC: 3 prioritized streams (0: Urgent Stop, 1: Realtime LiveFrame, 2: 2 MiB Bulk)
    // -------------------------------------------------------------------------
    let quic_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), server.quic_info.port);
    let tls = build_client_tls(&server.quic_info.cert_sha256);
    let mut qc = connect_three_streams(quic_addr, tls, &server.bearer).await;
    // Allow server lane acceptor a brief beat to bind Realtime & Bulk lanes before flooding.
    tokio::time::sleep(Duration::from_millis(10)).await;

    let quic_start = Instant::now();
    // 1. Start Stream 1 LiveFrame subscription on Stream 0 (Urgent) and spawn Realtime reader.
    write_framed(
        &mut qc.urgent_send,
        &ClientFrame::Request(RpcRequest {
            id: WireRequestId::Number(1000),
            tag: "orchestration.subscribeThread".to_owned(),
            payload_json: br#"{"threadId":"t-hol-quic","acceptLivePreviews":true}"#.to_vec(),
            headers: Vec::new(),
            is_notification: false,
            discard: false,
        }),
    )
    .await;

    // 2. Flood Stream 2 (Bulk, priority=0) concurrently with 8 x 256 KiB = 2 MiB incompressible data.
    let mut bulk_send = qc.bulk_send;
    let mut bulk_recv = qc.bulk_recv;
    let quic_blob = bulk_blob.clone();
    let bulk_task = tokio::spawn(async move {
        let send_task = tokio::spawn(async move {
            for i in 0..BULK_CHUNKS {
                write_framed(
                    &mut bulk_send,
                    &ClientFrame::BulkPayload {
                        request_id: WireRequestId::Number(2000 + i as i64),
                        data: (*quic_blob).clone(),
                    },
                )
                .await;
            }
            bulk_send
        });
        let mut acked_bytes: u64 = 0;
        while acked_bytes < (BULK_CHUNKS * BULK_CHUNK_BYTES) as u64 {
            match read_framed(&mut bulk_recv).await {
                ServerFrame::BulkAck { received_bytes, .. } => acked_bytes += received_bytes,
                other => panic!("unexpected frame on Bulk stream: {other:?}"),
            }
        }
        let _bulk_send = send_task.await.expect("bulk send task");
        acked_bytes
    });

    // 3. Read Stream 1 (Realtime, priority=50) concurrently while Bulk floods Stream 2.
    let mut realtime_recv = qc.realtime_recv;
    let (quic_ack_tx, mut quic_ack_rx) = mpsc::channel::<WireRequestId>(64);
    let realtime_task = tokio::spawn(async move {
        let mut live_count = 0usize;
        let mut gaps_ms = Vec::new();
        let mut last_at: Option<Instant> = None;
        while live_count < STREAM_TOKENS {
            let frame = read_framed(&mut realtime_recv).await;
            let now = Instant::now();
            if let Some(prev) = last_at {
                gaps_ms.push(now.duration_since(prev).as_secs_f64() * 1e3);
            }
            last_at = Some(now);
            match frame {
                ServerFrame::Live { request_id, .. } => {
                    live_count += 1;
                    let _ = quic_ack_tx.try_send(request_id);
                }
                ServerFrame::Chunk { request_id, items } => {
                    live_count += items
                        .iter()
                        .filter(|it| matches!(it, StreamChunkItem::Live(_)))
                        .count();
                    let _ = quic_ack_tx.try_send(request_id);
                }
                _ => {}
            }
        }
        (live_count, gaps_ms)
    });

    // 4. Issue urgent `Stop` RPCs on Stream 0 (Urgent, priority=100) while Stream 2 is flooding!
    let mut quic_stop_latencies_ms = Vec::with_capacity(URGENT_STOPS);
    let mut urgent_send = qc.urgent_send;
    let mut urgent_recv = qc.urgent_recv;
    let mut quic_stream_done = false;
    for i in 0..URGENT_STOPS {
        // Drain any Realtime acks onto Stream 0 without blocking Stop.
        while let Ok(ack_id) = quic_ack_rx.try_recv() {
            write_framed(&mut urgent_send, &ClientFrame::Ack { request_id: ack_id }).await;
        }
        let stop_id = 3000 + i as i64;
        let sent_at = Instant::now();
        write_framed(
            &mut urgent_send,
            &ClientFrame::Request(RpcRequest {
                id: WireRequestId::Number(stop_id),
                tag: "orchestration.forceStopThread".to_owned(),
                payload_json: br#"{"threadId":"t-hol-quic"}"#.to_vec(),
                headers: Vec::new(),
                is_notification: false,
                discard: false,
            }),
        )
        .await;
        loop {
            match read_framed(&mut urgent_recv).await {
                ServerFrame::Exit {
                    request_id: WireRequestId::Number(id),
                    exit: RpcExit::Success { .. },
                } if id == stop_id => {
                    quic_stop_latencies_ms.push(sent_at.elapsed().as_secs_f64() * 1e3);
                    break;
                }
                ServerFrame::Exit {
                    request_id: WireRequestId::Number(1000),
                    ..
                } => {
                    quic_stream_done = true;
                }
                _ => {}
            }
        }
    }
    // Keep draining Realtime acks until all 40 live frames arrive.
    let ack_drain = tokio::spawn(async move {
        while let Some(ack_id) = quic_ack_rx.recv().await {
            write_framed(&mut urgent_send, &ClientFrame::Ack { request_id: ack_id }).await;
        }
    });

    let (quic_live_count, quic_live_gaps_ms) =
        tokio::time::timeout(Duration::from_secs(10), realtime_task)
            .await
            .expect("quic realtime stream timeout")
            .expect("quic realtime join");
    let quic_bulk_bytes = tokio::time::timeout(Duration::from_secs(10), bulk_task)
        .await
        .expect("quic bulk transfer timeout")
        .expect("quic bulk join");
    let _ = quic_stream_done;
    ack_drain.abort();
    let quic_total_ms = quic_start.elapsed().as_secs_f64() * 1e3;

    // Assertions: byte-exact bulk completion, all tokens received, urgent Stop RPCs stayed low-latency!
    let expected_bulk = (BULK_CHUNKS * BULK_CHUNK_BYTES) as u64;
    assert_eq!(ws_bulk_bytes, expected_bulk, "WS bulk bytes must match");
    assert_eq!(quic_bulk_bytes, expected_bulk, "QUIC bulk bytes must match");
    assert_eq!(
        ws_live_count, STREAM_TOKENS,
        "WS live token count must match"
    );
    assert_eq!(
        quic_live_count, STREAM_TOKENS,
        "QUIC live token count must match"
    );
    assert_eq!(
        quic_stop_latencies_ms.len(),
        URGENT_STOPS,
        "all QUIC Stop RPCs must succeed"
    );

    let ws_stop_p50 = percentile_ms(&ws_stop_latencies_ms, 0.50);
    let ws_stop_p95 = percentile_ms(&ws_stop_latencies_ms, 0.95);
    let quic_stop_p50 = percentile_ms(&quic_stop_latencies_ms, 0.50);
    let quic_stop_p95 = percentile_ms(&quic_stop_latencies_ms, 0.95);
    let ws_gap_p95 = percentile_ms(&ws_live_gaps_ms, 0.95);
    let quic_gap_p95 = percentile_ms(&quic_live_gaps_ms, 0.95);

    println!(
        "\n=== M2.2 Same-Clock 2 MiB Bulk HoL-Blocking Benchmark (isolated --state-dir={}) ===",
        server.state_dir.display()
    );
    println!(
        "[Single-Stream WS v3] bulk={} B | Stop RPC p50/p95={ws_stop_p50:.2}/{ws_stop_p95:.2}ms | LiveFrame gap p95={ws_gap_p95:.2}ms | total={ws_total_ms:.2}ms",
        ws_bulk_bytes,
    );
    println!(
        "[3-Stream QUIC v3]    bulk={} B | Stop RPC p50/p95={quic_stop_p50:.2}/{quic_stop_p95:.2}ms ({:.1}x faster p50) | LiveFrame gap p95={quic_gap_p95:.2}ms | total={quic_total_ms:.2}ms | lanes=0:Urgent(100),1:Realtime(50),2:Bulk(0)\n",
        quic_bulk_bytes,
        ws_stop_p50 / quic_stop_p50.max(0.001),
    );

    assert!(
        quic_stop_p50 < ws_stop_p50 && quic_stop_p95 < ws_stop_p95,
        "QUIC Stream 0 Urgent Stop RPC (p50={quic_stop_p50:.2}ms, p95={quic_stop_p95:.2}ms) must beat single-stream WS (p50={ws_stop_p50:.2}ms, p95={ws_stop_p95:.2}ms) under 2 MiB Stream 2 bulk load"
    );
    // Keep a strict median bound (unaffected by single-sample VM jitter) and a wider p95 bound
    // (at 10 samples p95 is the max, where shared 4-vCPU CI VMs hit ~75-80ms bursts), while the
    // strict relative HoL assertion above enforces QUIC < WS at both p50 and p95.
    assert!(
        quic_stop_p50 < 60.0,
        "QUIC Stream 0 Urgent Stop RPC p50 ({quic_stop_p50:.2}ms) must stay bounded under 2 MiB Stream 2 bulk load"
    );
    assert!(
        quic_stop_p95 < 150.0,
        "QUIC Stream 0 Urgent Stop RPC p95 ({quic_stop_p95:.2}ms) must stay bounded under 2 MiB Stream 2 bulk load"
    );

    qc.conn.close(0u32.into(), b"done");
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
