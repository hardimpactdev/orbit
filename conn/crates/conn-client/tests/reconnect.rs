//! A server that drops the socket mid-request and comes back after a restart: the client
//! reconnects by itself, resends the send that was in flight, sends the one queued while the
//! server was away, and resumes the open thread from its cursor.

use std::time::Duration;

use conn_client::{
    ClientError, ClientEvent, Connection, ConnectionStatus, Credential, ProtocolPreference,
    ServerConfig, StartOptions,
};
use conn_contract::OrchestrationV2ThreadStreamItem as Item;
use conn_ws::{Exit, FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const DISPATCH: &str = "orchestration.dispatchCommand";
const SUBSCRIBE_THREAD: &str = "orchestration.subscribeThread";

/// What the fake server saw, in order.
#[derive(Debug)]
enum Seen {
    Request {
        session: u8,
        tag: String,
        payload: Value,
    },
}

async fn send(ws: &mut WebSocketStream<TcpStream>, frame: &FromServer) -> bool {
    ws.send(Message::Text(encode_server_frame(frame).into()))
        .await
        .is_ok()
}

fn thread_event(request: &Request, sequence: i64) -> FromServer {
    FromServer::Chunk {
        request_id: request.id.clone(),
        values: vec![
            json!({
                "kind": "event",
                "sequence": sequence,
                "event": { "type": "custom.noop", "payload": null }
            }),
            json!({ "kind": "synchronized" }),
        ],
    }
}

fn dispatch_reply(request: &Request) -> FromServer {
    FromServer::Exit {
        request_id: request.id.clone(),
        exit: Exit::success(json!({
            "sequence": 7,
            "commandId": request.payload["commandId"].clone(),
        })),
    }
}

/// Session 1 serves the thread at sequence 5 and drops the socket when the first send arrives,
/// before it answers. Then, like a TCP forward to a server that is restarting, it accepts and
/// drops a few sockets. Session 2 answers every send and replays the thread from its cursor.
async fn fake_server(listener: TcpListener, seen: mpsc::UnboundedSender<Seen>) {
    // Session 1.
    let Ok((tcp, _)) = listener.accept().await else {
        return;
    };
    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    'session1: while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(frames) = conn_ws::decode_client_message(&text) else {
            continue;
        };
        for frame in frames {
            let FromClient::Request(req) = frame else {
                continue;
            };
            let _ = seen.send(Seen::Request {
                session: 1,
                tag: req.tag.clone(),
                payload: req.payload.clone(),
            });
            match req.tag.as_str() {
                SUBSCRIBE_THREAD => {
                    if !send(&mut ws, &thread_event(&req, 5)).await {
                        return;
                    }
                }
                // The server goes down with this send in flight.
                DISPATCH => break 'session1,
                _ => {}
            }
        }
    }
    drop(ws);

    // Down: the forward accepts and drops sockets until the server is back.
    for _ in 0..3 {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        drop(tcp);
    }

    // Session 2.
    let Ok((tcp, _)) = listener.accept().await else {
        return;
    };
    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(frames) = conn_ws::decode_client_message(&text) else {
            continue;
        };
        for frame in frames {
            let reply = match frame {
                FromClient::Ping => Some(FromServer::Pong),
                FromClient::Request(req) => {
                    let _ = seen.send(Seen::Request {
                        session: 2,
                        tag: req.tag.clone(),
                        payload: req.payload.clone(),
                    });
                    match req.tag.as_str() {
                        SUBSCRIBE_THREAD => Some(thread_event(&req, 6)),
                        DISPATCH => Some(dispatch_reply(&req)),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(reply) = reply
                && !send(&mut ws, &reply).await
            {
                return;
            }
        }
    }
}

async fn wait_for_status(
    events: &mut mpsc::Receiver<ClientEvent>,
    want: impl Fn(&ConnectionStatus) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Some(ClientEvent::Status(status))) if want(&status) => return true,
            Ok(None) => return false,
            _ => {}
        }
    }
    false
}

