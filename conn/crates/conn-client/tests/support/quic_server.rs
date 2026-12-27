//! A scripted QUIC Conn Server behind a port forward.
//!
//! The client's URL names one loopback port. Its TCP side answers discovery, its UDP side forwards
//! to the QUIC server, which is bound to (and advertises) another port, as in a VM or container
//! with a published port. Any other TCP connection is a WebSocket attempt: counted and refused.
//! The descriptor offers no binary WebSocket, so the client gives QUIC its whole timeout instead of
//! racing it, and the tests do not depend on how fast the machine is.
#![expect(
    clippy::expect_used,
    reason = "test setup panics when the local sockets can't be set up"
)]

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use conn_proto::{
    ClientFrame, LENGTH_PREFIX_BYTES, MAX_WIRE_FRAME_BYTES, PROTOCOL_VERSION_V3, QUIC_ALPN,
    QuicEndpointInfo, RpcExit, ServerFrame, decode_frame_with_limit, encode_frame,
    parse_length_prefix,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// What the server does with one authenticated session.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Session {
    /// Answers every request and ping.
    Serve,
    /// Closes the connection with this code and reason when the first request arrives.
    CloseOnRequest(u32, &'static str),
}

#[derive(Default)]
struct Seen {
    script: Mutex<VecDeque<Session>>,
    sessions: AtomicUsize,
    websockets: AtomicUsize,
    datagrams: AtomicUsize,
    largest_datagram: AtomicUsize,
}

pub(crate) struct QuicServer {
    pub(crate) url: url::Url,
    /// What the descriptor says about QUIC.
    pub(crate) quic: QuicEndpointInfo,
    seen: Arc<Seen>,
}

impl QuicServer {
    /// Plays `script`, one entry per session, then serves. The descriptor pins the server's
    /// certificate, or `pin` in its place.
    pub(crate) async fn start(
        script: impl IntoIterator<Item = Session>,
        pin: Option<String>,
    ) -> Self {
        let seen = Arc::new(Seen {
            script: Mutex::new(script.into_iter().collect()),
            ..Seen::default()
        });
        let (endpoint, cert_sha256) = quic_endpoint();
        let bound = endpoint.local_addr().expect("quic addr");
        let (tcp, udp) = published_port().await;
        let published = tcp.local_addr().expect("tcp addr");
        assert_ne!(published.port(), bound.port(), "the port is translated");

        let quic = QuicEndpointInfo {
            port: bound.port(),
            cert_sha256: pin.unwrap_or(cert_sha256),
            alpn: "conn-v3".to_owned(),
        };
        let descriptor = json!({
            "environmentId": "env-forwarded",
            "binaryProtocolVersion": 2,
            "quic": quic,
        })
        .to_string();
        tokio::spawn(serve_tcp(tcp, descriptor, Arc::clone(&seen)));
        tokio::spawn(forward_udp(udp, bound, Arc::clone(&seen)));
        let serving = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(serve_quic(incoming, Arc::clone(&serving)));
            }
        });
        Self {
            url: url::Url::parse(&format!("http://{published}")).expect("url"),
            quic,
            seen,
        }
    }

    /// Sessions that sent their bearer.
    pub(crate) fn sessions(&self) -> usize {
        self.seen.sessions.load(Ordering::SeqCst)
    }

    /// WebSocket connections the client tried.
    pub(crate) fn websockets(&self) -> usize {
        self.seen.websockets.load(Ordering::SeqCst)
    }

    /// UDP datagrams the client sent to the published port.
    pub(crate) fn datagrams(&self) -> usize {
        self.seen.datagrams.load(Ordering::SeqCst)
    }

    /// The largest of those datagrams, in bytes.
    pub(crate) fn largest_datagram(&self) -> usize {
        self.seen.largest_datagram.load(Ordering::SeqCst)
    }
}

/// A QUIC endpoint on a free port with a fresh certificate, and that certificate's SHA-256.
fn quic_endpoint() -> (quinn::Endpoint, String) {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("certificate");
    let cert = certified.cert.der().clone();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let sha256 = ring::digest::digest(&ring::digest::SHA256, &cert)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls 1.3")
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .expect("tls config");
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).expect("quic tls");
    let config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let endpoint =
        quinn::Endpoint::server(config, SocketAddr::from((LOOPBACK, 0))).expect("quic bind");
    (endpoint, sha256)
}

