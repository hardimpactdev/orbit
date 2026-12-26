//! End-to-end synthetic GPUI tests for Desktop pending-question recovery:
//! - (1) Stale Skip returning OK with no delta reconciles from authoritative status (and does
//!   not treat OK alone as proof of settlement when the server still reports pending).
//! - (2) Stale Answer rejected as closed reconciles and clears the stale card (while a genuine
//!   rejection on a still-pending request keeps the card unlocked with its error and drafts).
//! - (3, 4) Cancelled runtime request with no matching timeline completion clears the waiting row
//!   and reveals a newer question immediately and across reconnect, with or without ACK.
//! - (5) Plain fallback `subscribeThread` stream ending with an error recovers automatically via
//!   bounded backoff without manual reconnect, and stops retrying a permanently failing server.
//! - Preserved baseline: normal/delayed/absent ACK with complete stream updates, lost-ACK
//!   reconciliation without duplicate command IDs, and real pending question staying usable on
//!   run end.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use conn_client::{Credential, ServerConfig};
use conn_ws::{Exit, FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt, StreamExt};
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::ConnMacApp;
use super::question_recovery::STREAM_ERROR_RETRY_DELAYS_FOR_TEST;
use super::reconnect_tests::{OPEN, shell_snapshot, thread_snapshot};
use crate::live::RT;
use crate::ui_tests::mount_app_with_server;

const Q1_ITEM: &str = "item-synth-q1";
const Q1_REQ: &str = "req-synth-q1";
const Q2_ITEM: &str = "item-synth-q2";
const Q2_REQ: &str = "req-synth-q2";
const RUN_ID: &str = "run-synth-1";

#[derive(Clone, Debug)]
struct SeenRequest {
    tag: String,
    payload: Value,
}

fn runtime_request_json(request_id: &str, status: &str, message_mode: bool) -> Value {
    let capability = if message_mode {
        json!({ "type": "message" })
    } else {
        json!({
            "type": "live",
            "providerSessionId": "sess-synth-1",
            "supportsFeedback": false
        })
    };
    json!({
        "id": request_id,
        "nodeId": format!("node:{request_id}"),
        "providerTurnId": null,
        "nativeRequestRef": null,
        "kind": "user_input",
        "status": status,
        "responseCapability": capability,
        "createdAt": "2026-11-26T22:00:01.000Z",
        "resolvedAt": if status == "pending" { Value::Null } else { json!("2026-11-26T22:00:05.000Z") },
    })
}

fn thread_event_json(sequence: i64, kind: &str, run_id: Option<&str>, payload: Value) -> Value {
    json!({
        "kind": "event",
        "sequence": sequence,
        "event": {
            "id": format!("event:synth:{sequence}"),
            "threadId": OPEN,
            "runId": run_id,
            "occurredAt": "2026-11-26T22:00:05.000Z",
            "type": kind,
            "payload": payload,
        }
    })
}

fn question_item_json(item_id: &str, request_id: &str, ordinal: i64, status: &str) -> Value {
    json!({
        "id": item_id,
        "threadId": OPEN,
        "runId": RUN_ID,
        "nodeId": format!("node:{request_id}"),
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": status,
        "title": null,
        "startedAt": "2026-11-26T22:00:01.000Z",
        "completedAt": null,
        "updatedAt": "2026-11-26T22:00:01.000Z",
        "type": "user_input_request",
        "requestId": request_id,
        "responseMode": "message",
        "questions": [{
            "id": "q-opt",
            "header": "Choice",
            "question": "Pick a synthetic option",
            "allowCustomAnswer": true,
            "options": [
                { "label": "Alpha", "description": "Synthetic alpha" },
                { "label": "Beta", "description": "Synthetic beta" }
            ]
        }]
    })
}