/// Waits for the thread event at `sequence` on `thread_id`.
async fn wait_for_thread_sequence(
    events: &mut mpsc::Receiver<ClientEvent>,
    thread_id: &str,
    sequence: i64,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Some(ClientEvent::Thread {
                thread_id: id,
                item: Item::Event(event),
                ..
            })) if id == thread_id && event.sequence == sequence => return true,
            Ok(Some(ClientEvent::Thread {
                thread_id: id,
                item: Item::Event2(event),
                ..
            })) if id == thread_id && event.sequence == sequence => return true,
            Ok(None) => return false,
            _ => {}
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn recovers_sends_and_thread_after_server_restart() -> Result<(), Box<dyn std::error::Error>>
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(fake_server(listener, seen_tx));

    let config = ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}"))?,
        credential: Credential::Bearer("test-bearer".to_owned()),
    };
    let (conn, mut events) = Connection::start_with_options(
        config,
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "the client connects"
    );

    // The open thread loads.
    conn.subscribe_thread("thread-1");
    assert!(
        wait_for_thread_sequence(&mut events, "thread-1", 5).await,
        "the thread loads before the restart"
    );

    // A send goes out; the server drops the socket before it answers.
    let first = {
        let conn = conn.clone();
        tokio::spawn(async move {
            conn.call_json(
                DISPATCH,
                json!({ "type": "message.dispatch", "commandId": "cmd-in-flight" }),
            )
            .await
        })
    };
    assert!(
        wait_for_status(&mut events, |s| matches!(
            s,
            ConnectionStatus::Reconnecting { .. }
        ))
        .await,
        "the client notices the server is gone"
    );

    // A send while the server is away waits for it.
    let queued = {
        let conn = conn.clone();
        tokio::spawn(async move {
            conn.call_json(
                DISPATCH,
                json!({ "type": "message.dispatch", "commandId": "cmd-queued" }),
            )
            .await
        })
    };

    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "the client reconnects by itself once the server is back"
    );

    let first = tokio::time::timeout(Duration::from_secs(20), first).await??;
    assert_eq!(
        first?["commandId"],
        json!("cmd-in-flight"),
        "the send in flight when the server went down is resent and succeeds"
    );
    let queued = tokio::time::timeout(Duration::from_secs(20), queued).await??;
    assert_eq!(
        queued?["commandId"],
        json!("cmd-queued"),
        "the send made while the server was away succeeds"
    );

    // The open thread resumes from its cursor and loads what is new.
    assert!(
        wait_for_thread_sequence(&mut events, "thread-1", 6).await,
        "the thread loads again after the restart"
    );

    // A send after the restart works like any other.
    let after = conn
        .call_json(
            DISPATCH,
            json!({ "type": "message.dispatch", "commandId": "cmd-after" }),
        )
        .await?;
    assert_eq!(after["commandId"], json!("cmd-after"), "a later send works");

    let mut session2 = Vec::new();
    while let Ok(Seen::Request {
        session,
        tag,
        payload,
    }) = seen_rx.try_recv()
    {
        if session == 2 {
            session2.push((tag, payload));
        }
    }
    let resubscribe = session2
        .iter()
        .find(|(tag, payload)| tag == SUBSCRIBE_THREAD && payload["threadId"] == "thread-1")
        .ok_or("thread-1 is resubscribed on the new session")?;
    assert_eq!(
        resubscribe.1["afterSequence"],
        json!(5),
        "the resubscribe asks only for what changed since the cursor"
    );
    let first_dispatch = session2
        .iter()
        .position(|(tag, _)| tag == DISPATCH)
        .ok_or("the sends reach the new session")?;
    let first_subscribe = session2
        .iter()
        .position(|(tag, _)| tag == SUBSCRIBE_THREAD)
        .ok_or("the thread reaches the new session")?;
    assert!(
        first_dispatch < first_subscribe,
        "waiting sends go out before the resubscribes"
    );
    let resent = session2
        .iter()
        .filter(|(tag, payload)| tag == DISPATCH && payload["commandId"] == "cmd-in-flight")
        .count();
    assert_eq!(
        resent, 1,
        "the send in flight is resent once, with its commandId"
    );

    conn.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    Ok(())
}

