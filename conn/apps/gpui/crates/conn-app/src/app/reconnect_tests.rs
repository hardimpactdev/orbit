//! The primary server restarts under a running app: the app reconnects by itself, a message sent
//! while the server was away goes through, the open thread loads again, and the engine's kept
//! threads resume from their cursors instead of all asking for a full snapshot again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use conn_client::{ConnectionStatus, Credential, ServerConfig};
use conn_state_testkit::{SyntheticThread, synthetic_thread_snapshot_json};
use conn_ws::{Exit, FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt, StreamExt};
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::ConnMacApp;
use crate::live::RT;
use crate::ui_tests::{labelled, mount_app_with_server, render_twice, sidebar_rows};

pub(super) const OPEN: &str = "thread-open";
const WATCHED: [&str; 3] = [OPEN, "thread-a", "thread-b"];

/// One request the fake server saw, and the session (1 = before the restart) it came on.
#[derive(Clone, Debug)]
struct Seen {
    session: u8,
    tag: String,
    payload: Value,
}

struct FakeServer {
    url: url::Url,
    seen: std::sync::mpsc::Receiver<Seen>,
    /// While set, the server is "restarting": every socket is accepted and dropped at once.
    down: Arc<AtomicBool>,
    /// Bumping it drops every open session.
    restart: tokio::sync::watch::Sender<u64>,
}

fn thread_json(id: &str) -> Value {
    json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": "proj-restart",
        "title": format!("Thread {id}"),
        "providerInstanceId": "claude-default",
        "modelSelection": { "provider": "claude", "model": "claude-sonnet-4-6" },
        "runtimeMode": "auto-accept-edits",
        "interactionMode": "default",
        "branch": "main",
        "worktreePath": null,
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": id },
        "forkedFrom": null,
        "activeProviderThreadId": null,
        "latestRunId": "run-1",
        "activeRunId": null,
        "activityRunStatus": null,
        "status": "completed",
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": "2026-11-26T22:00:00.000Z",
        "hasActionableProposedPlan": false,
        "itemCount": 2,
        "visibleItemCount": 2,
        "pinnedAt": null,
        "pinOrderKey": null,
        "settledOverride": null,
        "settledAt": null,
        "archivedAt": null,
        "lastVisitedAt": "2026-11-26T22:00:00.000Z",
        "createdAt": "2026-11-26T21:00:00.000Z",
        "updatedAt": "2026-11-26T22:00:00.000Z",
    })
}

pub(super) fn shell_snapshot() -> Value {
    json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": 10,
            "projects": [{
                "id": "proj-restart", "title": "restart", "workspaceRoot": "/tmp/restart",
                "defaultModelSelection": null, "scripts": [],
                "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-26T22:00:00.000Z"
            }],
            "threads": WATCHED.iter().map(|id| thread_json(id)).collect::<Vec<_>>(),
            "archivedThreads": []
        }
    })
}

/// A thread snapshot at `sequence` with `turns` user turns.
pub(super) fn thread_snapshot(id: &str, sequence: i64, turns: usize) -> Value {
    let mut snapshot: Value =
        serde_json::from_str(&synthetic_thread_snapshot_json(SyntheticThread {
            turns,
            commands_per_turn: 0,
            command_output_bytes: 0,
            assistant_bytes: 40,
        }))
        .expect("synthetic snapshot");
    snapshot["snapshotSequence"] = json!(sequence);
    snapshot["projection"]["thread"]["id"] = json!(id);
    snapshot
}

fn reply(request: &Request, session: u8) -> Option<FromServer> {
    let chunk = |values: Vec<Value>| FromServer::Chunk {
        request_id: request.id.clone(),
        values,
    };
    match request.tag.as_str() {
        "orchestration.subscribeShell" => Some(chunk(vec![
            shell_snapshot(),
            json!({ "kind": "synchronized" }),
        ])),
        "orchestration.subscribeThread" => {
            let id = request.payload["threadId"].as_str().unwrap_or_default();
            // After the restart the open thread has a second turn.
            let turns = if session > 1 && id == OPEN { 2 } else { 1 };
            Some(chunk(vec![
                thread_snapshot(id, 20 + i64::from(session), turns),
                json!({ "kind": "synchronized" }),
            ]))
        }
        "orchestration.dispatchCommand" => Some(FromServer::Exit {
            request_id: request.id.clone(),
            exit: Exit::success(json!({ "sequence": 30 })),
        }),
        _ => None,
    }
}

fn spawn_fake_server() -> FakeServer {
    spawn_fake_server_with(reply)
}

