use super::*;

type TestSocket = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

/// A registration that is neither `orbit` nor the old panel-dev instance.
const ORIGIN: &str = "https://fleet-tools.example.test:8443";
const BRIDGE: &str = "http://127.0.0.1:12345";
const ROUTE: OrbitRoute = OrbitRoute {
    project_id: 31,
    instance_id: 502,
};
const TARGET: &[u8] = br#"{"projectId":31,"instanceId":502}"#;
const SELECT: &str = "/api/desktop-nodes/select";
const PAIR: &str = "/api/desktop-nodes/pair";

fn relay() -> Relay {
    Relay::new(ORIGIN, ROUTE, BRIDGE, &NodesOverrides::default()).expect("relay")
}

/// Input now, on the real monotonic clock.
fn input(relay: &Relay) {
    let now = conn_web::monotonic_clock_ms();
    assert!(relay.user_input_at(now, now), "fresh input is recorded");
}

async fn test_session(
    reader: impl FnMut(Uuid) -> ReadFuture + Send + 'static,
) -> (
    Relay,
    TestSocket,
    tokio::task::JoinHandle<Result<(), &'static str>>,
) {
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
    let (client, server) = tokio::io::duplex(4096);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, Some(ws_config())).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let relay = relay();
    let selection = Uuid::new_v4();
    let browser = Uuid::new_v4();
    let (stop, cancelled) = oneshot::channel();
    {
        let mut state = relay.state();
        state.status = Status {
            state: Phase::Connecting,
            selection_id: Some(selection),
            browser: Some(browser),
            ..Status::default()
        };
        state.stop = Some(stop);
    }
    let task_relay = relay.clone();
    let task = tokio::spawn(async move {
        run_session(&task_relay, selection, browser, cancelled, client, reader).await
    });
    (relay, server, task)
}

async fn receive(socket: &mut TestSocket) -> Value {
    let message = socket.next().await.expect("a message").expect("ok");
    serde_json::from_str(message.to_text().expect("text")).expect("json")
}