fn snapshot_with_questions(sequence: i64, requests: Vec<Value>, items: Vec<Value>) -> Value {
    let mut snap = thread_snapshot(OPEN, sequence, 1);
    snap["projection"]["runtimeRequests"] = json!(requests);
    if let Some(rows) = snap["projection"]["visibleTurnItems"].as_array_mut() {
        let base_pos = rows.len() + 1;
        for (offset, item) in items.into_iter().enumerate() {
            rows.push(json!({
                "position": base_pos + offset,
                "sourceItemId": item["id"].clone(),
                "sourceThreadId": OPEN,
                "visibility": "local",
                "item": item,
            }));
        }
    }
    snap
}

struct MockServer {
    url: url::Url,
    seen: std::sync::mpsc::Receiver<SeenRequest>,
}

fn spawn_mock_server(
    handler: impl Fn(&Request) -> Vec<FromServer> + Send + Sync + 'static,
) -> MockServer {
    let handler = Arc::new(handler);
    let (seen_tx, seen) = std::sync::mpsc::channel();
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|err| panic!("bind mock server: {err}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|err| panic!("local addr: {err}"));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                let seen_tx = seen_tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let replies = match frame {
                                FromClient::Ping => vec![FromServer::Pong],
                                FromClient::Request(request) => {
                                    let _ = seen_tx.send(SeenRequest {
                                        tag: request.tag.clone(),
                                        payload: request.payload.clone(),
                                    });
                                    handler(&request)
                                }
                                _ => Vec::new(),
                            };
                            for reply in replies {
                                if ws
                                    .send(Message::Text(encode_server_frame(&reply).into()))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    MockServer {
        url: url::Url::parse(&format!("http://{addr}"))
            .unwrap_or_else(|err| panic!("mock url: {err}")),
        seen,
    }
}

fn mount_and_open(
    cx: &mut TestAppContext,
    server: &MockServer,
    seen: &mut Vec<SeenRequest>,
) -> Entity<ConnMacApp> {
    cx.executor().allow_parking();
    let (_window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: server.url.clone(),
                credential: Credential::Bearer("synthetic-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    pump_until(
        cx,
        &app,
        "shell loads",
        |app, _, _| app.shell.find_thread(OPEN).is_some(),
        seen,
        server,
    );
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(OPEN, cx)));
    app
}

/// Real wall-clock budget for one wait. Every GPUI test shares the two-worker `RT`, so loopback
/// round trips can stall for seconds under a full parallel run.
const PUMP_DEADLINE: Duration = Duration::from_secs(15);

/// Bounded stream retry state of the open thread as `(attempts, task_pending, unhealthy)`.
fn open_retry_state(app: &ConnMacApp) -> Option<(u8, bool, bool)> {
    app.thread_env(OPEN)
        .and_then(|env| app.stream_retry_state_for_test(env, OPEN))
}

