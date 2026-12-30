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

/// What the mock server saw of voice calls: the connection, the request id and the tag.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<(usize, String, String)>>>;

const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer-secret\r\n";

#[expect(clippy::expect_used, reason = "a frame the mock builds always encodes")]
async fn send_v3<S>(ws: &mut S, frame: &ServerFrame)
where
    S: SinkExt<Message> + Unpin,
{
    let bytes = encode_frame(frame).expect("encode");
    assert!(ws.send(Message::Binary(bytes.into())).await.is_ok(), "send");
}

fn voice_item(request_id: &conn_proto::WireRequestId, item: &Value) -> ServerFrame {
    ServerFrame::Chunk {
        request_id: request_id.clone(),
        items: vec![conn_proto::StreamChunkItem::JsonBytes(
            item.to_string().into_bytes(),
        )],
    }
}

fn rpc_failure(cause: conn_proto::RpcCause) -> RpcExit {
    RpcExit::Failure { cause: vec![cause] }
}

/// A server with voice calls (`thread` picks its answer), counting connections. `drop-me`
/// loses the connection after the answer.
#[expect(
    clippy::expect_used,
    clippy::missing_assert_message,
    reason = "a mock server fails the test where it stands"
)]
async fn voice_server(seen: Seen) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = Url::parse(&format!("http://{}", listener.local_addr().expect("addr"))).expect("url");
    tokio::spawn(async move {
        let mut connections = 0usize;
        while let Ok((tcp, _)) = listener.accept().await {
            connections += 1;
            let (connection, seen) = (connections, seen.clone());
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("accept");
                let mut call = None;
                while let Some(Ok(message)) = ws.next().await {
                    let Message::Binary(bytes) = message else {
                        continue;
                    };
                    let frame: ClientFrame =
                        decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode");
                    let note = |id: &conn_proto::WireRequestId, what: &str| {
                        seen.lock().expect("seen").push((
                            connection,
                            format!("{id:?}"),
                            what.to_owned(),
                        ));
                    };
                    let request = match frame {
                        ClientFrame::Request(request) => request,
                        ClientFrame::Interrupt { request_id } => {
                            note(&request_id, "interrupt");
                            continue;
                        }
                        _ => continue,
                    };
                    note(&request.id, &request.tag);
                    let payload: Value =
                        serde_json::from_slice(&request.payload_json).expect("payload");
                    let call_id = format!("voice-call:{connection}");
                    if request.tag == "orchestration.stopVoiceCall" {
                        assert_eq!(payload["callId"], call_id.as_str());
                        send_v3(
                            &mut ws,
                            &ServerFrame::Exit {
                                request_id: request.id,
                                exit: RpcExit::success(br#"{"stopping":true}"#.to_vec()),
                            },
                        )
                        .await;
                        let id: conn_proto::WireRequestId = call.take().expect("a call runs");
                        send_v3(
                            &mut ws,
                            &voice_item(
                                &id,
                                &json!({"type": "ended", "callId": call_id, "reason": "hung_up"}),
                            ),
                        )
                        .await;
                        send_v3(
                            &mut ws,
                            &ServerFrame::Exit {
                                request_id: id,
                                exit: RpcExit::success(b"null".to_vec()),
                            },
                        )
                        .await;
                        continue;
                    }
                    assert_eq!(request.tag, "orchestration.startVoiceCall");
                    assert_eq!(payload["offerSdp"], OFFER);
                    let thread = payload["threadId"].as_str().expect("thread").to_owned();
                    let refused = |error: Value| {
                        rpc_failure(conn_proto::RpcCause::Fail {
                            error_json: error.to_string().into_bytes(),
                        })
                    };
                    let exit = match thread.as_str() {
                        "old-server" => Some(rpc_failure(conn_proto::RpcCause::Die {
                            defect_json: json!({"name": "ConnServerNotSupported", "message": "conn-server does not support it yet"}).to_string().into_bytes(),
                        })),
                        "read-only" => Some(refused(json!({"_tag": "EnvironmentAuthorizationError", "message": "x", "requiredScope": "orchestration:operate"}))),
                        "busy" => Some(refused(json!({"_tag": "OrchestrationVoiceCallError", "threadId": thread, "reason": "busy", "retryable": true, "message": "The agent is working."}))),
                        "claude" => Some(refused(json!({"_tag": "OrchestrationVoiceCallError", "threadId": thread, "reason": "unsupported", "retryable": false, "message": "Voice calls need a Codex thread."}))),
                        _ => None,
                    };
                    if let Some(exit) = exit {
                        send_v3(
                            &mut ws,
                            &ServerFrame::Exit {
                                request_id: request.id,
                                exit,
                            },
                        )
                        .await;
                        continue;
                    }
                    send_v3(
                        &mut ws,
                        &voice_item(&request.id, &json!({"type": "accepted", "callId": call_id})),
                    )
                    .await;
                    send_v3(&mut ws, &voice_item(&request.id, &json!({"type": "answer", "callId": call_id, "answerSdp": format!("v=0\r\ns=answer {connection}\r\n")}))).await;
                    if thread == "drop-me" {
                        // A reset must not overtake the answer.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        return;
                    }
                    call = Some(request.id);
                }
            });
        }
    });
    url
}

