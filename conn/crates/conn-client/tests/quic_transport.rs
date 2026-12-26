//! M2.2 integration tests for `conn-client` QUIC discovery, automatic fallback to binary WS v3,
//! and full 3-layer fallback (`QUIC -> Binary WS v3 -> JSON WS v2`), and for QUIC sessions through
//! a forwarded port.

#[path = "support/quic_server.rs"]
mod quic_server;

use std::time::Duration;

use conn_client::{
    AUTH_REJECTED_MESSAGE, ClientEvent, Connection, ConnectionStatus, Credential,
    ProtocolPreference, ServerConfig, StartOptions, TransportKind,
};
use conn_proto::{
    ClientFrame, MAX_WIRE_FRAME_BYTES, RpcExit, ServerFrame, decode_frame_with_limit, encode_frame,
};
use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt, StreamExt};
use quic_server::{QuicServer, Session};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request as HttpRequest, Response as HttpResponse},
    http::StatusCode,
};
use url::Url;

async fn next_connected(events: &mut tokio::sync::mpsc::Receiver<ClientEvent>) {
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("timed out waiting for Connected status"),
            ev = events.recv() => {
                if matches!(ev, Some(ClientEvent::Status(ConnectionStatus::Connected))) {
                    return;
                }
            }
        }
    }
}

/// Minimal HTTP/WS test server that answers `GET /.well-known/conn/environment` with a matching
/// closed UDP port (forcing UDP/QUIC handshake failure on the same port) and then accepts
/// `/ws?orchestrationProtocol=3` (or rejects v3 with 426 and accepts v2).
async fn start_fallback_server(support_v3: bool) -> Result<Url, Box<dyn std::error::Error>> {
    // Pick a loopback TCP port whose matching UDP port is unoccupied, so QUIC is genuinely
    // attempted and fails as a transport error.
    let (listener, addr, closed_port) = loop {
        let candidate = TcpListener::bind("127.0.0.1:0").await?;
        let addr = candidate.local_addr()?;
        if let Ok(udp) = std::net::UdpSocket::bind(("127.0.0.1", addr.port())) {
            drop(udp);
            break (candidate, addr, addr.port());
        }
    };

    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                // Peek the request line to tell HTTP discovery apart from WebSocket upgrades.
                let mut peek = [0u8; 256];
                let Ok(n) = tcp.peek(&mut peek).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("GET /.well-known/conn/environment") {
                    let mut drain = [0u8; 1024];
                    let _ = tcp.read(&mut drain).await;
                    let body = json!({
                        "environmentId": "env-fallback",
                        "binaryProtocolVersion": if support_v3 { 3 } else { 2 },
                        "quic": {
                            "port": closed_port,
                            "certSha256": "0".repeat(64),
                            "alpn": "conn-v3"
                        }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tcp.write_all(resp.as_bytes()).await;
                    return;
                }

                let mut is_v3 = false;
                let ws = tokio_tungstenite::accept_hdr_async(
                    tcp,
                    #[expect(
                        clippy::result_large_err,
                        reason = "tokio-tungstenite accept_hdr_async callback requires ErrorResponse"
                    )]
                    |req: &HttpRequest, resp: HttpResponse| {
                        let query = req.uri().query().unwrap_or_default();
                        if query.contains("orchestrationProtocol=3") {
                            if support_v3 {
                                is_v3 = true;
                                Ok(resp)
                            } else {
                                let mut err = ErrorResponse::new(Some("upgrade required".to_owned()));
                                *err.status_mut() = StatusCode::UPGRADE_REQUIRED;
                                Err(err)
                            }
                        } else {
                            Ok(resp)
                        }
                    },
                )
                .await;
                let Ok(mut ws) = ws else { return };
                if is_v3 {
                    while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
                        if let Ok(ClientFrame::Request(req)) =
                            decode_frame_with_limit::<ClientFrame>(&bytes, MAX_WIRE_FRAME_BYTES)
                            && let Ok(reply) = encode_frame(&ServerFrame::Exit {
                                request_id: req.id,
                                exit: RpcExit::success(br#"{"transport":"ws-v3"}"#.to_vec()),
                            })
                        {
                            let _ = ws.send(Message::Binary(reply.into())).await;
                        }
                    }
                } else {
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            if let FromClient::Request(req) = frame {
                                let reply = encode_server_frame(&FromServer::Exit {
                                    request_id: req.id,
                                    exit: Exit::success(json!({"transport": "ws-v2"})),
                                });
                                let _ = ws.send(Message::Text(reply.into())).await;
                            }
                        }
                    }
                }
            });
        }
    });

    Ok(Url::parse(&format!("http://{addr}"))?)
}