/// Advances virtual time 25ms per step until `done` holds, with a real wall-clock deadline.
fn pump_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    mut done: impl FnMut(&ConnMacApp, &gpui_kit::App, &[SeenRequest]) -> bool,
    seen: &mut Vec<SeenRequest>,
    server: &MockServer,
) {
    let deadline = Instant::now() + PUMP_DEADLINE;
    loop {
        cx.executor().advance_clock(Duration::from_millis(25));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
        if cx.read(|cx| done(app.read(cx), cx, seen)) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pump_timeout(cx, app, what, seen);
}

/// Waits for real I/O and GPUI work until `done` holds without moving virtual time, so retry
/// backoff timers only fire when a test steps them explicitly.
fn pump_until_io(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    mut done: impl FnMut(&ConnMacApp, &gpui_kit::App, &[SeenRequest]) -> bool,
    seen: &mut Vec<SeenRequest>,
    server: &MockServer,
) {
    let deadline = Instant::now() + PUMP_DEADLINE;
    loop {
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
        if cx.read(|cx| done(app.read(cx), cx, seen)) {
            return;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    pump_timeout(cx, app, what, seen);
}

fn pump_timeout(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    seen: &[SeenRequest],
) -> ! {
    let retry = cx.read(|cx| open_retry_state(app.read(cx)));
    panic!(
        "timed out waiting for {what}; open thread retry state \
         (attempts, task_pending, unhealthy): {retry:?}; seen requests: {seen:#?}"
    );
}

/// Waits until subscribe attempt `attempt` has failed and its backoff retry is scheduled, then
/// steps virtual time by exactly that retry's delay so the next attempt fires.
fn step_failed_attempt(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    sub_calls: &AtomicUsize,
    attempt: u8,
    seen: &mut Vec<SeenRequest>,
    server: &MockServer,
) {
    pump_until_io(
        cx,
        app,
        &format!("subscribe attempt {attempt} fails and schedules its backoff retry"),
        |app, _, _| {
            sub_calls.load(Ordering::Acquire) == usize::from(attempt)
                && open_retry_state(app) == Some((attempt, true, true))
        },
        seen,
        server,
    );
    cx.executor()
        .advance_clock(STREAM_ERROR_RETRY_DELAYS_FOR_TEST[usize::from(attempt - 1)]);
    cx.run_until_parked();
    seen.extend(server.seen.try_iter());
}

/// Steps a permanently failing open thread through every backoff retry and waits until the 4th
/// attempt (1 initial + 3 retries) has failed and hit the retry bound.
fn step_to_retry_bound(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    sub_calls: &AtomicUsize,
    what: &str,
    seen: &mut Vec<SeenRequest>,
    server: &MockServer,
) {
    for attempt in 1..=3 {
        step_failed_attempt(cx, app, sub_calls, attempt, seen, server);
    }
    pump_until_io(
        cx,
        app,
        what,
        |app, _, _| {
            sub_calls.load(Ordering::Acquire) == 4
                && open_retry_state(app) == Some((3, false, true))
        },
        seen,
        server,
    );
}

/// Failure (1): stale Skip returns OK with no delta -> card reconciles from authoritative
/// snapshot and clears, revealing the next pending question.
#[gpui_kit::test]
fn stale_skip_ok_without_delta_reconciles_and_reveals_next_question(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            let snap = if n == 0 {
                snapshot_with_questions(
                    20,
                    vec![runtime_request_json(Q1_REQ, "pending", true)],
                    vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                )
            } else {
                // Server already finished Q1 (omitted from pending runtimeRequests) and opened Q2.
                snapshot_with_questions(
                    21,
                    vec![runtime_request_json(Q2_REQ, "pending", true)],
                    vec![
                        question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting"),
                        question_item_json(Q2_ITEM, Q2_REQ, 101, "waiting"),
                    ],
                )
            };
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![snap, json!({ "kind": "synchronized" })],
            }]
        }
        "orchestration.dispatchCommand" => {
            // Silent OK with no stream delta (matches server `thread.user-input.dismiss` on ended request).
            vec![FromServer::Exit {
                request_id: req.id.clone(),
                exit: Exit::success(json!({ "sequence": 21 })),
            }]
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 shown in request stack",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q1_ITEM}")],
        &mut seen,
        &server,
    );

    cx.update(|cx| chat.update(cx, |chat, cx| chat.dismiss_user_input_for_test(Q1_ITEM, cx)));

    pump_until(
        cx,
        &app,
        "stale Skip reconciles Q1 and reveals Q2",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q2_ITEM}")],
        &mut seen,
        &server,
    );

    let dispatches = seen
        .iter()
        .filter(|r| r.tag == "orchestration.dispatchCommand")
        .count();
    assert_eq!(dispatches, 1, "Skip must not be replayed");
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        2,
        "one initial subscribe + one targeted authoritative refresh"
    );
}