/// One loopback port, bound for both TCP and UDP.
async fn published_port() -> (TcpListener, UdpSocket) {
    for _ in 0..32 {
        let tcp = TcpListener::bind((LOOPBACK, 0)).await.expect("tcp bind");
        let addr = tcp.local_addr().expect("tcp addr");
        if let Ok(udp) = UdpSocket::bind(addr).await {
            return (tcp, udp);
        }
    }
    panic!("no loopback port is free for both TCP and UDP");
}

async fn serve_tcp(listener: TcpListener, descriptor: String, seen: Arc<Seen>) {
    while let Ok((mut tcp, _)) = listener.accept().await {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            match tcp.read_u8().await {
                Ok(byte) => request.push(byte),
                Err(_) => break,
            }
        }
        let reply = if request.starts_with(b"GET /.well-known/conn/environment") {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{descriptor}",
                descriptor.len()
            )
        } else {
            seen.websockets.fetch_add(1, Ordering::SeqCst);
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        };
        let _ = tcp.write_all(reply.as_bytes()).await;
    }
}

/// Forwards each client address to `server` through its own socket, and the answers back.
async fn forward_udp(published: UdpSocket, server: SocketAddr, seen: Arc<Seen>) {
    let published = Arc::new(published);
    let mut upstreams: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buf = vec![0u8; 65_535];
    while let Ok((len, client)) = published.recv_from(&mut buf).await {
        seen.datagrams.fetch_add(1, Ordering::SeqCst);
        seen.largest_datagram.fetch_max(len, Ordering::SeqCst);
        let upstream = match upstreams.entry(client) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let upstream = UdpSocket::bind((LOOPBACK, 0)).await.expect("udp bind");
                upstream.connect(server).await.expect("udp connect");
                let upstream = Arc::new(upstream);
                let (answers, published) = (Arc::clone(&upstream), Arc::clone(&published));
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65_535];
                    while let Ok(len) = answers.recv(&mut buf).await {
                        let _ = published.send_to(&buf[..len], client).await;
                    }
                });
                new.insert(upstream)
            }
        };
        let _ = upstream.send(&buf[..len]).await;
    }
}

async fn serve_quic(incoming: quinn::Incoming, seen: Arc<Seen>) -> Option<()> {
    let conn = incoming.await.ok()?;
    let (mut send, mut recv) = conn.accept_bi().await.ok()?;
    recv.read_exact(&mut [0u8; 1]).await.ok()?;
    let ClientFrame::Auth { .. } = read_frame(&mut recv).await? else {
        return None;
    };
    seen.sessions.fetch_add(1, Ordering::SeqCst);
    let session = seen
        .script
        .lock()
        .expect("script")
        .pop_front()
        .unwrap_or(Session::Serve);
    let auth_ok = ServerFrame::AuthOk {
        protocol_version: PROTOCOL_VERSION_V3,
        environment_id: "env-forwarded".to_owned(),
    };
    write_frame(&mut send, &auth_ok).await?;
    loop {
        match read_frame(&mut recv).await? {
            ClientFrame::Ping { nonce } => {
                write_frame(&mut send, &ServerFrame::Pong { nonce }).await?;
            }
            ClientFrame::Request(request) => match session {
                Session::Serve => {
                    let reply = ServerFrame::Exit {
                        request_id: request.id,
                        exit: RpcExit::success(br#"{"transport":"quic"}"#.to_vec()),
                    };
                    write_frame(&mut send, &reply).await?;
                }
                Session::CloseOnRequest(code, reason) => {
                    conn.close(code.into(), reason.as_bytes());
                    return None;
                }
            },
            _ => {}
        }
    }
}

async fn read_frame(recv: &mut quinn::RecvStream) -> Option<ClientFrame> {
    let mut prefix = [0u8; LENGTH_PREFIX_BYTES];
    recv.read_exact(&mut prefix).await.ok()?;
    let mut payload = vec![0u8; parse_length_prefix(prefix, MAX_WIRE_FRAME_BYTES).ok()?];
    recv.read_exact(&mut payload).await.ok()?;
    decode_frame_with_limit(&payload, MAX_WIRE_FRAME_BYTES).ok()
}

async fn write_frame(send: &mut quinn::SendStream, frame: &ServerFrame) -> Option<()> {
    let payload = encode_frame(frame).ok()?;
    let len = u32::try_from(payload.len()).ok()?;
    send.write_all(&len.to_be_bytes()).await.ok()?;
    send.write_all(&payload).await.ok()
}
