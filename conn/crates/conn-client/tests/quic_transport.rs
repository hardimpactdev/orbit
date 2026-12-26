//! M2.2 integration tests for `conn-client` QUIC discovery, automatic fallback to binary WS v3,
//! and full 3-layer fallback (`QUIC -> Binary WS v3 -> JSON WS v2`).

use std::time::Duration;

use conn_client::{
    ClientEvent, Connection, ConnectionStatus, Credential, ProtocolPreference, ServerConfig,
    StartOptions, TransportKind,
};
use conn_proto::{
    ClientFrame, MAX_WIRE_FRAME_BYTES, RpcExit, ServerFrame, decode_frame_with_limit, encode_frame,
};
use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt, StreamExt};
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
    // attempted and fails as a transport error (not skipped for port translation).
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