/// Success alone is never proof of settlement: if Skip returns OK with no delta and the
/// authoritative refresh still shows Q1 pending, Q1 unlocks instead of being falsely cleared.
#[gpui_kit::test]
fn skip_ok_with_still_pending_authoritative_status_unlocks_without_clearing(
    cx: &mut TestAppContext,
) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            let snap = snapshot_with_questions(
                20 + i64::try_from(n).unwrap_or(0),
                vec![runtime_request_json(Q1_REQ, "pending", true)],
                vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
            );
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![snap, json!({ "kind": "synchronized" })],
            }]
        }
        "orchestration.dispatchCommand" => vec![FromServer::Exit {
            request_id: req.id.clone(),
            exit: Exit::success(json!({ "sequence": 20 })),
        }],
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 loaded",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q1_ITEM}")],
        &mut seen,
        &server,
    );

    cx.update(|cx| chat.update(cx, |chat, cx| chat.dismiss_user_input_for_test(Q1_ITEM, cx)));
    assert_eq!(
        cx.read(|cx| chat.read(cx).user_input_responding_for_test(Q1_ITEM)),
        Some(true),
        "card locks while Skip is in flight"
    );

    pump_until(
        cx,
        &app,
        "authoritative refresh unlocks still-pending Q1",
        |_, cx, _| {
            sub_calls.load(Ordering::Acquire) >= 2
                && chat.read(cx).user_input_responding_for_test(Q1_ITEM) == Some(false)
        },
        &mut seen,
        &server,
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).request_stack_order_for_test()),
        [format!("question:{Q1_ITEM}")],
        "still-pending question must remain visible when authoritative status says pending"
    );
}

/// Failure (2): stale Answer rejected as closed reconciles from authoritative status and removes
/// the dead card immediately.
#[gpui_kit::test]
fn stale_answer_rejected_as_closed_reconciles_and_clears_card(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            let snap = if n == 0 {
                snapshot_with_questions(
                    20,
                    vec![runtime_request_json(Q1_REQ, "pending", true)],
                    vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                )
            } else {
                snapshot_with_questions(
                    21,
                    vec![runtime_request_json(Q1_REQ, "resolved", true)],
                    vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                )
            };
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![snap, json!({ "kind": "synchronized" })],
            }]
        }
        "orchestration.dispatchCommand" => vec![FromServer::Exit {
            request_id: req.id.clone(),
            exit: Exit::fail(json!({
                "message": "This request was already answered or has expired."
            })),
        }],
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 loaded",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q1_ITEM}")],
        &mut seen,
        &server,
    );

    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.answer_pending_question_for_test("synthetic-answer", cx);
        });
    });

    pump_until(
        cx,
        &app,
        "stale Answer clears Q1 after authoritative refresh",
        |_, cx, _| chat.read(cx).request_stack_order_for_test().is_empty(),
        &mut seen,
        &server,
    );
    assert_eq!(
        seen.iter()
            .filter(|r| r.tag == "orchestration.dispatchCommand")
            .count(),
        1,
        "answer must not be replayed"
    );
}

/// Absent ACK with no stream delta does not leave the user locked: after the ACK reconcile bound,
/// targeted authoritative status clears a resolved question (or unlocks a still-pending one) with
/// zero duplicate decisions or command IDs.
#[gpui_kit::test]
fn absent_ack_without_delta_reconciles_without_replaying_answer(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            let snap = if n == 0 {
                snapshot_with_questions(
                    20,
                    vec![runtime_request_json(Q1_REQ, "pending", true)],
                    vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                )
            } else {
                // Server applied the answer, but the ACK and stream delta were lost.
                snapshot_with_questions(
                    21,
                    vec![],
                    vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                )
            };
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![snap, json!({ "kind": "synchronized" })],
            }]
        }
        // Drop the ACK completely (no Exit sent).
        "orchestration.dispatchCommand" => Vec::new(),
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 loaded",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q1_ITEM}")],
        &mut seen,
        &server,
    );

    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.answer_pending_question_for_test("synthetic-answer", cx);
        });
    });

    pump_until(
        cx,
        &app,
        "absent ACK reconciles Q1 from authoritative snapshot",
        |_, cx, _| chat.read(cx).request_stack_order_for_test().is_empty(),
        &mut seen,
        &server,
    );
    assert_eq!(
        seen.iter()
            .filter(|r| r.tag == "orchestration.dispatchCommand")
            .count(),
        1,
        "absent ACK must never emit a second dispatchCommand"
    );
}