#[tokio::test]
async fn quic_unavailable_falls_back_automatically_to_binary_ws_v3() {
    let url = start_fallback_server(true).await.expect("start server");
    let rt = tokio::runtime::Handle::current();
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: url,
            credential: Credential::Bearer("tok".to_owned()),
        },
        &rt,
        StartOptions {
            protocol: ProtocolPreference::QuicThenBinaryWsV3,
            ..StartOptions::default()
        },
    );

    next_connected(&mut events).await;
    assert_eq!(
        conn.active_transport(),
        TransportKind::WebSocketBinaryV3,
        "client must automatically fall back from unavailable QUIC to WebSocketBinaryV3"
    );
    let reply: Value = conn
        .call_json("server.probe", json!({}))
        .await
        .expect("ws v3 fallback call succeeds");
    assert_eq!(
        reply["transport"], "ws-v3",
        "fallback RPC must run over WS v3"
    );
    conn.close();
}

#[tokio::test]
async fn quic_and_ws_v3_unavailable_falls_back_to_json_ws_v2() {
    let url = start_fallback_server(false).await.expect("start server");
    let rt = tokio::runtime::Handle::current();
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: url,
            credential: Credential::Bearer("tok".to_owned()),
        },
        &rt,
        StartOptions {
            protocol: ProtocolPreference::QuicThenBinaryWsV3,
            ..StartOptions::default()
        },
    );

    next_connected(&mut events).await;
    assert_eq!(
        conn.active_transport(),
        TransportKind::WebSocketJsonV2,
        "client must automatically fall back QUIC -> WS v3 (426) -> JSON WS v2"
    );
    let reply: Value = conn
        .call_json("server.probe", json!({}))
        .await
        .expect("ws v2 fallback call succeeds");
    assert_eq!(
        reply["transport"], "ws-v2",
        "fallback RPC must run over WS v2"
    );
    conn.close();
}

/// `CONN_QUIC=0` (set in some Instance environments) turns QUIC off, so no session here can run.
fn quic_is_off() -> bool {
    let off = conn_client::quic::quic_env_override() == Some(false);
    if off {
        eprintln!("skipped: CONN_QUIC=0 turns QUIC off in this environment");
    }
    off
}

/// Connects with the options Orbit connections use.
fn connect(server: &QuicServer) -> (Connection, tokio::sync::mpsc::Receiver<ClientEvent>) {
    Connection::start_with_options(
        ServerConfig {
            http_base_url: server.url.clone(),
            credential: Credential::Bearer("synthetic-bearer".to_owned()),
        },
        &tokio::runtime::Handle::current(),
        StartOptions {
            stop_on_auth_rejection: true,
            protocol: ProtocolPreference::Auto,
            ..StartOptions::default()
        },
    )
}

/// The next status, or `None` once the driver has ended.
async fn next_status(
    events: &mut tokio::sync::mpsc::Receiver<ClientEvent>,
) -> Option<ConnectionStatus> {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), events.recv()).await {
            Ok(Some(ClientEvent::Status(status))) => return Some(status),
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(_) => panic!("timed out waiting for a status"),
        }
    }
}

