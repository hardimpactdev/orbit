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

mod voice {
    #![expect(
        clippy::expect_used,
        reason = "a fixture outside the test function; a failure fails the test"
    )]
    use super::*;

    /// A Conn Server's voice call signaling: one call per thread, owned by its connection. `t-ro`
    /// refuses a session's scope, and `t-drop` loses the connection once the call is answered. In
    /// `t-asks` a spoken request has its run, whose turn waits for its start past the hang-up until
    /// `ran`: a message is refused as busy till then. Its thread stream shows the run's answer.
    #[derive(Default)]
    pub(super) struct VoiceServer {
        /// Thread to its owner: the connection, the call id, and the request to end.
        calls: std::sync::Mutex<
            std::collections::HashMap<String, (usize, String, conn_proto::WireRequestId)>,
        >,
        /// Every voice request: connection, wire request id, tag and payload.
        heard: std::sync::Mutex<Vec<(usize, conn_proto::WireRequestId, String, Value)>>,
        /// While set, a new connection gets no answer to its upgrade until `open`.
        pub(super) hold: std::sync::atomic::AtomicBool,
        pub(super) open: tokio::sync::Notify,
        /// Upgrades held so far.
        pub(super) held: std::sync::atomic::AtomicUsize,
        /// The spoken request of `t-asks` is through.
        pub(super) ran: std::sync::atomic::AtomicBool,
        /// Every dispatched command.
        pub(super) commands: std::sync::Mutex<Vec<Value>>,
    }

    impl VoiceServer {
        pub(super) fn starts(&self) -> Vec<(usize, conn_proto::WireRequestId, Value)> {
            let heard = self.heard.lock().expect("heard");
            heard
                .iter()
                .filter(|(_, _, tag, _)| tag == "orchestration.startVoiceCall")
                .map(|(connection, id, _, payload)| (*connection, id.clone(), payload.clone()))
                .collect()
        }

        pub(super) fn stops(&self) -> usize {
            let heard = self.heard.lock().expect("heard");
            heard
                .iter()
                .filter(|(_, _, tag, _)| tag == "orchestration.stopVoiceCall")
                .count()
        }

        /// The frames that answer one request, and whether the connection then drops.
        fn answer(
            &self,
            connection: usize,
            req: conn_proto::RpcRequest,
        ) -> (Vec<ServerFrame>, bool) {
            let payload: Value = serde_json::from_slice(&req.payload_json).expect("payload");
            let exit = |id: &conn_proto::WireRequestId, exit: RpcExit| ServerFrame::Exit {
                request_id: id.clone(),
                exit,
            };
            let item = |id: &conn_proto::WireRequestId, item: Value| ServerFrame::Chunk {
                request_id: id.clone(),
                items: vec![conn_proto::StreamChunkItem::JsonBytes(
                    item.to_string().into_bytes(),
                )],
            };
            let fail = |error: Value| RpcExit::Failure {
                cause: vec![conn_proto::RpcCause::Fail {
                    error_json: error.to_string().into_bytes(),
                }],
            };
            let refused = |reason: &str, retryable: bool| {
                fail(json!({
                    "_tag": "OrchestrationVoiceCallError", "threadId": payload["threadId"],
                    "reason": reason, "message": "refused", "retryable": retryable,
                }))
            };
            let done = || RpcExit::success(b"null".to_vec());
            if req.tag == "orchestration.dispatchCommand" {
                let mut commands = self.commands.lock().expect("commands");
                commands.push(payload.clone());
                let ran = self.ran.load(std::sync::atomic::Ordering::SeqCst);
                let answer = if ran {
                    RpcExit::success(br#"{"sequence":7}"#.to_vec())
                } else {
                    fail(json!({
                        "_tag": "OrchestrationV2DispatchCommandError", "message": "busy",
                        "cause": {"_tag": "OrchestrationThreadInVoiceCallError",
                            "threadId": payload["threadId"], "retryable": true},
                    }))
                };
                return (vec![exit(&req.id, answer)], false);
            }
            if req.tag == "orchestration.subscribeThread" {
                let answer = LiveFrame::Replace {
                    thread_id: "t-asks".to_owned(),
                    item_id: "answer".to_owned(),
                    run_id: Some("voice-run".to_owned()),
                    kind: TurnItemKind::AssistantMessage,
                    ordinal: Some(1),
                    epoch: 1,
                    text: "It is p.".to_owned(),
                    item_shell_json: None,
                };
                let live = ServerFrame::Live {
                    request_id: req.id,
                    frame: answer,
                };
                return (vec![live], false);
            }
            if !req.tag.ends_with("VoiceCall") {
                return (vec![exit(&req.id, RpcExit::success(b"{}".to_vec()))], false);
            }
            self.heard.lock().expect("heard").push((
                connection,
                req.id.clone(),
                req.tag.clone(),
                payload.clone(),
            ));
            let thread = payload["threadId"].as_str().expect("thread").to_owned();
            let call = payload["callId"].as_str().expect("call").to_owned();
            let mut calls = self.calls.lock().expect("calls");
            if req.tag == "orchestration.stopVoiceCall" {
                return match calls.get(&thread) {
                    Some((owner, ..)) if *owner != connection => {
                        (vec![exit(&req.id, refused("not-owner", false))], false)
                    }
                    Some((_, held, _)) if *held == call => {
                        let (_, call, start) = calls.remove(&thread).expect("held");
                        let ended = json!({"kind": "ended", "callId": call, "reason": "stopped"});
                        (
                            vec![
                                exit(&req.id, done()),
                                item(&start, ended),
                                exit(&start, done()),
                            ],
                            false,
                        )
                    }
                    _ => (vec![exit(&req.id, done())], false),
                };
            }
            if thread == "t-ro" {
                let denied = json!({
                    "_tag": "EnvironmentAuthorizationError", "message": "no",
                    "requiredScope": "orchestration:operate",
                });
                return (vec![exit(&req.id, fail(denied))], false);
            }
            if calls.contains_key(&thread) {
                return (vec![exit(&req.id, refused("busy", true))], false);
            }
            let answer = json!({
                "kind": "answer", "callId": call, "sdp": format!("v=0\r\ns=answer {thread}\r\n"),
            });
            let start = item(&req.id, answer);
            if thread == "t-drop" {
                return (vec![start], true);
            }
            calls.insert(thread, (connection, call, req.id));
            (vec![start], false)
        }
    }

    /// Serves `voice` on loopback, or, with `None`, a Conn Server from before voice calls.
    pub(super) async fn serve_voice(voice: Option<std::sync::Arc<VoiceServer>>) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let mut connection = 0;
            while let Ok((tcp, _)) = listener.accept().await {
                connection += 1;
                let voice = voice.clone();
                tokio::spawn(async move {
                    use std::sync::atomic::Ordering::SeqCst;
                    if let Some(voice) = &voice
                        && voice.hold.load(SeqCst)
                    {
                        let open = voice.open.notified();
                        tokio::pin!(open);
                        open.as_mut().enable();
                        voice.held.fetch_add(1, SeqCst);
                        open.await;
                    }
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Binary(bytes))) = ws.next().await {
                        let frame = decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES);
                        let (frames, lose) = match frame.expect("decode client frame") {
                            ClientFrame::Request(req) => match &voice {
                                Some(voice) => voice.answer(connection, req),
                                None => {
                                    let defect = json!({
                                        "name": "ConnServerNotSupported",
                                        "message": "conn-server does not support it yet",
                                    });
                                    let exit = RpcExit::Failure {
                                        cause: vec![conn_proto::RpcCause::Die {
                                            defect_json: defect.to_string().into_bytes(),
                                        }],
                                    };
                                    let request_id = req.id;
                                    (vec![ServerFrame::Exit { request_id, exit }], false)
                                }
                            },
                            ClientFrame::Ping { nonce } => {
                                (vec![ServerFrame::Pong { nonce }], false)
                            }
                            _ => (Vec::new(), false),
                        };
                        for frame in frames {
                            let bytes = encode_frame(&frame).expect("encode reply");
                            if ws.send(Message::Binary(bytes.into())).await.is_err() {
                                return;
                            }
                        }
                        if lose {
                            return;
                        }
                    }
                });
            }
        });
        Url::parse(&format!("http://{addr}")).expect("url")
    }

    pub(super) async fn voice_client(
        url: &Url,
    ) -> (Connection, tokio::sync::mpsc::Receiver<ClientEvent>) {
        let (conn, mut events) = dial(url);
        next_connected(&mut events).await;
        (conn, events)
    }

    /// [`voice_client`], before it is connected.
    pub(super) fn dial(url: &Url) -> (Connection, tokio::sync::mpsc::Receiver<ClientEvent>) {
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
    }
}