async fn ready(relay: &Relay, socket: &mut TestSocket) {
    let desktop = Uuid::new_v4();
    socket
        .send(Message::text(
            json!({"type":"hello", "id":desktop}).to_string(),
        ))
        .await
        .expect("hello");
    assert_eq!(
        receive(socket).await,
        json!({"type":"offer", "browser":relay.status().browser})
    );
    assert_eq!(relay.status().state, Phase::Offered);
    assert_eq!(relay.status().desktop, Some(desktop));
    socket
        .send(Message::text(r#"{"type":"ready"}"#))
        .await
        .expect("ready");
    socket
        .send(Message::text(r#"{"type":"ping"}"#))
        .await
        .expect("ping");
    assert_eq!(receive(socket).await, json!({"type":"pong"}));
    assert_eq!(relay.status().state, Phase::Ready);
}

#[tokio::test(start_paused = true)]
async fn session_handshake_read_receipt_and_detach() {
    let (relay, mut socket, task) = test_session(|id| {
        Box::pin(async move {
            (
                json!({"type":"result", "id":id, "rows":[]}),
                json!({"id":id,"count":0}),
            )
        })
    })
    .await;
    ready(&relay, &mut socket).await;
    let id = Uuid::new_v4();
    socket
        .send(Message::text(json!({"type":"read", "id":id}).to_string()))
        .await
        .expect("read");
    assert_eq!(
        receive(&mut socket).await,
        json!({"type":"result", "id":id, "rows":[]})
    );
    assert_eq!(relay.status().receipt, Some(json!({"id":id, "count":0})));
    relay
        .command("/api/desktop-nodes/detach", b"{}")
        .expect("detach");
    assert_eq!(receive(&mut socket).await, json!({"type":"detach"}));
    assert_eq!(task.await.expect("task"), Ok(()));
    assert_eq!(relay.status().state, Phase::Detached);
    assert!(relay.status().receipt.is_none());
}

#[tokio::test(start_paused = true)]
async fn session_revocation_cancels_an_in_flight_read() {
    let (started, mut reads) = tokio::sync::mpsc::unbounded_channel();
    let (relay, mut socket, task) = test_session(move |id| {
        let started = started.clone();
        Box::pin(async move {
            started.send(id).expect("started");
            std::future::pending().await
        })
    })
    .await;
    ready(&relay, &mut socket).await;
    let id = Uuid::new_v4();
    socket
        .send(Message::text(json!({"type":"read", "id":id}).to_string()))
        .await
        .expect("read");
    assert_eq!(reads.recv().await, Some(id));
    relay.revoke("Panel closed");
    assert_eq!(receive(&mut socket).await, json!({"type":"detach"}));
    assert_eq!(task.await.expect("task"), Ok(()));
    assert!(relay.status().receipt.is_none());
    assert_eq!(relay.status().reason.as_deref(), Some("Panel closed"));
}

#[tokio::test(start_paused = true)]
async fn session_rejects_reads_before_ready_and_expires_without_heartbeat() {
    for offered in [false, true] {
        let (relay, mut socket, task) = test_session(|_| panic!("read before pairing")).await;
        if offered {
            socket
                .send(Message::text(
                    json!({"type":"hello", "id":Uuid::new_v4()}).to_string(),
                ))
                .await
                .expect("hello");
            assert_eq!(receive(&mut socket).await["type"], "offer");
        }
        socket
            .send(Message::text(
                json!({"type":"read", "id":Uuid::new_v4()}).to_string(),
            ))
            .await
            .expect("read");
        assert_eq!(task.await.expect("task"), Err("Invalid relay sequence"));
        assert!(relay.status().receipt.is_none());
    }
    let (relay, mut socket, task) = test_session(|_| panic!("unexpected read")).await;
    ready(&relay, &mut socket).await;
    tokio::time::advance(LEASE).await;
    assert_eq!(task.await.expect("task"), Err("Session expired"));
}

#[tokio::test(start_paused = true)]
async fn the_broker_socket_refuses_messages_over_512_bytes() {
    let (_relay, mut socket, task) = test_session(|_| panic!("unexpected read")).await;
    let oversized = format!(
        r#"{{"type":"ping","pad":"{}"}}"#,
        "x".repeat(MAX_CONTROL_BYTES)
    );
    let _ = socket.send(Message::text(oversized)).await;
    assert!(
        task.await.expect("task").is_err(),
        "the relay ends the session"
    );
}

#[test]
fn selection_consumes_input_and_revocation_invalidates_a_pending_pair() {
    let relay = relay();
    assert_eq!(relay.command(SELECT, TARGET).err().map(|e| e.0), Some(403));
    input(&relay);
    let first = relay.command(SELECT, TARGET).expect("select");
    assert_eq!(first.state, Phase::AwaitingBrowser);
    assert_eq!(
        relay.command(SELECT, TARGET).err(),
        Some((403, "Select a target in the panel")),
        "one input, one selection"
    );
    input(&relay);
    let second = relay.command(SELECT, TARGET).expect("select again");
    assert_ne!(first.selection_id, second.selection_id);
    let pair = |selection: Option<Uuid>| {
        serde_json::to_vec(&json!({"selectionId":selection,"browserId":Uuid::new_v4()}))
            .expect("json")
    };
    let stale = relay.command(PAIR, &pair(first.selection_id));
    assert_eq!(stale.err().map(|e| e.0), Some(409));
    relay.revoke("Panel context changed");
    assert!(!relay.update(second.selection_id.expect("id"), |s| s.state = Phase::Ready));
    assert_eq!(
        relay
            .command(PAIR, &pair(second.selection_id))
            .err()
            .map(|e| e.0),
        Some(409)
    );
    assert_eq!(relay.status().state, Phase::Detached);
    // A revocation also forgets input that was not used yet.
    input(&relay);
    relay.revoke("Panel navigated");
    assert_eq!(relay.command(SELECT, TARGET).err().map(|e| e.0), Some(403));
    for bad in [
        br#"{"projectId":89,"instanceId":4197}"#.as_slice(),
        br#"{"projectId":31,"instanceId":503}"#.as_slice(),
        br#"{"projectId":32,"instanceId":502}"#.as_slice(),
        br#"{"projectId":31,"instanceId":502,"url":"wss://other.invalid/__conn/nodes-v1"}"#
            .as_slice(),
        br#"{"projectId":31,"instanceId":502,"endpoint":"wss://other.invalid"}"#.as_slice(),
        br#"{"projectId":31,"instanceId":502,"origin":"https://other.invalid"}"#.as_slice(),
        br#"{"projectId":"31","instanceId":502}"#.as_slice(),
        br#"{"instanceId":502}"#.as_slice(),
    ] {
        input(&relay);
        assert_eq!(relay.command(SELECT, bad).err().map(|e| e.0), Some(400));
    }
}

#[test]
fn a_delayed_notice_keeps_the_input_time_and_never_restarts_the_window() {
    let relay = relay();
    let input_ms = 1_000_000;
    // Input 4.9 s before its notice arrives: recorded, with its own time.
    assert!(relay.user_input_at(input_ms, input_ms + 4_900));
    // 200 ms later the window has closed, measured from the input, not from the notice.
    assert_eq!(
        relay.command_at(SELECT, TARGET, input_ms + 5_100).err(),
        Some((403, "Select a target in the panel"))
    );
    // Stale or future input is never recorded.
    assert!(!relay.user_input_at(input_ms, input_ms + GESTURE_WINDOW_MS));
    assert!(!relay.user_input_at(input_ms + 1, input_ms));
    assert_eq!(
        relay
            .command_at(SELECT, TARGET, input_ms)
            .err()
            .map(|e| e.0),
        Some(403)
    );
    // Fresh input, used within the window, works once.
    assert!(relay.user_input_at(input_ms, input_ms + 10));
    assert!(relay.command_at(SELECT, TARGET, input_ms + 4_999).is_ok());
    assert_eq!(
        relay
            .command_at(SELECT, TARGET, input_ms + 4_999)
            .err()
            .map(|e| e.0),
        Some(403),
        "single use"
    );
    assert!(gesture_fresh(10, 10) && gesture_fresh(10, 5_009));
    assert!(!gesture_fresh(10, 5_010) && !gesture_fresh(11, 10));
}

#[tokio::test(start_paused = true)]
async fn awaiting_browser_expires_in_status_and_pair() {
    for check_status_first in [true, false] {
        let relay = relay();
        input(&relay);
        let selected = relay.command(SELECT, TARGET).expect("select");
        tokio::time::advance(PAIRING - Duration::from_millis(1)).await;
        assert_eq!(relay.status().state, Phase::AwaitingBrowser);
        tokio::time::advance(Duration::from_millis(1)).await;
        if check_status_first {
            assert_eq!(relay.status().state, Phase::Detached);
        }
        let pair = serde_json::to_vec(&json!({
            "selectionId": selected.selection_id, "browserId": Uuid::new_v4()
        }))
        .expect("json");
        assert_eq!(
            relay.command(PAIR, &pair).err(),
            Some((409, "Selection expired or already paired"))
        );
        let expired = relay.status();
        assert_eq!(expired.state, Phase::Detached);
        assert_eq!(expired.reason.as_deref(), Some("Selection expired"));
        assert!(expired.selection_id.is_none());
        assert!(
            !relay.update(selected.selection_id.expect("id"), |s| s.state =
                Phase::Ready)
        );
    }
}

#[test]
fn the_endpoint_derives_only_from_the_registered_origin() {
    assert_eq!(
        relay().endpoint(),
        "wss://fleet-tools.example.test:8443/__conn/nodes-v1"
    );
    for (origin, endpoint) in [
        (
            "https://tools.example.test",
            "wss://tools.example.test/__conn/nodes-v1",
        ),
        (
            "http://127.0.0.1:5173",
            "ws://127.0.0.1:5173/__conn/nodes-v1",
        ),
        (
            "http://localhost:4000",
            "ws://localhost:4000/__conn/nodes-v1",
        ),
    ] {
        assert_eq!(endpoint_for(origin).as_deref(), Some(endpoint), "{origin}");
    }
    for origin in [
        "",
        "null",
        "http://tools.example.test",
        "https://tools.example.test/",
        "https://tools.example.test/other",
        "https://tools.example.test?u=wss://evil.test",
        "https://user@tools.example.test",
        "https://tools.example.test:443",
        "wss://tools.example.test",
        "ftp://tools.example.test",
    ] {
        assert_eq!(endpoint_for(origin), None, "{origin}");
        assert!(
            Relay::new(origin, ROUTE, BRIDGE, &NodesOverrides::default()).is_none(),
            "{origin}"
        );
    }
    // Never the bridge's own origin, never a route that is not positive.
    assert!(Relay::new(BRIDGE, ROUTE, BRIDGE, &NodesOverrides::default()).is_none());
    let zero = OrbitRoute {
        project_id: 0,
        instance_id: 502,
    };
    assert!(Relay::new(ORIGIN, zero, BRIDGE, &NodesOverrides::default()).is_none());
    assert!(relay().serves(ORIGIN, ROUTE, BRIDGE));
    assert!(!relay().serves("https://other.test", ROUTE, BRIDGE));
    assert!(!relay().serves(ORIGIN, ROUTE, "http://127.0.0.1:1"));
}

#[test]
fn only_the_registration_route_is_selectable() {
    let other = Relay::new(
        "https://other.example.test",
        OrbitRoute {
            project_id: 7,
            instance_id: 8,
        },
        BRIDGE,
        &NodesOverrides::default(),
    )
    .expect("relay");
    input(&other);
    assert_eq!(
        other.command(SELECT, TARGET).err(),
        Some((400, "Unsupported target"))
    );
    input(&other);
    let selected = other
        .command(SELECT, br#"{"projectId":7,"instanceId":8}"#)
        .expect("select");
    assert_eq!(selected.state, Phase::AwaitingBrowser);
    assert_eq!(other.endpoint(), "wss://other.example.test/__conn/nodes-v1");
}

#[test]
fn display_rows_enforces_row_and_utf16_field_bounds() {
    let row = json!({"name":"node", "agent":{"state":"active"}});
    assert_eq!(
        display_rows(&json!({"data": vec![row.clone(); 2048]}).to_string())
            .expect("rows")
            .len(),
        2048
    );
    assert!(display_rows(&json!({"data": vec![row; 2049]}).to_string()).is_none());
    for field in ["name", "status"] {
        for (value, valid) in [
            ("a".repeat(256), true),
            ("a".repeat(257), false),
            ("😀".repeat(128), true),
            ("😀".repeat(129), false),
            (String::new(), false),
        ] {
            let mut row = json!({"name":"node", "status":"active"});
            row[field] = json!(value);
            assert_eq!(
                display_rows(&json!({"data":[row]}).to_string()).is_some(),
                valid
            );
        }
    }
    for invalid in [
        "null",
        "{broken",
        r#"{"data":{}}"#,
        r#"{"data":[null]}"#,
        r#"{"data":[{"name":"node","agent":{"state":""},"status":"active"}]}"#,
    ] {
        assert!(display_rows(invalid).is_none());
    }
}

#[test]
fn only_the_ordered_display_fields_are_projected() {
    let rows = display_rows(
        r#"{"data":[{"name":"b","agent":{"state":"active"},"unrelated":42},{"name":"a","status":"offline"}]}"#,
    )
    .expect("rows");
    assert_eq!(
        serde_json::to_string(&rows).expect("json"),
        r#"[{"name":"b","state":"active"},{"name":"a","state":"offline"}]"#
    );
    assert!(display_rows(r#"{"data":[{"name":"missing state"}]}"#).is_none());
    assert!(display_rows(r#"{"data":[]}"#).expect("rows").is_empty());
}