/// A call that is not known to be safe to repeat still fails when its session drops: the server
/// may have done its work already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn fails_a_call_that_is_unsafe_to_repeat_when_the_session_drops()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                continue;
            };
            if frames
                .iter()
                .any(|f| matches!(f, FromClient::Request(r) if r.tag == "test.mutate"))
            {
                return;
            }
        }
    });

    let config = ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}"))?,
        credential: Credential::Bearer("test-bearer".to_owned()),
    };
    let (conn, mut events) = Connection::start_with_options(
        config,
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "the client connects"
    );
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        conn.call_json("test.mutate", json!({})),
    )
    .await?;
    assert!(
        matches!(result, Err(ClientError::Connection(_))),
        "an unsafe call fails with the connection error, got {result:?}"
    );
    conn.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    Ok(())
}

/// Failure (6) end-to-end over WebSocket: malformed seq 21 followed by valid seq 24 on a plain
/// thread stream does NOT advance the cursor to 24; reconnect requests a fresh authoritative
/// snapshot and recovers the completion. Also verifies `refresh_thread` requests a fresh snapshot
/// and an in-flight `runtime-request.respond` keeps the same-ID idempotent retry contract across
/// session loss (retrying once with the exact same `commandId`, never a new ID).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn malformed_seq_reconnect_recovers_snapshot_and_keeps_same_id_retry()
-> Result<(), Box<dyn std::error::Error>> {
    use conn_state_testkit::{SyntheticThread, synthetic_thread_snapshot_json};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();

    let snapshot_at = |seq: i64| -> Value {
        let mut snap: Value =
            serde_json::from_str(&synthetic_thread_snapshot_json(SyntheticThread {
                turns: 1,
                commands_per_turn: 0,
                command_output_bytes: 0,
                assistant_bytes: 20,
            }))
            .unwrap_or_else(|e| panic!("{e}"));
        snap["snapshotSequence"] = json!(seq);
        snap["projection"]["thread"]["id"] = json!("thread-malformed");
        snap
    };

    let server = tokio::spawn(async move {
        // Session 1: sends snapshot(20), malformed seq 21, valid seq 24, then drops on dispatch.
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        'session1: while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                continue;
            };
            for frame in frames {
                let FromClient::Request(req) = frame else {
                    continue;
                };
                let _ = seen_tx.send(Seen::Request {
                    session: 1,
                    tag: req.tag.clone(),
                    payload: req.payload.clone(),
                });
                match req.tag.as_str() {
                    SUBSCRIBE_THREAD => {
                        let chunk = FromServer::Chunk {
                            request_id: req.id,
                            values: vec![
                                snapshot_at(20),
                                json!({ "kind": "event", "sequence": "malformed-21" }),
                                json!({
                                    "kind": "event",
                                    "sequence": 24,
                                    "event": { "type": "custom.noop", "payload": null }
                                }),
                                json!({ "kind": "synchronized" }),
                            ],
                        };
                        if !send(&mut ws, &chunk).await {
                            return;
                        }
                    }
                    DISPATCH => break 'session1,
                    _ => {}
                }
            }
        }
        drop(ws);

        // Session 2: answers fresh subscribeThread with snapshot(24) and refresh_thread with snapshot(25).
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        let mut sub_calls = 0_i64;
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                continue;
            };
            for frame in frames {
                let reply = match frame {
                    FromClient::Ping => Some(FromServer::Pong),
                    FromClient::Request(req) => {
                        let _ = seen_tx.send(Seen::Request {
                            session: 2,
                            tag: req.tag.clone(),
                            payload: req.payload.clone(),
                        });
                        match req.tag.as_str() {
                            SUBSCRIBE_THREAD => {
                                sub_calls += 1;
                                Some(FromServer::Chunk {
                                    request_id: req.id,
                                    values: vec![
                                        snapshot_at(23 + sub_calls),
                                        json!({ "kind": "synchronized" }),
                                    ],
                                })
                            }
                            DISPATCH => Some(dispatch_reply(&req)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(reply) = reply
                    && !send(&mut ws, &reply).await
                {
                    return;
                }
            }
        }
    });

    let config = ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}"))?,
        credential: Credential::Bearer("test-bearer".to_owned()),
    };
    let (conn, mut events) = Connection::start_with_options(
        config,
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "client connects on session 1"
    );

    conn.subscribe_thread("thread-malformed");
    assert!(
        wait_for_thread_sequence(&mut events, "thread-malformed", 24).await,
        "valid seq 24 arrives after malformed seq 21"
    );

    // Send an answer command while session 1 drops -> retried on session 2 with the exact same
    // commandId (idempotent server contract), never generating a new commandId.
    let answer_res = tokio::time::timeout(
        Duration::from_secs(10),
        conn.call_json(
            DISPATCH,
            json!({
                "type": "runtime-request.respond",
                "commandId": "cmd-answer-same-id",
                "threadId": "thread-malformed",
                "requestId": "req-q-1",
                "answers": { "q1": "choice-a" }
            }),
        ),
    )
    .await??;
    assert_eq!(
        answer_res["commandId"],
        json!("cmd-answer-same-id"),
        "in-flight question answer retries with the exact same commandId across session loss"
    );

    // Wait for the fresh authoritative snapshot (seq 24) on session 2.
    let mut saw_snap_24 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ClientEvent::Thread {
            thread_id,
            item: Item::Snapshot(snap),
            ..
        })) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            && thread_id == "thread-malformed"
            && snap.snapshot_sequence == 24
        {
            saw_snap_24 = true;
            break;
        }
    }
    assert!(
        saw_snap_24,
        "reconnect must deliver authoritative snapshot after malformed seq 21"
    );

    // Targeted `refresh_thread` also requests a fresh snapshot (seq 25) without `afterSequence`.
    conn.refresh_thread("thread-malformed");
    let mut saw_snap_25 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ClientEvent::Thread {
            thread_id,
            item: Item::Snapshot(snap),
            ..
        })) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            && thread_id == "thread-malformed"
            && snap.snapshot_sequence == 25
        {
            saw_snap_25 = true;
            break;
        }
    }
    assert!(
        saw_snap_25,
        "refresh_thread must deliver fresh authoritative snapshot"
    );

    let mut session2 = Vec::new();
    while let Ok(Seen::Request {
        session,
        tag,
        payload,
    }) = seen_rx.try_recv()
    {
        if session == 2 {
            session2.push((tag, payload));
        }
    }
    let subs: Vec<&Value> = session2
        .iter()
        .filter(|(tag, payload)| {
            tag == SUBSCRIBE_THREAD && payload["threadId"] == "thread-malformed"
        })
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(
        subs.len(),
        2,
        "expected reconnect subscribe + explicit refresh subscribe, got {subs:?}"
    );
    assert!(
        subs[0].get("afterSequence").is_none(),
        "reconnect after malformed seq 21 must omit afterSequence instead of resuming at 24: {:?}",
        subs[0]
    );
    assert!(
        subs[1].get("afterSequence").is_none(),
        "refresh_thread must omit afterSequence: {:?}",
        subs[1]
    );
    let dispatches: Vec<&Value> = session2
        .iter()
        .filter(|(tag, _)| tag == DISPATCH)
        .map(|(_, payload)| payload)
        .collect();
    assert_eq!(
        dispatches.len(),
        1,
        "expected exactly one same-ID retry dispatch on session 2, got {dispatches:?}"
    );
    assert_eq!(
        dispatches[0]["commandId"],
        json!("cmd-answer-same-id"),
        "retried dispatch must reuse the original commandId, got {:?}",
        dispatches[0]
    );

    conn.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    Ok(())
}