/// Two clients whose request and call ids collide each drive their own call. A call is never
/// sent again after a reconnect, nor kept for a later connection, and an older server is a
/// plain "unavailable".
#[tokio::test]
async fn voice_owner_round_trip() {
    use conn_client::voice_calls::{VoiceCall, VoiceCallError};
    use conn_contract::{
        OrchestrationVoiceCallEndReason as End, OrchestrationVoiceCallErrorReason as Reason,
        OrchestrationVoiceCallEvent as Event,
    };
    use voice::{VoiceServer, serve_voice, voice_client};
    const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer\r\n";
    async fn next(call: &mut VoiceCall) -> Option<Result<Event, VoiceCallError>> {
        tokio::time::timeout(Duration::from_secs(5), call.next())
            .await
            .expect("the call says something")
    }
    async fn answered(call: &mut VoiceCall, thread: &str) {
        match next(call).await {
            Some(Ok(Event::Answer(answer))) => {
                assert_eq!(answer.sdp, format!("v=0\r\ns=answer {thread}\r\n"));
            }
            other => panic!("no answer: {other:?}"),
        }
    }
    async fn refusal(call: &mut VoiceCall) -> VoiceCallError {
        let error = match next(call).await {
            Some(Err(error)) => error,
            other => panic!("no refusal: {other:?}"),
        };
        assert!(!format!("{error:?} {error}").contains("synthetic"));
        assert!(next(call).await.is_none(), "nothing follows an error");
        error
    }

    let voice = std::sync::Arc::new(VoiceServer::default());
    let url = serve_voice(Some(voice.clone())).await;
    let (one, mut one_events) = voice_client(&url).await;
    let (two, _two_events) = voice_client(&url).await;

    let mut first = one.start_voice_call("t1", OFFER.to_owned());
    let mut second = two.start_voice_call("t2", OFFER.to_owned());
    assert!(!format!("{first:?}").contains("synthetic"));
    answered(&mut first, "t1").await;
    answered(&mut second, "t2").await;
    let mut starts = voice.starts();
    starts.sort_by_key(|(connection, ..)| *connection);
    let [(1, id_one, sent_one), (2, id_two, sent_two)] = starts.as_slice() else {
        panic!("one start per client: {starts:?}")
    };
    assert_eq!(id_one, id_two, "the request ids collide");
    assert_eq!(sent_one["callId"], sent_two["callId"], "and the call ids");
    assert_eq!(sent_one["sdp"], OFFER, "the offer arrives as it is");

    let busy = refusal(&mut two.start_voice_call("t1", OFFER.to_owned())).await;
    assert!(
        matches!(
            busy,
            VoiceCallError::Refused {
                reason: Reason::Busy,
                retryable: true,
                ..
            }
        ),
        "{busy:?}"
    );
    let foreign = conn_contract::OrchestrationStopVoiceCallInput {
        call_id: "call-1".to_owned(),
        thread_id: "t1".to_owned(),
    };
    let foreign = two
        .call::<_, ()>("orchestration.stopVoiceCall", &foreign)
        .await
        .map_err(VoiceCallError::from);
    assert!(
        matches!(
            foreign,
            Err(VoiceCallError::Refused {
                reason: Reason::NotOwner,
                ..
            })
        ),
        "{foreign:?}"
    );
    assert_eq!(
        refusal(&mut two.start_voice_call("t-ro", OFFER.to_owned())).await,
        VoiceCallError::Forbidden
    );

    first.stop().await.expect("the owner stops its call");
    match next(&mut first).await {
        Some(Ok(Event::Ended(end))) => assert_eq!(end.reason, End::Stopped),
        other => panic!("no end: {other:?}"),
    }
    assert!(next(&mut first).await.is_none());
    first.stop().await.expect("a repeated stop is no error");
    let silent = tokio::time::timeout(Duration::from_millis(100), second.next()).await;
    assert!(silent.is_err(), "the other call goes on: {silent:?}");

    // The connection drops in a call: the call is over, and the next connection hears nothing.
    let mut dropped = one.start_voice_call("t-drop", OFFER.to_owned());
    answered(&mut dropped, "t-drop").await;
    assert_eq!(refusal(&mut dropped).await, VoiceCallError::Disconnected);
    next_connected(&mut one_events).await;
    one.call_json("server.probe", json!({}))
        .await
        .expect("the new connection works");
    let sent = |thread: &str| {
        let starts = voice.starts();
        starts.iter().filter(|s| s.2["threadId"] == thread).count()
    };
    assert_eq!(sent("t-drop"), 1, "no replay");
    // Without a connection a call fails at once instead of waiting for one.
    one.pause().await.expect("paused");
    assert_eq!(
        refusal(&mut one.start_voice_call("t-offline", OFFER.to_owned())).await,
        VoiceCallError::Disconnected
    );
    one.resume();
    next_connected(&mut one_events).await;
    assert_eq!(sent("t-offline"), 0);

    // A hang-up belongs to the connection of its call. Without that connection the call is
    // over, so the hang-up is done at once, and no later connection carries it.
    let mut paused = one.start_voice_call("t-paused", OFFER.to_owned());
    answered(&mut paused, "t-paused").await;
    let stops = voice.stops();
    one.pause().await.expect("paused");
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(1), paused.stop())
            .await
            .expect("a hang-up without a connection does not wait for one")
            .expect("the call is over");
    }
    assert_eq!(refusal(&mut paused).await, VoiceCallError::Disconnected);
    one.resume();
    next_connected(&mut one_events).await;
    paused.stop().await.expect("a late repeat is no error");
    drop(paused);
    one.call_json("server.probe", json!({}))
        .await
        .expect("the new connection works");
    assert_eq!(
        voice.stops(),
        stops,
        "no stop on a connection without the call"
    );

    let older = serve_voice(None).await;
    let (old, _old_events) = voice_client(&older).await;
    let mut unavailable = old.start_voice_call("t1", OFFER.to_owned());
    assert_eq!(refusal(&mut unavailable).await, VoiceCallError::Unavailable);
    for conn in [one, two, old] {
        conn.close();
    }
}