fn spawn_fake_server_with(
    responder: impl Fn(&Request, u8) -> Option<FromServer> + Send + Sync + 'static,
) -> FakeServer {
    let responder = Arc::new(responder);
    let (seen_tx, seen) = std::sync::mpsc::channel();
    let down = Arc::new(AtomicBool::new(false));
    let (restart, restarts) = tokio::sync::watch::channel(0_u64);
    let sessions = Arc::new(AtomicU8::new(0));
    let accept_down = Arc::clone(&down);
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("address: {e}"));
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                if accept_down.load(Ordering::Acquire) {
                    drop(tcp);
                    continue;
                }
                let seen_tx = seen_tx.clone();
                let responder = Arc::clone(&responder);
                let mut restarts = restarts.clone();
                restarts.mark_unchanged();
                let sessions = Arc::clone(&sessions);
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let session = sessions.fetch_add(1, Ordering::AcqRel) + 1;
                    loop {
                        let text = tokio::select! {
                            _ = restarts.changed() => return,
                            message = ws.next() => match message {
                                Some(Ok(Message::Text(text))) => text,
                                Some(Ok(_)) => continue,
                                _ => return,
                            },
                        };
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let answer = match frame {
                                FromClient::Ping => Some(FromServer::Pong),
                                FromClient::Request(request) => {
                                    let _ = seen_tx.send(Seen {
                                        session,
                                        tag: request.tag.clone(),
                                        payload: request.payload.clone(),
                                    });
                                    responder(&request, session)
                                }
                                _ => None,
                            };
                            if let Some(answer) = answer
                                && ws
                                    .send(Message::Text(encode_server_frame(&answer).into()))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    FakeServer {
        url: url::Url::parse(&format!("http://{addr}"))
            .unwrap_or_else(|e| panic!("server URL: {e}")),
        seen,
        down,
        restart,
    }
}

/// Pumps the app until `done` holds, or fails after a while.
fn pump_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    mut done: impl FnMut(&ConnMacApp, &[Seen]) -> bool,
    seen: &mut Vec<Seen>,
    server: &FakeServer,
) {
    for _ in 0..1000 {
        // The engine brings its kept set in line on a timer.
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
        if cx.read(|cx| done(app.read(cx), seen)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting until {what}; requests seen: {seen:#?}");
}

fn subscribes<'a>(seen: &'a [Seen], session: u8, thread: &str) -> Vec<&'a Seen> {
    seen.iter()
        .filter(|s| {
            s.session == session
                && s.tag == "orchestration.subscribeThread"
                && s.payload["threadId"] == thread
        })
        .collect()
}

fn entries(app: &ConnMacApp, thread: &str) -> usize {
    app.thread(thread).map_or(0, |state| state.entries.len())
}

#[gpui_kit::test]
fn the_app_recovers_after_the_primary_server_restarts(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let server = spawn_fake_server();
    let (_window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: server.url.clone(),
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    // The engine keeps every unsettled thread, as in the live app.
    let dir = tempfile::tempdir().expect("database folder");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
        });
    });

    let mut seen = Vec::new();
    pump_until(
        cx,
        &app,
        "the shell lists the threads",
        |app, _| app.shell.find_thread(OPEN).is_some(),
        &mut seen,
        &server,
    );
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(OPEN, cx)));
    pump_until(
        cx,
        &app,
        "every kept thread has a stored cursor and the open thread loads",
        |app, seen| {
            WATCHED.iter().all(|id| {
                !subscribes(seen, 1, id).is_empty() && app.primary_engine_stored_for_test(id)
            }) && entries(app, OPEN) > 0
        },
        &mut seen,
        &server,
    );
    // Flush SQLite so every watched thread's persisted cursor commits before the server restarts.
    cx.read(|cx| app.read(cx).flush_primary_engine_for_test());
    let before = cx.read(|cx| entries(app.read(cx), OPEN));

    // The server restarts: open sessions drop, and new sockets are refused for a while.
    server.down.store(true, Ordering::Release);
    server.restart.send_modify(|generation| *generation += 1);
    pump_until(
        cx,
        &app,
        "the app notices the server is gone",
        |app, _| matches!(app.status, Some(ConnectionStatus::Reconnecting { .. })),
        &mut seen,
        &server,
    );

    // A message sent while the server is away waits for it.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.send_prompt("sent while the server restarts".into(), cx);
        });
    });
    for _ in 0..30 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    server.down.store(false, Ordering::Release);

    pump_until(
        cx,
        &app,
        "the app reconnects, the send goes through and the open thread loads again",
        |app, seen| {
            matches!(app.status, Some(ConnectionStatus::Connected))
                && seen.iter().any(|s| {
                    s.session > 1
                        && s.tag == "orchestration.dispatchCommand"
                        && s.payload
                            .to_string()
                            .contains("sent while the server restarts")
                })
                && entries(app, OPEN) > before
        },
        &mut seen,
        &server,
    );
    // Wait for the new session's shell to reach the engine and resubscribe every kept thread,
    // then pump briefly so any erroneous duplicate refresh would also be observed.
    pump_until(
        cx,
        &app,
        "every kept thread resubscribes on the new session",
        |_app, seen| {
            let max_session = seen.iter().map(|s| s.session).max().unwrap_or(0);
            max_session > 1
                && WATCHED
                    .iter()
                    .all(|id| !subscribes(seen, max_session, id).is_empty())
        },
        &mut seen,
        &server,
    );
    for _ in 0..15 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        seen.extend(server.seen.try_iter());
        std::thread::sleep(Duration::from_millis(10));
    }

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    assert_eq!(
        cx.read(|cx| chat.read(cx).error_for_test()),
        None,
        "the send shows no error"
    );
    let session = seen.iter().map(|s| s.session).max().unwrap_or(0);
    assert!(session > 1, "the app reconnected");
    for id in WATCHED {
        let resubscribes = subscribes(&seen, session, id);
        assert_eq!(
            resubscribes.len(),
            1,
            "{id} is resubscribed once after the restart, not refreshed again: {resubscribes:#?}"
        );
        assert!(
            resubscribes[0]
                .payload
                .get("changesAfterSequence")
                .is_some(),
            "{id} resumes from its cursor: {:#?}",
            resubscribes[0]
        );
    }
}

