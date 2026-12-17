//! M2.1 integration tests for `conn-client` binary WS v3 (`orchestrationProtocol=3`)
//! negotiation, native `LiveFrame` streaming, and automatic 426 fallback to JSON WS v2.

use std::time::Duration;

use conn_client::{
    ClientEvent, Connection, ConnectionStatus, Credential, ProtocolPreference, ServerConfig,
    StartOptions, TransportKind,
};
use conn_contract::OrchestrationV2ThreadStreamItem;
use conn_proto::{
    ClientFrame, LiveFrame, MAX_WIRE_FRAME_BYTES, RpcExit, ServerFrame, TurnItemKind,
    decode_frame_with_limit, encode_frame,
};
use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{ErrorResponse, Request as HttpRequest, Response as HttpResponse},
    http::StatusCode,
};
use url::Url;

async fn next_connected(events: &mut tokio::sync::mpsc::Receiver<ClientEvent>) {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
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

#[tokio::test]
async fn conn_client_uses_binary_ws_v3_and_decodes_native_live_frames() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind v3 mock");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut saw_v3_query = false;
        let mut ws = tokio_tungstenite::accept_hdr_async(
            tcp,
            #[expect(
                clippy::result_large_err,
                reason = "tokio-tungstenite accept_hdr_async callback requires ErrorResponse"
            )]
            |req: &HttpRequest, resp: HttpResponse| {
                let query = req.uri().query().unwrap_or_default();
                saw_v3_query = query.contains("orchestrationProtocol=3");
                Ok::<HttpResponse, ErrorResponse>(resp)
            },
        )
        .await
        .expect("accept v3 ws");
        assert!(
            saw_v3_query,
            "client must request orchestrationProtocol=3 on binary WS v3"
        );

        while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
            let frame: ClientFrame =
                decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode client v3");
            match frame {
                ClientFrame::Request(req) if req.tag == "server.probe" => {
                    let reply = encode_frame(&ServerFrame::Exit {
                        request_id: req.id,
                        exit: RpcExit::success(br#"{"ok":true}"#.to_vec()),
                    })
                    .expect("encode exit");
                    ws.send(Message::Binary(reply.into()))
                        .await
                        .expect("send exit");
                }
                ClientFrame::Request(req) if req.tag == "orchestration.subscribeThread" => {
                    let first = encode_frame(&ServerFrame::Live {
                        request_id: req.id.clone(),
                        frame: LiveFrame::Replace {
                            thread_id: "t1".to_owned(),
                            item_id: "item-1".to_owned(),
                            run_id: Some("run-1".to_owned()),
                            kind: TurnItemKind::AssistantMessage,
                            ordinal: Some(1),
                            epoch: 1,
                            text: "Hello ".to_owned(),
                            item_shell_json: None,
                        },
                    })
                    .expect("encode live replace");
                    ws.send(Message::Binary(first.into()))
                        .await
                        .expect("send replace");
                    let second = encode_frame(&ServerFrame::Live {
                        request_id: req.id,
                        frame: LiveFrame::Append {
                            thread_id: "t1".to_owned(),
                            item_id: "item-1".to_owned(),
                            run_id: Some("run-1".to_owned()),
                            kind: TurnItemKind::AssistantMessage,
                            epoch: 1,
                            offset: 6,
                            delta: "v3!".to_owned(),
                        },
                    })
                    .expect("encode live append");
                    ws.send(Message::Binary(second.into()))
                        .await
                        .expect("send append");
                }
                ClientFrame::Eof => break,
                _ => {}
            }
        }
    });

    let rt = tokio::runtime::Handle::current();
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: Url::parse(&format!("http://{addr}")).expect("url"),
            credential: Credential::Bearer("tok".to_owned()),
        },
        &rt,
        StartOptions {
            protocol: ProtocolPreference::BinaryWsV3,
            ..StartOptions::default()
        },
    );

    next_connected(&mut events).await;
    assert_eq!(
        conn.active_transport(),
        TransportKind::WebSocketBinaryV3,
        "connection must report WebSocketBinaryV3"
    );

    let reply: Value = conn
        .call_json("server.probe", json!({}))
        .await
        .expect("v3 unary call succeeds");
    assert_eq!(reply["ok"], true, "unary response must match");

    conn.subscribe_thread("t1");
    let mut text = String::new();
    let mut received = 0usize;
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    while received < 2 {
        tokio::select! {
            () = &mut deadline => panic!("timed out waiting for native LiveFrame events"),
            ev = events.recv() => {
                if let Some(ClientEvent::Thread {
                    item: OrchestrationV2ThreadStreamItem::LivePreview(lp),
                    ..
                }) = ev {
                    received += 1;
                    match lp.action.as_str() {
                        "replace" => text = lp.text.unwrap_or_default(),
                        "append" => text.push_str(lp.delta.as_deref().unwrap_or_default()),
                        _ => {}
                    }
                }
            }
        }
    }
    assert_eq!(
        text, "Hello v3!",
        "native binary LiveFrames must reconstruct identical preview text"
    );
    conn.close();
}

#[tokio::test]
async fn conn_client_falls_back_to_json_ws_v2_when_server_returns_426_for_v3() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind v2-only mock");
    let addr = listener.local_addr().expect("addr");

    tokio::spawn(async move {
        // First connection attempts orchestrationProtocol=3 -> reject with 426.
        let (tcp1, _) = listener.accept().await.expect("accept v3 attempt");
        let _ = tokio_tungstenite::accept_hdr_async(
            tcp1,
            #[expect(
                clippy::result_large_err,
                reason = "tokio-tungstenite accept_hdr_async callback requires ErrorResponse"
            )]
            |req: &HttpRequest, resp: HttpResponse| {
                let query = req.uri().query().unwrap_or_default();
                if query.contains("orchestrationProtocol=3") {
                    let mut err = ErrorResponse::new(Some("upgrade required".to_owned()));
                    *err.status_mut() = StatusCode::UPGRADE_REQUIRED;
                    Err(err)
                } else {
                    Ok(resp)
                }
            },
        )
        .await;

        // Second connection falls back immediately to orchestrationProtocol=2 -> accept and answer RPC.
        let (tcp2, _) = listener.accept().await.expect("accept v2 fallback");
        let mut ws = tokio_tungstenite::accept_async(tcp2)
            .await
            .expect("accept v2 ws");
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                if let FromClient::Request(req) = frame {
                    let reply = encode_server_frame(&FromServer::Exit {
                        request_id: req.id,
                        exit: Exit::success(json!({"fallback": "v2"})),
                    });
                    ws.send(Message::Text(reply.into()))
                        .await
                        .expect("send v2 reply");
                }
            }
        }
    });

    let rt = tokio::runtime::Handle::current();
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: Url::parse(&format!("http://{addr}")).expect("url"),
            credential: Credential::Bearer("tok".to_owned()),
        },
        &rt,
        StartOptions {
            protocol: ProtocolPreference::BinaryWsV3,
            ..StartOptions::default()
        },
    );

    next_connected(&mut events).await;
    assert_eq!(
        conn.active_transport(),
        TransportKind::WebSocketJsonV2,
        "client must automatically fall back to WebSocketJsonV2 on 426"
    );

    let reply: Value = conn
        .call_json("server.probe", json!({}))
        .await
        .expect("v2 fallback unary call succeeds");
    assert_eq!(reply["fallback"], "v2", "fallback response must match");
    conn.close();
}