/// Failure (5): when a plain fallback `subscribeThread` stream ends with a transient error, the
/// app automatically recovers via bounded backoff without manual reconnect, and stops retrying
/// once the bound is reached on a permanently failing server.
#[gpui_kit::test]
fn plain_fallback_stream_error_recovers_automatically_and_bounds_retries(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                // Initial stream fails with a transient error after delivering Q1.
                vec![
                    FromServer::Chunk {
                        request_id: req.id.clone(),
                        values: vec![snapshot_with_questions(
                            20,
                            vec![runtime_request_json(Q1_REQ, "pending", true)],
                            vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                        )],
                    },
                    FromServer::Exit {
                        request_id: req.id.clone(),
                        exit: Exit::fail(json!({ "message": "synthetic transient stream error" })),
                    },
                ]
            } else {
                // Automatic recovery subscribe succeeds with Q1 settled and Q2 open.
                vec![FromServer::Chunk {
                    request_id: req.id.clone(),
                    values: vec![
                        snapshot_with_questions(
                            21,
                            vec![runtime_request_json(Q2_REQ, "pending", true)],
                            vec![
                                question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting"),
                                question_item_json(Q2_ITEM, Q2_REQ, 101, "waiting"),
                            ],
                        ),
                        json!({ "kind": "synchronized" }),
                    ],
                }]
            }
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());

    step_failed_attempt(cx, &app, &sub_calls, 1, &mut seen, &server);
    pump_until_io(
        cx,
        &app,
        "plain fallback recovers automatically after stream error and shows Q2",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q2_ITEM}")],
        &mut seen,
        &server,
    );
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        2,
        "stream error should recover in one backoff retry without manual reconnect"
    );
    let retry_sub = seen
        .iter()
        .filter(|r| r.tag == "orchestration.subscribeThread" && r.payload["threadId"] == OPEN)
        .nth(1)
        .unwrap_or_else(|| panic!("second subscribeThread missing"));
    assert!(
        retry_sub.payload.get("afterSequence").is_none(),
        "plain stream recovery requests fresh authoritative snapshot: {:?}",
        retry_sub.payload
    );
}

/// A genuine rejection on a still-pending question keeps the card visible, unlocked, and
/// displays the error while preserving the user's draft answer.
#[gpui_kit::test]
fn answer_rejected_while_still_pending_keeps_card_unlocked_with_error_and_draft(
    cx: &mut TestAppContext,
) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            let snap = snapshot_with_questions(
                20 + i64::try_from(n).unwrap_or(0),
                vec![runtime_request_json(Q1_REQ, "pending", true)],
                vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
            );
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![snap, json!({ "kind": "synchronized" })],
            }]
        }
        "orchestration.dispatchCommand" => vec![FromServer::Exit {
            request_id: req.id.clone(),
            exit: Exit::fail(json!({ "message": "Answer validation failed." })),
        }],
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 loaded",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q1_ITEM}")],
        &mut seen,
        &server,
    );

    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.answer_pending_question_for_test("synthetic-draft", cx);
        });
    });

    pump_until(
        cx,
        &app,
        "reconcile finishes while Q1 stays pending",
        |_, cx, _| {
            sub_calls.load(Ordering::Acquire) >= 2
                && chat.read(cx).user_input_responding_for_test(Q1_ITEM) == Some(false)
        },
        &mut seen,
        &server,
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).request_stack_order_for_test()),
        [format!("question:{Q1_ITEM}")],
        "still-pending question stays visible after validation error"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).user_input_error_for_test(Q1_ITEM)),
        Some("Answer validation failed.".to_owned()),
        "rejection error stays visible on the card"
    );
    assert!(
        cx.read(|cx| chat.read(cx).question_answer_for_test(Q1_ITEM, "q-opt"))
            .is_some_and(|draft| draft.contains("synthetic-draft")),
        "user draft is preserved after rejection"
    );
}

/// Failure (5) retry bound: a permanently failing `subscribeThread` stops after the bounded retry
/// budget (1 initial + 3 backoff retries = 4 total) and does not loop indefinitely.
#[gpui_kit::test]
fn plain_fallback_stream_error_stops_at_retry_bound(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            vec![FromServer::Exit {
                request_id: req.id.clone(),
                exit: Exit::fail(json!({ "message": "synthetic persistent stream refusal" })),
            }]
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    step_to_retry_bound(
        cx,
        &app,
        &sub_calls,
        "bounded retries reach 4 total attempts (1 initial + 3 retries)",
        &mut seen,
        &server,
    );
    // Advance well past the largest retry delay (3s) to confirm retries stop.
    for _ in 0..80 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
    }
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        4,
        "permanently failing stream must stop after the bounded retry budget"
    );
}