/// Store-owned streams preserve their last committed cursor (`changesAfterSequence`) across a
/// generic decode error and reconnect, so shared client recovery does not defeat the store cursor
/// or wipe older cached history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn store_owned_malformed_seq_preserves_committed_cursor_on_reconnect()
-> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();

    let server = tokio::spawn(async move {
        // Session 1: sends malformed seq 21 + valid seq 24, then drops the socket.
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                continue;
            };
            for frame in frames {
                let FromClient::Request(req) = frame else {
                    continue;
                };
                let _ = seen_tx.send(Seen::Request {
                    session: 1,
                    tag: req.tag.clone(),
                    payload: req.payload.clone(),
                });
                if req.tag == SUBSCRIBE_THREAD {
                    let chunk = FromServer::Chunk {
                        request_id: req.id,
                        values: vec![
                            json!({ "kind": "event", "sequence": "malformed-21" }),
                            json!({
                                "kind": "event",
                                "sequence": 24,
                                "event": { "type": "custom.noop", "payload": null }
                            }),
                            json!({ "kind": "synchronized" }),
                        ],
                    };
                    let _ = send(&mut ws, &chunk).await;
                    break;
                }
            }
            break;
        }
        drop(ws);

        // Session 2: answers reconnect subscribeThread with synchronized.
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            return;
        };
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let Ok(frames) = conn_ws::decode_client_message(&text) else {
                continue;
            };
            for frame in frames {
                let reply = match frame {
                    FromClient::Ping => Some(FromServer::Pong),
                    FromClient::Request(req) => {
                        let _ = seen_tx.send(Seen::Request {
                            session: 2,
                            tag: req.tag.clone(),
                            payload: req.payload.clone(),
                        });
                        if req.tag == SUBSCRIBE_THREAD {
                            Some(FromServer::Chunk {
                                request_id: req.id,
                                values: vec![json!({ "kind": "synchronized" })],
                            })
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(reply) = reply
                    && !send(&mut ws, &reply).await
                {
                    return;
                }
            }
        }
    });

    let config = ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}"))?,
        credential: Credential::Bearer("test-bearer".to_owned()),
    };
    let (conn, mut events) = Connection::start_with_options(
        config,
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "client connects on session 1"
    );

    conn.subscribe_thread_from("thread-store", Some(20), 0, 1);

    let mut saw_stale = false;
    let mut saw_reconnect_sync = false;
    let mut reconnected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !(saw_stale && saw_reconnect_sync) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            match ev {
                ClientEvent::ThreadStale {
                    thread_id,
                    generation: Some(1),
                } if thread_id == "thread-store" => {
                    saw_stale = true;
                }
                ClientEvent::Status(ConnectionStatus::Connected) => {
                    reconnected = true;
                }
                ClientEvent::Thread {
                    thread_id,
                    item: Item::Synchronized(_),
                    generation: Some(1),
                } if thread_id == "thread-store" && reconnected => {
                    saw_reconnect_sync = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_stale, "ThreadStale emitted on decode error");
    assert!(
        saw_reconnect_sync,
        "store-owned stream reconnected and synchronized"
    );

    let mut session2_subs = Vec::new();
    while let Ok(Seen::Request {
        session,
        tag,
        payload,
    }) = seen_rx.try_recv()
    {
        if session == 2 && tag == SUBSCRIBE_THREAD && payload["threadId"] == "thread-store" {
            session2_subs.push(payload);
        }
    }
    assert_eq!(
        session2_subs.len(),
        1,
        "expected one store-owned reconnect subscribe, got {session2_subs:?}"
    );
    assert_eq!(
        session2_subs[0].get("changesAfterSequence"),
        Some(&json!(20)),
        "store-owned reconnect must keep committed cursor 20 instead of forcing snapshot wipe: {:?}",
        session2_subs[0]
    );

    conn.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    Ok(())
}