/// Two clients with the same local request ids: each gets its own answer and end, and stops
/// its own call. Refusals are typed, an older server is told apart, and a lost connection ends
/// the call without the offer ever being sent again.
#[tokio::test]
async fn voice_owner_round_trip() {
    use conn_client::voice::{VoiceCallEnd, VoiceCallError, VoiceCallUpdate};
    use conn_contract::{OrchestrationVoiceCallEndReason, OrchestrationVoiceCallErrorReason};

    let seen = Seen::default();
    let url = voice_server(seen.clone()).await;
    let connect = || {
        Connection::start_with_options(
            ServerConfig {
                http_base_url: url.clone(),
                credential: Credential::Bearer("tok".to_owned()),
            },
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::BinaryWsV3,
                ..StartOptions::default()
            },
        )
    };
    let (a, mut a_events) = connect();
    next_connected(&mut a_events).await;
    let (b, mut b_events) = connect();
    next_connected(&mut b_events).await;

    let mut calls = Vec::new();
    for (client, n) in [(&a, 1), (&b, 2)] {
        let mut call = client
            .start_voice_call("shared", OFFER.to_owned())
            .await
            .expect("starts");
        assert_eq!(call.call_id(), format!("voice-call:{n}"));
        let Some(VoiceCallUpdate::Answer(answer)) = call.next().await else {
            panic!("the answer comes first");
        };
        assert!(!format!("{answer:?} {call:?}").contains("s=answer"));
        assert_eq!(answer.into_inner(), format!("v=0\r\ns=answer {n}\r\n"));
        calls.push(call);
    }
    let starts: Vec<_> = seen.lock().expect("seen").clone();
    assert_eq!(starts.len(), 2);
    assert_eq!(
        starts[0].1, starts[1].1,
        "both clients use the same request id"
    );

    // B hangs up: only B hears of it.
    let hung_up = VoiceCallUpdate::Ended(VoiceCallEnd::Server(
        OrchestrationVoiceCallEndReason::HungUp,
    ));
    calls[1].stop().await.expect("stops");
    assert_eq!(calls[1].next().await, Some(hung_up.clone()));
    assert_eq!(calls[1].next().await, None);
    let quiet = tokio::time::timeout(Duration::from_millis(100), calls[0].next()).await;
    assert!(quiet.is_err(), "A's call goes on");
    calls[0].stop().await.expect("stops");
    assert_eq!(calls[0].next().await, Some(hung_up));
    drop(calls);

    let refused = |thread: &'static str| a.start_voice_call(thread, OFFER.to_owned());
    assert!(matches!(
        refused("old-server").await,
        Err(VoiceCallError::UnsupportedServer)
    ));
    assert!(matches!(
        refused("read-only").await,
        Err(VoiceCallError::Forbidden)
    ));
    assert!(refused("busy").await.is_err_and(|e| e.is_busy()));
    let claude = refused("claude").await;
    assert!(
        matches!(&claude, Err(VoiceCallError::Refused(e)) if !e.retryable
            && e.reason == OrchestrationVoiceCallErrorReason::Unsupported)
    );
    // An offer over the limit never leaves the device.
    let before = seen.lock().expect("seen").len();
    let oversized = "v".repeat(conn_client::voice::MAX_OFFER_BYTES + 1);
    assert!(matches!(
        a.start_voice_call("shared", oversized).await,
        Err(VoiceCallError::InvalidOffer)
    ));
    assert_eq!(seen.lock().expect("seen").len(), before);

    // A dropped call hangs up on the wire.
    drop(
        a.start_voice_call("shared", OFFER.to_owned())
            .await
            .expect("starts"),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !seen
            .lock()
            .expect("seen")
            .iter()
            .any(|(_, _, what)| what == "interrupt")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("dropping a call interrupts its stream");

    // The connection is lost mid-call. The client reconnects, and starts nothing again.
    let mut call = b
        .start_voice_call("drop-me", OFFER.to_owned())
        .await
        .expect("starts");
    assert!(matches!(
        call.next().await,
        Some(VoiceCallUpdate::Answer(_))
    ));
    assert_eq!(
        call.next().await,
        Some(VoiceCallUpdate::Ended(VoiceCallEnd::ConnectionLost))
    );
    next_connected(&mut b_events).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !seen
            .lock()
            .expect("seen")
            .iter()
            .any(|(connection, _, _)| *connection > 2)
    );

    // Offline, a start fails at once instead of waiting for a connection.
    let _ = b.pause().await;
    let offline = tokio::time::timeout(
        Duration::from_secs(1),
        b.start_voice_call("shared", OFFER.to_owned()),
    )
    .await
    .expect("fails at once");
    assert!(matches!(offline, Err(VoiceCallError::Client(_))));
    a.close();
    b.close();
}