/// Failures (3, 4) + preserved run-end baseline in GPUI: cancelling Q1 via
/// `runtime-request.updated` without a matching `turn-item.updated` clears Q1 and reveals Q2 in
/// the request stack, and ending the run keeps the real pending Q2 usable in the stack.
#[gpui_kit::test]
fn cancelled_request_without_item_completion_reveals_next_question_and_run_end_keeps_pending_question(
    cx: &mut TestAppContext,
) {
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let mut snap = snapshot_with_questions(
                20,
                vec![runtime_request_json(Q1_REQ, "pending", true)],
                vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
            );
            let mut ended_run = snap["projection"]["runs"][0].clone();
            let run_id = ended_run["id"].as_str().unwrap_or(RUN_ID).to_owned();
            ended_run["status"] = json!("completed");
            snap["projection"]["runs"][0]["status"] = json!("running");
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![
                    snap,
                    thread_event_json(
                        21,
                        "runtime-request.updated",
                        Some(&run_id),
                        runtime_request_json(Q1_REQ, "cancelled", true),
                    ),
                    thread_event_json(
                        22,
                        "runtime-request.updated",
                        Some(&run_id),
                        runtime_request_json(Q2_REQ, "pending", true),
                    ),
                    thread_event_json(
                        23,
                        "turn-item.updated",
                        Some(&run_id),
                        question_item_json(Q2_ITEM, Q2_REQ, 101, "waiting"),
                    ),
                    thread_event_json(24, "run.updated", Some(&run_id), ended_run),
                    json!({ "kind": "synchronized" }),
                ],
            }]
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    pump_until(
        cx,
        &app,
        "Q1 cleared by cancel without item completion and Q2 remains usable after run end",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q2_ITEM}")],
        &mut seen,
        &server,
    );
}

/// Regression: if every `subscribeThread` attempt delivers `Snapshot` + `Synchronized` and then
/// immediately fails with `Exit::fail`, stream progress must not reset the retry counter into an
/// infinite loop; recovery stops after the bounded budget (1 initial + 3 retries = 4 total).
#[gpui_kit::test]
fn snapshot_synchronized_then_immediate_error_stops_at_retry_bound(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            vec![
                FromServer::Chunk {
                    request_id: req.id.clone(),
                    values: vec![
                        snapshot_with_questions(
                            20,
                            vec![runtime_request_json(Q1_REQ, "pending", true)],
                            vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                        ),
                        json!({ "kind": "synchronized" }),
                    ],
                },
                FromServer::Exit {
                    request_id: req.id.clone(),
                    exit: Exit::fail(json!({
                        "message": "synthetic immediate stream failure after synchronized"
                    })),
                },
            ]
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    step_to_retry_bound(
        cx,
        &app,
        &sub_calls,
        "snapshot+synchronized then Exit::fail reaches 4 total attempts (1 initial + 3 retries)",
        &mut seen,
        &server,
    );
    // Advance well past both the largest retry delay (3s) and the stability window (30s).
    for _ in 0..450 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
    }
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        4,
        "snapshot+synchronized followed by Exit::fail must stop after 3 retries and never loop"
    );
}