#[path = "support/conn_server.rs"]
mod conn_server;

/// With Orbit's options (`stop_on_auth_rejection`), on Tokio's paused clock: a dropped socket, a
/// server that is still down (`503`) and a graceful restart (`1012`) are all retried by
/// themselves, and the send in flight across them is answered on the session that comes back.
#[tokio::test(start_paused = true)]
async fn orbit_sessions_recover_from_drops_and_restarts() {
    use conn_server::{ConnServer, SERVICE_RESTART, Visit};

    let conn_server = ConnServer::start([
        Visit::DropOnRequest,
        Visit::Refuse(503, "conn_server.starting"),
        SERVICE_RESTART,
        Visit::Serve,
    ])
    .await;
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: conn_server.url.clone(),
            credential: Credential::Bearer("test-bearer".to_owned()),
        },
        &tokio::runtime::Handle::current(),
        StartOptions {
            stop_on_auth_rejection: true,
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    assert!(
        wait_for_status(&mut events, |s| matches!(s, ConnectionStatus::Connected)).await,
        "the client connects"
    );
    let reply = conn
        .call_json(
            DISPATCH,
            json!({ "type": "message.dispatch", "commandId": "cmd-across-restarts" }),
        )
        .await;
    assert!(
        reply.is_ok(),
        "the send survives a drop, a refused retry and a restart: {reply:?}"
    );
    assert!(!conn.auth_rejected(), "none of these is a rejection");
    assert_eq!(conn_server.visits(), 4, "one connection per scripted visit");
    assert_eq!(conn_server.answered(), 1);
    conn.close();
}