#[tokio::test]
async fn a_forwarded_port_carries_quic_in_datagrams_of_at_most_1200_bytes() {
    if quic_is_off() {
        return;
    }
    let server = QuicServer::start([], None).await;
    let (conn, mut events) = connect(&server);
    next_connected(&mut events).await;
    assert_eq!(conn.active_transport(), TransportKind::QuicV3);

    // Enough data and round trips for path MTU discovery to have probed, were it on.
    for _ in 0..8 {
        let reply = conn
            .call_json("server.probe", json!({ "fill": "x".repeat(64 * 1024) }))
            .await
            .expect("the call is answered");
        assert_eq!(reply["transport"], "quic");
    }
    assert_eq!(
        server.largest_datagram(),
        1200,
        "a full datagram stays at 1200 bytes"
    );
    assert_eq!(server.sessions(), 1);
    assert_eq!(server.websockets(), 0);
    conn.close();
}

#[tokio::test]
async fn a_forwarded_port_with_another_certificate_never_gets_the_bearer_or_a_websocket() {
    if quic_is_off() {
        return;
    }
    let server = QuicServer::start([], Some("a".repeat(64))).await;
    let (conn, mut events) = connect(&server);
    assert_eq!(
        next_status(&mut events).await,
        Some(ConnectionStatus::Connecting)
    );
    assert!(
        matches!(
            next_status(&mut events).await,
            Some(ConnectionStatus::Reconnecting { .. })
        ),
        "a wrong pin does not connect"
    );
    assert!(conn.trust_rejected(), "the pin was checked and refused");
    assert!(server.datagrams() > 0, "QUIC dialed the published port");
    assert_eq!(server.sessions(), 0, "no bearer reached the server");
    assert_eq!(server.websockets(), 0, "no downgrade to a WebSocket");
    conn.close();
}

#[tokio::test]
async fn a_service_restart_close_reconnects_over_quic_without_backoff() {
    if quic_is_off() {
        return;
    }
    let server = QuicServer::start([Session::CloseOnRequest(1012, "service restart")], None).await;
    let (conn, mut events) = connect(&server);
    next_connected(&mut events).await;
    assert!(
        conn.call_json("server.probe", json!({})).await.is_err(),
        "the restart ends the call in flight"
    );
    assert_eq!(
        next_status(&mut events).await,
        Some(ConnectionStatus::Connecting),
        "a restart skips the backoff"
    );
    assert_eq!(
        next_status(&mut events).await,
        Some(ConnectionStatus::Connected)
    );
    assert_eq!(conn.active_transport(), TransportKind::QuicV3);
    assert_eq!(server.sessions(), 2);
    conn.close();
}

#[tokio::test]
async fn an_access_revoked_close_ends_the_quic_connection_for_good() {
    if quic_is_off() {
        return;
    }
    let server = QuicServer::start([Session::CloseOnRequest(1008, "access revoked")], None).await;
    let (conn, mut events) = connect(&server);
    next_connected(&mut events).await;
    assert!(conn.call_json("server.probe", json!({})).await.is_err());
    assert_eq!(
        next_status(&mut events).await,
        Some(ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE.to_owned()))
    );
    assert_eq!(next_status(&mut events).await, None, "the driver has ended");
    assert!(conn.auth_rejected(), "the rejection is recorded");
    assert_eq!(server.sessions(), 1, "no reconnect");
    assert_eq!(server.websockets(), 0);
}

#[tokio::test]
async fn another_policy_close_backs_off_and_reconnects_over_quic() {
    if quic_is_off() {
        return;
    }
    let server = QuicServer::start([Session::CloseOnRequest(1008, "message too big")], None).await;
    let (conn, mut events) = connect(&server);
    next_connected(&mut events).await;
    assert!(conn.call_json("server.probe", json!({})).await.is_err());
    assert!(
        matches!(
            next_status(&mut events).await,
            Some(ConnectionStatus::Reconnecting { .. })
        ),
        "an ordinary close waits for the backoff"
    );
    next_connected(&mut events).await;
    assert!(!conn.auth_rejected(), "not a rejection");
    assert_eq!(server.sessions(), 2);
    conn.close();
}