/// While an upgrade to the server is pending, for a first connection or a new one, there is no
/// session: a call fails at once, a hang-up is done at once, and the socket that comes hears of
/// neither. A call on that socket works.
#[tokio::test]
async fn voice_owner_round_trip_sends_nothing_from_a_pending_upgrade() {
    use std::sync::atomic::Ordering::SeqCst;

    use conn_client::voice_calls::{VoiceCall, VoiceCallError};
    use conn_contract::OrchestrationVoiceCallEvent as Event;
    use voice::{VoiceServer, dial, serve_voice};
    const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer\r\n";
    async fn next(call: &mut VoiceCall, what: &str) -> Option<Result<Event, VoiceCallError>> {
        tokio::time::timeout(Duration::from_secs(1), call.next())
            .await
            .unwrap_or_else(|_| panic!("{what} waits for the upgrade"))
    }
    let voice = std::sync::Arc::new(VoiceServer::default());
    let url = serve_voice(Some(voice.clone())).await;
    voice.hold.store(true, SeqCst);
    let (conn, mut events) = dial(&url);

    for (n, upgrade) in ["first", "second"].into_iter().enumerate() {
        tokio::time::timeout(Duration::from_secs(5), async {
            while voice.held.load(SeqCst) == n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the client dials");
        let (starts, stops) = (voice.starts().len(), voice.stops());

        let mut kept = conn.start_voice_call("t-pending", OFFER.to_owned());
        for i in 0..20 {
            let mut call = conn.start_voice_call("t-pending", OFFER.to_owned());
            if i % 2 == 0 {
                assert_eq!(
                    next(&mut call, "a start").await,
                    Some(Err(VoiceCallError::Disconnected)),
                    "{upgrade}"
                );
                assert_eq!(next(&mut call, "a start").await, None);
            }
            if i % 3 == 0 {
                tokio::time::timeout(Duration::from_secs(1), call.stop())
                    .await
                    .expect("a hang-up waits for the upgrade")
                    .expect("no call, no error");
            }
        }

        voice.hold.store(false, SeqCst);
        voice.open.notify_waiters();
        next_connected(&mut events).await;
        conn.call_json("server.probe", json!({}))
            .await
            .expect("the new socket works");
        assert_eq!(voice.starts().len(), starts, "{upgrade}: a stale start");
        assert_eq!(voice.stops(), stops, "{upgrade}: a stale stop");
        assert_eq!(
            next(&mut kept, "a start").await,
            Some(Err(VoiceCallError::Disconnected)),
            "{upgrade}: a call made without a session never starts"
        );

        let mut fresh = conn.start_voice_call("t-fresh", OFFER.to_owned());
        let answer = next(&mut fresh, "an answer").await;
        assert!(matches!(answer, Some(Ok(Event::Answer(_)))), "{answer:?}");
        fresh.stop().await.expect("the fresh call stops");
        let end = next(&mut fresh, "an end").await;
        assert!(matches!(end, Some(Ok(Event::Ended(_)))), "{end:?}");
        assert_eq!(voice.starts().len(), starts + 1);

        if upgrade == "first" {
            // A call is up when the connection drops, and the next upgrade is held.
            let mut up = conn.start_voice_call("t-up", OFFER.to_owned());
            let answer = next(&mut up, "an answer").await;
            assert!(matches!(answer, Some(Ok(Event::Answer(_)))), "{answer:?}");
            voice.hold.store(true, SeqCst);
            let mut dropped = conn.start_voice_call("t-drop", OFFER.to_owned());
            let answer = next(&mut dropped, "an answer").await;
            assert!(matches!(answer, Some(Ok(Event::Answer(_)))), "{answer:?}");
            tokio::time::timeout(Duration::from_secs(5), async {
                while voice.held.load(SeqCst) == 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the client dials again");
            tokio::time::timeout(Duration::from_secs(1), up.stop())
                .await
                .expect("a hang-up waits for the upgrade")
                .expect("the call is over");
            for call in [&mut up, &mut dropped] {
                assert_eq!(
                    next(call, "a lost call").await,
                    Some(Err(VoiceCallError::Disconnected))
                );
            }
        }
    }
    conn.close();
}

/// A spoken request gets a run on the server's side alone. The client sees that run's answer on the
/// connection of its call and sends nothing for it. A message is refused as busy, also after the
/// hang-up, and is not sent again by itself. Sent once more after the run, it goes through.
#[tokio::test]
async fn realtime_handoff_once() {
    use std::sync::atomic::Ordering::SeqCst;

    use conn_contract::OrchestrationVoiceCallEvent as Event;
    use voice::{VoiceServer, serve_voice, voice_client};

    let voice = std::sync::Arc::new(VoiceServer::default());
    let url = serve_voice(Some(voice.clone())).await;
    let (conn, mut events) = voice_client(&url).await;
    let mut call = conn.start_voice_call("t-asks", "v=0\r\n".to_owned());
    let answer = call.next().await;
    assert!(matches!(answer, Some(Ok(Event::Answer(_)))), "{answer:?}");

    conn.subscribe_thread("t-asks");
    let shown = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ClientEvent::Thread {
                item: OrchestrationV2ThreadStreamItem::LivePreview(preview),
                ..
            }) = events.recv().await
            {
                return preview;
            }
        }
    })
    .await
    .expect("the run shows during the call");
    assert_eq!(shown.run_id.as_deref(), Some("voice-run"));
    assert_eq!(shown.text.as_deref(), Some("It is p."));

    let send =
        json!({"type": "queued-run.start", "commandId": "b", "threadId": "t-asks", "runId": "B"});
    let dispatch = async || {
        conn.call_json("orchestration.dispatchCommand", send.clone())
            .await
    };
    let busy = |refused: Result<Value, conn_client::ClientError>| {
        let Err(conn_client::ClientError::Rpc(cause)) = refused else {
            panic!("busy, got {refused:?}")
        };
        let cause = &cause.get(0).expect("a cause")["error"]["cause"];
        assert_eq!(cause["_tag"], "OrchestrationThreadInVoiceCallError");
        assert_eq!(cause["retryable"], true);
    };
    busy(dispatch().await);
    call.stop().await.expect("the owner hangs up");
    let end = call.next().await;
    assert!(matches!(end, Some(Ok(Event::Ended(_)))), "{end:?}");
    busy(dispatch().await);
    assert_eq!(voice.commands.lock().expect("commands").len(), 2);

    voice.ran.store(true, SeqCst);
    let sent = dispatch().await.expect("the message goes through");
    assert_eq!(sent["sequence"], 7);
    let commands = voice.commands.lock().expect("commands").clone();
    assert_eq!(commands, vec![send.clone(); 3], "only what the person sent");
    assert_eq!(voice.starts().len(), 1);
    assert_eq!(voice.stops(), 1);
    conn.close();
}