#[gpui_kit::test]
fn background_cold_parent_subagents_render_in_visible_sidebar_and_recover_across_reconnect(
    cx: &mut TestAppContext,
) {
    const COLD_PARENT: &str = "parent-cold";
    const COLD_CHILD: &str = "child-cold";

    let subagent_event = |seq: i64, status: &str| {
        json!({
            "kind": "event",
            "sequence": seq,
            "event": {
                "type": "subagent.updated",
                "id": format!("ev-subagent-{seq}"),
                "threadId": COLD_PARENT,
                "occurredAt": "2026-12-16T12:00:00Z",
                "payload": {
                    "id": "task-child-cold",
                    "threadId": COLD_PARENT,
                    "runId": "run-parent",
                    "parentNodeId": "node-1",
                    "origin": "provider_native",
                    "createdBy": "agent",
                    "driver": "codex",
                    "providerInstanceId": "codex",
                    "childThreadId": COLD_CHILD,
                    "prompt": "work",
                    "status": status,
                    "updatedAt": "2026-12-16T12:00:00Z"
                }
            }
        })
    };

    let bg_shell = || {
        let mut open = thread_json(OPEN);
        open["updatedAt"] = json!("2026-11-26T23:00:00.000Z");
        open["latestUserMessageAt"] = json!("2026-11-26T23:00:00.000Z");
        open["lastVisitedAt"] = json!("2026-11-26T23:00:00.000Z");

        let mut parent = thread_json(COLD_PARENT);
        parent["title"] = json!("Cold parent");
        parent["status"] = json!("completed");
        parent["activeRunId"] = Value::Null;
        parent["subagentCount"] = json!(0);

        let mut child = thread_json(COLD_CHILD);
        child["title"] = json!("Native Codex child");
        child["providerInstanceId"] = json!("codex");
        child["status"] = json!("idle");
        child["activeRunId"] = Value::Null;
        child["latestRunId"] = Value::Null;
        child["lineage"] = json!({
            "parentThreadId": COLD_PARENT,
            "rootThreadId": COLD_PARENT,
            "relationshipToParent": "subagent"
        });

        json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 1,
                "snapshotSequence": 10,
                "projects": [{
                    "id": "proj-restart", "title": "restart", "workspaceRoot": "/tmp/restart",
                    "defaultModelSelection": null, "scripts": [],
                    "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-26T23:00:00.000Z"
                }],
                "threads": [open, parent, child],
                "archivedThreads": []
            }
        })
    };

    cx.executor().allow_parking();
    let server = spawn_fake_server_with(move |request, session| {
        let chunk = |values: Vec<Value>| FromServer::Chunk {
            request_id: request.id.clone(),
            values,
        };
        match request.tag.as_str() {
            "orchestration.subscribeShell" => {
                Some(chunk(vec![bg_shell(), json!({ "kind": "synchronized" })]))
            }
            "orchestration.subscribeThread" => {
                let id = request.payload["threadId"].as_str().unwrap_or_default();
                if id == COLD_PARENT && session == 1 {
                    return Some(chunk(vec![
                        thread_snapshot(COLD_PARENT, 20, 1),
                        subagent_event(21, "running"),
                        json!({ "kind": "synchronized" }),
                    ]));
                }
                if id == COLD_PARENT && session > 1 {
                    return Some(chunk(vec![
                        subagent_event(22, "completed"),
                        json!({ "kind": "synchronized" }),
                    ]));
                }
                Some(chunk(vec![
                    thread_snapshot(id, 20 + i64::from(session), 1),
                    json!({ "kind": "synchronized" }),
                ]))
            }
            _ => None,
        }
    });

    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: server.url.clone(),
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("database folder: {e}"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
        });
    });

    let mut seen = Vec::new();
    pump_until(
        cx,
        &app,
        "the shell lists the open thread, cold parent, and native child",
        |app, _| {
            app.shell.find_thread(OPEN).is_some()
                && app.shell.find_thread(COLD_PARENT).is_some()
                && app.shell.find_thread(COLD_CHILD).is_some()
        },
        &mut seen,
        &server,
    );
    // Keep an unrelated thread selected for the entire test; never focus COLD_PARENT.
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(OPEN, cx)));
    pump_until(
        cx,
        &app,
        "cold parent receives its background running subagent without being focused",
        |app, seen| {
            !subscribes(seen, 1, COLD_PARENT).is_empty()
                && app.thread_subagents(COLD_PARENT).iter().any(|r| r.live())
        },
        &mut seen,
        &server,
    );
    render_twice(cx, window);

    assert_eq!(
        cx.read(|cx| app.read(cx).layout.selected_thread_id.clone()),
        Some(OPEN.to_owned()),
        "unrelated thread must stay selected"
    );
    assert!(
        cx.read(|cx| app.read(cx).thread(COLD_PARENT).is_none()),
        "background cold parent must not hold its full transcript in memory"
    );
    assert!(
        labelled(cx, window, "Working: Native Codex child"),
        "visible sidebar must show the native child as Working without selecting its parent"
    );
    assert!(
        labelled(cx, window, "Waiting: Cold parent"),
        "visible sidebar must show the idle cold parent as Waiting"
    );
    assert!(
        sidebar_rows(cx, &app).iter().any(|id| id == COLD_CHILD),
        "visible sidebar rows must include the active native child"
    );

    // Flush SQLite so the parent's persisted cursor commits before the server restarts.
    cx.read(|cx| app.read(cx).flush_primary_engine_for_test());

    // Restart the server: the app reconnects, resumes COLD_PARENT from its cursor, and replays terminal cleanup.
    server.down.store(true, Ordering::Release);
    server.restart.send_modify(|generation| *generation += 1);
    pump_until(
        cx,
        &app,
        "the app notices the server restart",
        |app, _| matches!(app.status, Some(ConnectionStatus::Reconnecting { .. })),
        &mut seen,
        &server,
    );
    server.down.store(false, Ordering::Release);

    pump_until(
        cx,
        &app,
        "reconnect replays terminal subagent update on the background parent",
        |app, seen| {
            let max_session = seen.iter().map(|s| s.session).max().unwrap_or(0);
            matches!(app.status, Some(ConnectionStatus::Connected))
                && max_session > 1
                && !subscribes(seen, max_session, COLD_PARENT).is_empty()
                && app.thread_subagents(COLD_PARENT).is_empty()
        },
        &mut seen,
        &server,
    );
    render_twice(cx, window);

    let session = seen.iter().map(|s| s.session).max().unwrap_or(0);
    let resubscribes = subscribes(&seen, session, COLD_PARENT);
    assert!(
        resubscribes
            .iter()
            .any(|req| req.payload.get("changesAfterSequence").is_some()),
        "background cold parent must resume from its persisted cursor after reconnect: {resubscribes:#?}"
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).layout.selected_thread_id.clone()),
        Some(OPEN.to_owned()),
        "unrelated thread remains selected across reconnect"
    );
    assert!(
        cx.read(|cx| app.read(cx).thread(COLD_PARENT).is_none()),
        "background cold parent still does not retain its full transcript after reconnect"
    );
    assert!(
        !labelled(cx, window, "Working: Native Codex child"),
        "replayed terminal subagent must clear the visible child Working badge"
    );
    assert!(
        !labelled(cx, window, "Waiting: Cold parent"),
        "replayed terminal subagent must clear the visible parent Waiting badge"
    );
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == COLD_CHILD),
        "replayed terminal subagent must remove the child row from the visible sidebar"
    );
}