/// Plain no-engine `ThreadStale` recovers automatically via bounded refresh without skipping the
/// malformed sequence (21) when a valid later event (24) arrives in the same chunk.
#[gpui_kit::test]
fn plain_fallback_thread_stale_recovers_automatically_without_skipping_malformed_seq(
    cx: &mut TestAppContext,
) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            let n = sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                vec![FromServer::Chunk {
                    request_id: req.id.clone(),
                    values: vec![
                        snapshot_with_questions(
                            20,
                            vec![runtime_request_json(Q1_REQ, "pending", true)],
                            vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                        ),
                        // Malformed seq 21 followed by valid seq 24.
                        json!({ "kind": "event", "sequence": "bad" }),
                        thread_event_json(24, "custom.noop", None, Value::Null),
                        json!({ "kind": "synchronized" }),
                    ],
                }]
            } else {
                vec![FromServer::Chunk {
                    request_id: req.id.clone(),
                    values: vec![
                        snapshot_with_questions(
                            24,
                            vec![runtime_request_json(Q2_REQ, "pending", true)],
                            vec![
                                question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting"),
                                question_item_json(Q2_ITEM, Q2_REQ, 101, "waiting"),
                            ],
                        ),
                        json!({ "kind": "synchronized" }),
                    ],
                }]
            }
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    step_failed_attempt(cx, &app, &sub_calls, 1, &mut seen, &server);
    pump_until_io(
        cx,
        &app,
        "plain fallback ThreadStale recovers automatically and reveals Q2",
        |_, cx, _| chat.read(cx).request_stack_order_for_test() == [format!("question:{Q2_ITEM}")],
        &mut seen,
        &server,
    );
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        2,
        "plain fallback ThreadStale should recover in one automatic refresh"
    );
    let retry_sub = seen
        .iter()
        .filter(|r| r.tag == "orchestration.subscribeThread" && r.payload["threadId"] == OPEN)
        .nth(1)
        .unwrap_or_else(|| panic!("recovery subscribeThread missing"));
    assert!(
        retry_sub.payload.get("afterSequence").is_none(),
        "plain ThreadStale recovery must omit afterSequence instead of skipping malformed seq 21: {:?}",
        retry_sub.payload
    );
}

/// Plain no-engine `ThreadStale` stays strictly bounded (1 initial + 3 retries = 4 total) when
/// every refresh keeps delivering a malformed stream item.
#[gpui_kit::test]
fn plain_fallback_persistent_thread_stale_stops_at_retry_bound(cx: &mut TestAppContext) {
    let sub_calls = Arc::new(AtomicUsize::new(0));
    let sub_calls_srv = Arc::clone(&sub_calls);
    let server = spawn_mock_server(move |req| match req.tag.as_str() {
        "orchestration.subscribeShell" => vec![FromServer::Chunk {
            request_id: req.id.clone(),
            values: vec![shell_snapshot(), json!({ "kind": "synchronized" })],
        }],
        "orchestration.subscribeThread" if req.payload["threadId"] == OPEN => {
            sub_calls_srv.fetch_add(1, Ordering::AcqRel);
            vec![FromServer::Chunk {
                request_id: req.id.clone(),
                values: vec![
                    snapshot_with_questions(
                        20,
                        vec![runtime_request_json(Q1_REQ, "pending", true)],
                        vec![question_item_json(Q1_ITEM, Q1_REQ, 100, "waiting")],
                    ),
                    json!({ "kind": "event", "sequence": "bad" }),
                    thread_event_json(24, "custom.noop", None, Value::Null),
                    json!({ "kind": "synchronized" }),
                ],
            }]
        }
        _ => Vec::new(),
    });

    let mut seen = Vec::new();
    let app = mount_and_open(cx, &server, &mut seen);
    step_to_retry_bound(
        cx,
        &app,
        &sub_calls,
        "persistent plain ThreadStale reaches 4 total attempts (1 initial + 3 retries)",
        &mut seen,
        &server,
    );
    for _ in 0..450 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
    }
    assert_eq!(
        sub_calls.load(Ordering::Acquire),
        4,
        "persistent malformed items on plain fallback must stop after 3 retries and never loop"
    );
    let subs: Vec<&Value> = seen
        .iter()
        .filter(|r| r.tag == "orchestration.subscribeThread" && r.payload["threadId"] == OPEN)
        .map(|r| &r.payload)
        .collect();
    assert_eq!(subs.len(), 4, "expected exactly 4 subscribeThread requests");
    for retry in &subs[1..] {
        assert!(
            retry.get("afterSequence").is_none(),
            "plain ThreadStale retry must not advance past malformed seq 21: {retry:?}"
        );
    }
}
