//! Regression tests for Desktop late-connect device caching:
//!
//! Launches `ConnApp` with no startup server (`server: None`), connects through the real Orbit
//! fetch / held-session / `connect_orbit_target` / `connect_to_server_config` / `reset` path (no
//! `use_engine_for_test` shortcut), and verifies:
//! 1. Background sync in an unvisited primary thread and an unvisited linked thread.
//! 2. Switch and restart with network replies gated: local cached messages display from disk
//!    before any network thread reply, then the latest delta reconciles exactly once.
//! 3. Same thread ID in distinct Orbit environments stays isolated across server switches and
//!    restarts.
//! 4. Test/demo isolation (never touching live DB) and graceful plain-stream fallback when disk
//!    storage is unavailable.
//!
//! The fake servers and Gateway here are shared with the Tasks panel agent-page tests in
//! `ui_tests/linked_environments.rs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use conn_client::{ConnectionStatus, Credential, ServerConfig};
use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
use conn_desktop::orbit::{
    GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitFleet, OrbitNode,
    OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus,
};
use conn_state::TimelineEntry;
use conn_state_testkit::{SyntheticThread, synthetic_thread_snapshot_json};
use conn_ws::{FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use super::ConnApp;
use super::threads::Threads;
use crate::live::RT;
use crate::orbit_sync::{OrbitFetchResult, held_session_gateway};
use crate::ui_tests::{mount_app, mount_app_with_device_db};

pub(crate) const TOKEN: &str = "synthetic-late-connect-bearer";

#[derive(Clone, Debug)]
pub(crate) struct Seen {
    pub(crate) session: u8,
    pub(crate) tag: String,
    pub(crate) payload: Value,
}

pub(crate) struct GatedFakeServer {
    pub(crate) url: url::Url,
    pub(crate) seen: std::sync::mpsc::Receiver<Seen>,
    gate_tx: watch::Sender<bool>,
    replies_by_thread: Arc<Mutex<HashMap<String, usize>>>,
    sessions: Arc<AtomicU8>,
}

impl GatedFakeServer {
    pub(crate) fn spawn(
        gated_thread: Option<&'static str>,
        responder: impl Fn(&Request, u8) -> Option<FromServer> + Send + Sync + 'static,
    ) -> Self {
        let responder = Arc::new(responder);
        let (seen_tx, seen) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = watch::channel(true);
        let replies_by_thread = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let sessions = Arc::new(AtomicU8::new(0));
        let replies_for_accept = Arc::clone(&replies_by_thread);
        let sessions_for_accept = Arc::clone(&sessions);
        let addr = RT.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap_or_else(|e| panic!("bind loopback test server: {e}"));
            let addr = listener
                .local_addr()
                .unwrap_or_else(|e| panic!("loopback test server address: {e}"));
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let seen_tx = seen_tx.clone();
                    let responder = Arc::clone(&responder);
                    let gate_rx = gate_rx.clone();
                    let replies_by_thread = Arc::clone(&replies_for_accept);
                    let sessions_for_accept = Arc::clone(&sessions_for_accept);
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        let session = sessions_for_accept.fetch_add(1, Ordering::AcqRel) + 1;
                        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<FromServer>();
                        loop {
                            tokio::select! {
                                outgoing = out_rx.recv() => {
                                    let Some(answer) = outgoing else {
                                        return;
                                    };
                                    if ws
                                        .send(Message::Text(encode_server_frame(&answer).into()))
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                incoming = ws.next() => {
                                    let text = match incoming {
                                        Some(Ok(Message::Text(text))) => text,
                                        Some(Ok(_)) => continue,
                                        _ => return,
                                    };
                                    for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                                        match frame {
                                            FromClient::Ping => {
                                                if out_tx.send(FromServer::Pong).is_err() {
                                                    return;
                                                }
                                            }
                                            FromClient::Request(request) => {
                                                let _ = seen_tx.send(Seen {
                                                    session,
                                                    tag: request.tag.clone(),
                                                    payload: request.payload.clone(),
                                                });
                                                let is_thread_sub =
                                                    request.tag == "orchestration.subscribeThread";
                                                let thread_id = request.payload["threadId"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_owned();
                                                let should_gate = is_thread_sub
                                                    && gated_thread
                                                        .is_some_and(|target| target == thread_id);
                                                if should_gate {
                                                    let responder = Arc::clone(&responder);
                                                    let mut gate_rx = gate_rx.clone();
                                                    let out_tx = out_tx.clone();
                                                    let replies = Arc::clone(&replies_by_thread);
                                                    tokio::spawn(async move {
                                                        if gate_rx.wait_for(|open| *open).await.is_err() {
                                                            return;
                                                        }
                                                        if let Some(answer) = responder(&request, session) {
                                                            *replies
                                                                .lock()
                                                                .unwrap_or_else(PoisonError::into_inner)
                                                                .entry(thread_id)
                                                                .or_insert(0) += 1;
                                                            let _ = out_tx.send(answer);
                                                        }
                                                    });
                                                } else if let Some(answer) = responder(&request, session) {
                                                    if is_thread_sub {
                                                        *replies_by_thread
                                                            .lock()
                                                            .unwrap_or_else(PoisonError::into_inner)
                                                            .entry(thread_id)
                                                            .or_insert(0) += 1;
                                                    }
                                                    if out_tx.send(answer).is_err() {
                                                        return;
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
            });
            addr
        });
        let url = url::Url::parse(&format!("http://{addr}/"))
            .unwrap_or_else(|e| panic!("loopback test server URL: {e}"));
        Self {
            url,
            seen,
            gate_tx,
            replies_by_thread,
            sessions,
        }
    }

    pub(crate) fn set_thread_gate(&self, open: bool) {
        self.gate_tx.send_replace(open);
    }

    pub(crate) fn thread_replies_sent(&self, thread_id: &str) -> usize {
        self.replies_by_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(thread_id)
            .copied()
            .unwrap_or(0)
    }

    fn current_session(&self) -> u8 {
        self.sessions.load(Ordering::Acquire)
    }
}

struct SyntheticOrbitGateway {
    environment: String,
    target_url: String,
}

impl SyntheticOrbitGateway {
    fn new(environment: &str, target_url: &url::Url) -> Self {
        Self {
            environment: environment.to_owned(),
            target_url: target_url.to_string(),
        }
    }
}

impl GatewayTransport for SyntheticOrbitGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let expected = format!("/environments/{}/session", self.environment);
        let response =
            if request.method == GatewayMethod::Get && !request.root && request.path == expected {
                GatewayResponse {
                    status: 200,
                    body: json!({
                        "data": {
                            "environment_id": self.environment,
                            "url": self.target_url,
                            "token_type": "Bearer",
                            "access_token": TOKEN,
                            "expires_at": null,
                        }
                    })
                    .to_string(),
                }
            } else {
                GatewayResponse {
                    status: 404,
                    body: json!({
                        "error": { "code": "test.unscripted", "message": "Not scripted." }
                    })
                    .to_string(),
                }
            };
        Box::pin(async move { Ok(response) })
    }
}

pub(crate) struct GatewayGuard(String);

impl GatewayGuard {
    pub(crate) fn install(environment: &str, target_url: &url::Url) -> Self {
        let gateway = Arc::new(SyntheticOrbitGateway::new(environment, target_url));
        held_session_gateway::install(environment, gateway);
        Self(environment.to_owned())
    }
}

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        held_session_gateway::clear(&self.0);
    }
}

pub(crate) fn orbit_node_target(server_id: &str, url: &url::Url) -> OrbitServerTarget {
    OrbitServerTarget {
        server_id: server_id.to_owned(),
        label: server_id.to_owned(),
        url: url.to_string(),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: server_id.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    }
}

pub(crate) fn orbit_fetch(targets: Vec<OrbitServerTarget>, local_node: &str) -> OrbitFetchResult {
    OrbitFetchResult {
        node: OrbitNode {
            id: 1,
            name: local_node.to_owned(),
            wireguard_ip: "127.0.0.1".to_owned(),
            profile: None,
            profile_channel: None,
        },
        profiles: Vec::new(),
        settings: None,
        fleet: Some(OrbitFleet::from_targets(targets, Some(local_node))),
        project_sync: None,
        confirmed: None,
    }
}

pub(crate) fn thread_shell_json(
    project_id: &str,
    id: &str,
    title: &str,
    updated_at: &str,
) -> Value {
    json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": project_id,
        "title": title,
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
        "latestUserMessageAt": updated_at,
        "hasActionableProposedPlan": false,
        "itemCount": 2,
        "visibleItemCount": 2,
        "pinnedAt": null,
        "pinOrderKey": null,
        "settledOverride": null,
        "settledAt": null,
        "archivedAt": null,
        "lastVisitedAt": updated_at,
        "createdAt": "2026-12-01T10:00:00.000Z",
        "updatedAt": updated_at,
    })
}

pub(crate) fn shell_snapshot_json(project_id: &str, threads: Vec<Value>) -> Value {
    json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": 10,
            "projects": [{
                "id": project_id,
                "title": project_id,
                "workspaceRoot": format!("/tmp/{project_id}"),
                "defaultModelSelection": null,
                "scripts": [],
                "createdAt": "2026-12-01T09:00:00.000Z",
                "updatedAt": "2026-12-01T12:00:00.000Z"
            }],
            "threads": threads,
            "archivedThreads": []
        }
    })
}

fn assistant_item_json(thread_id: &str, item_id: &str, ordinal: usize, text: &str) -> Value {
    json!({
        "id": item_id,
        "ordinal": ordinal,
        "type": "assistant_message",
        "threadId": thread_id,
        "status": "completed",
        "updatedAt": "2026-12-01T12:00:00Z",
        "messageId": format!("msg-{item_id}"),
        "text": text,
        "streaming": false
    })
}

pub(crate) fn single_message_snapshot_json(
    thread_id: &str,
    sequence: i64,
    item_id: &str,
    ordinal: usize,
    text: &str,
) -> Value {
    let mut snapshot: Value =
        serde_json::from_str(&synthetic_thread_snapshot_json(SyntheticThread {
            turns: 1,
            commands_per_turn: 0,
            command_output_bytes: 0,
            assistant_bytes: 16,
        }))
        .unwrap_or_else(|e| panic!("decode synthetic snapshot: {e}"));
    snapshot["snapshotSequence"] = json!(sequence);
    snapshot["projection"]["thread"]["id"] = json!(thread_id);
    snapshot["projection"]["messages"] = json!([]);
    snapshot["projection"]["turnItems"] = json!([]);
    snapshot["projection"]["visibleTurnItems"] = json!([{
        "position": 0,
        "visibility": "local",
        "sourceThreadId": thread_id,
        "sourceItemId": item_id,
        "item": assistant_item_json(thread_id, item_id, ordinal, text),
    }]);
    snapshot
}

fn turn_item_event_json(
    thread_id: &str,
    sequence: i64,
    item_id: &str,
    ordinal: usize,
    text: &str,
) -> Value {
    json!({
        "kind": "event",
        "sequence": sequence,
        "event": {
            "id": format!("ev-{thread_id}-{sequence}"),
            "threadId": thread_id,
            "type": "turn-item.updated",
            "occurredAt": "2026-12-01T12:00:05Z",
            "payload": assistant_item_json(thread_id, item_id, ordinal, text),
        }
    })
}

pub(crate) fn assistant_messages(app: &ConnApp, thread_id: &str) -> Vec<String> {
    app.thread(thread_id)
        .map(|thread| {
            thread
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    TimelineEntry::Assistant { markdown, .. } => Some(markdown.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn entry_ids(app: &ConnApp, thread_id: &str) -> Vec<String> {
    app.thread(thread_id)
        .map(|thread| {
            thread
                .entries
                .iter()
                .map(|entry| entry.id().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn pump_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
    what: &str,
    mut done: impl FnMut(&ConnApp, &[Seen]) -> bool,
    seen: &mut Vec<Seen>,
    servers: &[&GatedFakeServer],
) {
    for _ in 0..1000 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        for server in servers {
            seen.extend(server.seen.try_iter());
        }
        if cx.read(|cx| done(app.read(cx), seen)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting until {what}; requests seen: {seen:#?}");
}

pub(crate) fn subscribes<'a>(seen: &'a [Seen], session: u8, thread_id: &str) -> Vec<&'a Seen> {
    seen.iter()
        .filter(|item| {
            item.session == session
                && item.tag == "orchestration.subscribeThread"
                && item.payload["threadId"] == thread_id
        })
        .collect()
}

pub(crate) fn flush_and_shutdown(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
    linked_envs: &[&str],
) {
    let primary_save = cx.update(|cx| app.update(cx, |app, _| app.save_primary_shell(true)));
    if let Some(fut) = primary_save {
        RT.block_on(fut);
    }
    cx.read(|cx| {
        let app = app.read(cx);
        app.flush_primary_engine_for_test();
        for env in linked_envs {
            app.flush_engine_for_test(env);
        }
    });
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.connection = None;
            app.reset_environment_state();
        });
    });
}

#[gpui_kit::test]
fn late_orbit_connect_syncs_unvisited_threads_and_reconciles_once_after_switch_and_restart(
    cx: &mut TestAppContext,
) {
    const PRIMARY_ENV: &str = "env-late-primary-1";
    const LINKED_ENV: &str = "env-late-linked-1";
    const OPEN_THREAD: &str = "thread-open-primary";
    const BG_THREAD: &str = "thread-unvisited-bg";
    const LINKED_BG_THREAD: &str = "thread-linked-bg";

    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let db = dir.path().join("threads.sqlite3");

    let primary_server = GatedFakeServer::spawn(Some(BG_THREAD), move |request, session| {
        let chunk = |values: Vec<Value>| FromServer::Chunk {
            request_id: request.id.clone(),
            values,
        };
        match request.tag.as_str() {
            "orchestration.subscribeShell" => Some(chunk(vec![
                shell_snapshot_json(
                    "proj-primary",
                    vec![
                        thread_shell_json(
                            "proj-primary",
                            OPEN_THREAD,
                            "Open thread",
                            "2026-12-01T12:10:00.000Z",
                        ),
                        thread_shell_json(
                            "proj-primary",
                            BG_THREAD,
                            "Background thread",
                            "2026-12-01T12:05:00.000Z",
                        ),
                    ],
                ),
                json!({ "kind": "synchronized" }),
            ])),
            "orchestration.subscribeThread" => {
                let id = request.payload["threadId"].as_str().unwrap_or_default();
                if id == BG_THREAD && session == 1 {
                    return Some(chunk(vec![
                        single_message_snapshot_json(BG_THREAD, 20, "item-bg-1", 1, "BG-LOCAL-V1"),
                        json!({ "kind": "synchronized" }),
                    ]));
                }
                if id == BG_THREAD && session > 1 {
                    if request.payload["changesAfterSequence"].as_i64() == Some(20) {
                        return Some(chunk(vec![
                            turn_item_event_json(BG_THREAD, 21, "item-bg-2", 2, "BG-LATEST-V2"),
                            json!({ "kind": "synchronized" }),
                        ]));
                    }
                    return Some(chunk(vec![
                        single_message_snapshot_json(
                            BG_THREAD,
                            21,
                            "item-bg-unexpected-full",
                            1,
                            "UNEXPECTED-FULL-SNAPSHOT",
                        ),
                        json!({ "kind": "synchronized" }),
                    ]));
                }
                Some(chunk(vec![
                    single_message_snapshot_json(
                        id,
                        15 + i64::from(session),
                        "item-open-1",
                        1,
                        "OPEN-MSG-1",
                    ),
                    json!({ "kind": "synchronized" }),
                ]))
            }
            _ => None,
        }
    });

    let linked_server = GatedFakeServer::spawn(None, move |request, _| {
        let chunk = |values: Vec<Value>| FromServer::Chunk {
            request_id: request.id.clone(),
            values,
        };
        match request.tag.as_str() {
            "orchestration.subscribeShell" => Some(chunk(vec![
                shell_snapshot_json(
                    "proj-linked",
                    vec![thread_shell_json(
                        "proj-linked",
                        LINKED_BG_THREAD,
                        "Linked background thread",
                        "2026-12-01T12:04:00.000Z",
                    )],
                ),
                json!({ "kind": "synchronized" }),
            ])),
            "orchestration.subscribeThread" => {
                let id = request.payload["threadId"].as_str().unwrap_or_default();
                Some(chunk(vec![
                    single_message_snapshot_json(id, 30, "item-linked-1", 1, "LINKED-BG-V1"),
                    json!({ "kind": "synchronized" }),
                ]))
            }
            _ => None,
        }
    });

    let _gateway = GatewayGuard::install(PRIMARY_ENV, &primary_server.url);
    let primary_env_key = primary_server.url.to_string();

    // Launch with NO startup server (matches real Desktop without server.json / active_server_id).
    let (_window1, first) = mount_app_with_device_db(cx, None, Some(db.clone()));
    cx.read(|cx| {
        let app = first.read(cx);
        assert!(
            app.connection().is_none(),
            "first launch must start without a server connection"
        );
        assert_eq!(
            app.device_db_for_test(),
            Some(db.as_path()),
            "device cache path must be initialized independently of startup connection"
        );
        assert!(
            !app.has_engine_for_test(&primary_env_key),
            "no engine opens before a server connects"
        );
    });

    // Connect through the production Orbit profile fetch -> auto-connect -> held-session path.
    let fetch = orbit_fetch(
        vec![orbit_node_target(PRIMARY_ENV, &primary_server.url)],
        PRIMARY_ENV,
    );
    cx.update(|cx| {
        first.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch.clone(), cx);
        });
    });

    let mut seen_primary = Vec::new();
    let mut seen_linked = Vec::new();
    pump_until(
        cx,
        &first,
        "primary late Orbit connect activates engine and background-syncs unvisited thread",
        |app, seen| {
            app.has_engine_for_test(&primary_env_key)
                && app.shell.synchronized
                && app.layout.selected_thread_id.as_deref() == Some(OPEN_THREAD)
                && !subscribes(seen, 1, BG_THREAD).is_empty()
                && app.engine_stored_for_test(&primary_env_key, BG_THREAD)
        },
        &mut seen_primary,
        &[&primary_server],
    );
    cx.read(|cx| {
        let app = first.read(cx);
        assert_eq!(
            app.layout.selected_thread_id.as_deref(),
            Some(OPEN_THREAD),
            "unvisited thread must remain unselected during background sync"
        );
        assert!(
            app.thread(BG_THREAD).is_none(),
            "background-synced unvisited thread must not be held open before selection"
        );
    });

    // Also connect a linked environment after late primary startup and verify its engine caches
    // an unvisited linked thread in the background.
    cx.update(|cx| {
        first.update(cx, |app, cx| {
            app.connect_linked_for_test(
                LINKED_ENV,
                ServerConfig {
                    http_base_url: linked_server.url.clone(),
                    credential: Credential::Bearer(TOKEN.to_owned()),
                },
                cx,
            );
        });
    });
    pump_until(
        cx,
        &first,
        "linked environment engine activates off main thread and caches unvisited linked thread",
        |app, seen| {
            app.has_engine_for_test(LINKED_ENV)
                && !subscribes(seen, 1, LINKED_BG_THREAD).is_empty()
                && app.engine_stored_for_test(LINKED_ENV, LINKED_BG_THREAD)
        },
        &mut seen_linked,
        &[&linked_server],
    );

    // Switch to the previously unvisited primary thread, confirm local cached display, then
    // switch away and restart cleanly.
    cx.update(|cx| first.update(cx, |app, cx| app.select_thread(BG_THREAD, cx)));
    pump_until(
        cx,
        &first,
        "switching to unvisited thread displays cached local message",
        |app, _| assistant_messages(app, BG_THREAD) == vec!["BG-LOCAL-V1".to_owned()],
        &mut seen_primary,
        &[&primary_server],
    );
    cx.read(|cx| {
        let app = first.read(cx);
        assert_eq!(
            app.thread_source(BG_THREAD),
            Some("device"),
            "previously unvisited thread must open from device cache on first switch"
        );
    });
    cx.update(|cx| first.update(cx, |app, cx| app.select_thread(OPEN_THREAD, cx)));
    flush_and_shutdown(cx, &first, &[LINKED_ENV]);

    // Restart with NO startup connection and gate the server's thread replies for BG_THREAD.
    primary_server.set_thread_gate(false);
    let replies_before_restart = primary_server.thread_replies_sent(BG_THREAD);
    let (_window2, second) = mount_app_with_device_db(cx, None, Some(db));
    cx.update(|cx| {
        second.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        });
    });
    pump_until(
        cx,
        &second,
        "restarted app connects via Orbit and restores saved shell from device",
        |app, _| {
            app.has_engine_for_test(&primary_env_key) && app.shell.find_thread(BG_THREAD).is_some()
        },
        &mut seen_primary,
        &[&primary_server],
    );
    cx.update(|cx| second.update(cx, |app, cx| app.select_thread(BG_THREAD, cx)));
    pump_until(
        cx,
        &second,
        "restarted app displays local message and sends gated subscribe before network response",
        |app, seen| {
            !assistant_messages(app, BG_THREAD).is_empty()
                && primary_server.current_session() > 1
                && !subscribes(seen, primary_server.current_session(), BG_THREAD).is_empty()
        },
        &mut seen_primary,
        &[&primary_server],
    );

    cx.read(|cx| {
        let app = second.read(cx);
        assert_eq!(
            assistant_messages(app, BG_THREAD),
            vec!["BG-LOCAL-V1".to_owned()],
            "local cached message must render before the server answers"
        );
        assert_eq!(
            app.thread_source(BG_THREAD),
            Some("device"),
            "restarted open must come from device SQLite"
        );
        assert!(
            app.thread(BG_THREAD).is_some_and(|t| !t.synchronized),
            "device-drawn thread must remain unsynchronized while network reply is gated"
        );
        assert!(
            app.chat.read(cx).timeline_rows_for_test() > 0,
            "chat view must render cached timeline rows before network response"
        );
    });
    assert_eq!(
        primary_server.thread_replies_sent(BG_THREAD),
        replies_before_restart,
        "no network thread response may have been sent while the gate is closed"
    );

    // Release the gate: the server sends one incremental delta at sequence 21 + synchronized.
    let restart_session = primary_server.current_session();
    assert!(
        restart_session > 1,
        "restarted app must have opened a new server session"
    );
    primary_server.set_thread_gate(true);
    pump_until(
        cx,
        &second,
        "latest delta reconciles after gate opens",
        |app, _| {
            app.thread(BG_THREAD).is_some_and(|t| t.synchronized)
                && assistant_messages(app, BG_THREAD).len() == 2
        },
        &mut seen_primary,
        &[&primary_server],
    );
    // Advance well past KEPT_DELAY to verify no duplicate subscribe or double reconciliation.
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        seen_primary.extend(primary_server.seen.try_iter());
        std::thread::sleep(Duration::from_millis(5));
    }

    cx.read(|cx| {
        let app = second.read(cx);
        assert_eq!(
            assistant_messages(app, BG_THREAD),
            vec!["BG-LOCAL-V1".to_owned(), "BG-LATEST-V2".to_owned()],
            "latest message must be reconciled exactly once onto local history"
        );
        assert_eq!(
            entry_ids(app, BG_THREAD),
            vec!["item-bg-1".to_owned(), "item-bg-2".to_owned()],
            "timeline entry ids must have no duplicates"
        );
    });
    let restart_subs = subscribes(&seen_primary, restart_session, BG_THREAD);
    assert_eq!(
        restart_subs.len(),
        1,
        "restarted session must subscribe BG_THREAD exactly once: {restart_subs:#?}"
    );
    assert_eq!(
        restart_subs[0].payload["changesAfterSequence"].as_i64(),
        Some(20),
        "restarted subscribe must resume from persisted cursor 20: {:#?}",
        restart_subs[0]
    );
    flush_and_shutdown(cx, &second, &[]);
}

#[gpui_kit::test]
fn late_orbit_connect_isolates_same_thread_id_across_distinct_environments_and_reset(
    cx: &mut TestAppContext,
) {
    const ENV_A: &str = "env-late-iso-a";
    const ENV_B: &str = "env-late-iso-b";
    const SHARED_THREAD: &str = "thread-shared-id";

    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let db = dir.path().join("threads.sqlite3");

    let spawn_env_server = |project_id: &'static str, item_id: &'static str, body: &'static str| {
        GatedFakeServer::spawn(Some(SHARED_THREAD), move |request, _| {
            let chunk = |values: Vec<Value>| FromServer::Chunk {
                request_id: request.id.clone(),
                values,
            };
            match request.tag.as_str() {
                "orchestration.subscribeShell" => Some(chunk(vec![
                    shell_snapshot_json(
                        project_id,
                        vec![thread_shell_json(
                            project_id,
                            SHARED_THREAD,
                            "Shared thread id",
                            "2026-12-01T12:10:00.000Z",
                        )],
                    ),
                    json!({ "kind": "synchronized" }),
                ])),
                "orchestration.subscribeThread" => {
                    if request.payload["changesAfterSequence"].as_i64() == Some(10) {
                        return Some(chunk(vec![json!({ "kind": "synchronized" })]));
                    }
                    Some(chunk(vec![
                        single_message_snapshot_json(SHARED_THREAD, 10, item_id, 1, body),
                        json!({ "kind": "synchronized" }),
                    ]))
                }
                _ => None,
            }
        })
    };

    let server_a = spawn_env_server("proj-a", "item-env-a", "ONLY-IN-ENV-A");
    let server_b = spawn_env_server("proj-b", "item-env-b", "ONLY-IN-ENV-B");
    let _gw_a = GatewayGuard::install(ENV_A, &server_a.url);
    let _gw_b = GatewayGuard::install(ENV_B, &server_b.url);
    let env_a_key = server_a.url.to_string();
    let env_b_key = server_b.url.to_string();

    let targets = vec![
        orbit_node_target(ENV_A, &server_a.url),
        orbit_node_target(ENV_B, &server_b.url),
    ];
    let (_window1, first) = mount_app_with_device_db(cx, None, Some(db.clone()));
    cx.update(|cx| {
        first.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(orbit_fetch(targets.clone(), ENV_A), cx);
        });
    });

    let mut seen = Vec::new();
    pump_until(
        cx,
        &first,
        "env A connects and caches shared thread",
        |app, _| {
            app.has_engine_for_test(&env_a_key)
                && app.thread(SHARED_THREAD).is_some_and(|t| t.synchronized)
                && assistant_messages(app, SHARED_THREAD) == vec!["ONLY-IN-ENV-A".to_owned()]
        },
        &mut seen,
        &[&server_a, &server_b],
    );
    let save_a = cx.update(|cx| first.update(cx, |app, _| app.save_primary_shell(true)));
    if let Some(fut) = save_a {
        RT.block_on(fut);
    }
    cx.read(|cx| first.read(cx).flush_primary_engine_for_test());

    // Switch primary to ENV_B through connect_orbit_target (exercises threads.reset()).
    cx.update(|cx| {
        first.update(cx, |app, cx| {
            app.connect_orbit_target(ENV_B.to_owned(), cx);
        });
    });
    pump_until(
        cx,
        &first,
        "env B connects after reset and caches distinct content for the same thread id",
        |app, _| {
            app.has_engine_for_test(&env_b_key)
                && app.thread(SHARED_THREAD).is_some_and(|t| t.synchronized)
                && assistant_messages(app, SHARED_THREAD) == vec!["ONLY-IN-ENV-B".to_owned()]
        },
        &mut seen,
        &[&server_a, &server_b],
    );
    let save_b = cx.update(|cx| first.update(cx, |app, _| app.save_primary_shell(true)));
    if let Some(fut) = save_b {
        RT.block_on(fut);
    }
    cx.read(|cx| first.read(cx).flush_primary_engine_for_test());

    // Gate server A, switch back to ENV_A via connect_orbit_target, and prove local device cache
    // serves ONLY ENV_A's message before network response.
    server_a.set_thread_gate(false);
    let a_replies_before = server_a.thread_replies_sent(SHARED_THREAD);
    cx.update(|cx| {
        first.update(cx, |app, cx| {
            app.connect_orbit_target(ENV_A.to_owned(), cx);
        });
    });
    pump_until(
        cx,
        &first,
        "switch back to env A restores saved shell",
        |app, _| {
            app.has_engine_for_test(&env_a_key) && app.shell.find_thread(SHARED_THREAD).is_some()
        },
        &mut seen,
        &[&server_a, &server_b],
    );
    cx.update(|cx| first.update(cx, |app, cx| app.select_thread(SHARED_THREAD, cx)));
    pump_until(
        cx,
        &first,
        "env A local message renders before network reply",
        |app, _| !assistant_messages(app, SHARED_THREAD).is_empty(),
        &mut seen,
        &[&server_a, &server_b],
    );
    cx.read(|cx| {
        let app = first.read(cx);
        assert_eq!(
            assistant_messages(app, SHARED_THREAD),
            vec!["ONLY-IN-ENV-A".to_owned()],
            "env A must read only its own rows for the shared thread id"
        );
        assert_eq!(
            app.thread_source(SHARED_THREAD),
            Some("device"),
            "env A thread must come from device cache"
        );
    });
    assert_eq!(
        server_a.thread_replies_sent(SHARED_THREAD),
        a_replies_before,
        "env A thread reply gate must still be closed"
    );
    server_a.set_thread_gate(true);
    flush_and_shutdown(cx, &first, &[]);

    // Restart with no startup server, gate server B, connect to ENV_B, and prove local device
    // cache serves ONLY ENV_B's message before network response.
    server_b.set_thread_gate(false);
    let b_replies_before = server_b.thread_replies_sent(SHARED_THREAD);
    let (_window2, second) = mount_app_with_device_db(cx, None, Some(db));
    cx.update(|cx| {
        second.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(orbit_fetch(targets, ENV_B), cx);
        });
    });
    pump_until(
        cx,
        &second,
        "restarted app connects to env B and restores saved shell",
        |app, _| {
            app.has_engine_for_test(&env_b_key) && app.shell.find_thread(SHARED_THREAD).is_some()
        },
        &mut seen,
        &[&server_a, &server_b],
    );
    cx.update(|cx| second.update(cx, |app, cx| app.select_thread(SHARED_THREAD, cx)));
    pump_until(
        cx,
        &second,
        "restarted env B local message renders before network reply",
        |app, _| !assistant_messages(app, SHARED_THREAD).is_empty(),
        &mut seen,
        &[&server_a, &server_b],
    );
    cx.read(|cx| {
        let app = second.read(cx);
        assert_eq!(
            assistant_messages(app, SHARED_THREAD),
            vec!["ONLY-IN-ENV-B".to_owned()],
            "restarted env B must read only its own isolated rows for the shared thread id"
        );
        assert_eq!(
            app.thread_source(SHARED_THREAD),
            Some("device"),
            "restarted env B thread must come from device cache"
        );
    });
    assert_eq!(
        server_b.thread_replies_sent(SHARED_THREAD),
        b_replies_before,
        "env B thread reply gate must still be closed"
    );
    server_b.set_thread_gate(true);
    flush_and_shutdown(cx, &second, &[]);
}

#[gpui_kit::test]
fn device_cache_stays_isolated_in_tests_demo_and_falls_back_gracefully_when_disk_unavailable(
    cx: &mut TestAppContext,
) {
    const ENV_FAIL: &str = "env-late-disk-unavailable";
    const LINKED_FAIL: &str = "env-late-linked-unavailable";
    const LIVE_THREAD: &str = "thread-plain-fallback";

    // Unit-level resolution guarantees: demo mode and missing support path return None,
    // normal path resolves threads.sqlite3, and reset preserves db.
    let session = PathBuf::from("/tmp/conn-gpui-isolated/orbit-sessions.json");
    assert_eq!(
        Threads::resolve_device_db_from(false, Some(session.clone())),
        Some(PathBuf::from("/tmp/conn-gpui-isolated/threads.sqlite3")),
        "normal startup must resolve threads.sqlite3 beside orbit-sessions.json"
    );
    assert_eq!(
        Threads::resolve_device_db_from(true, Some(session)),
        None,
        "demo mode must never enable the live device database"
    );
    assert_eq!(
        Threads::resolve_device_db_from(false, None),
        None,
        "missing app support directory must disable disk cache gracefully"
    );
    if std::env::var_os("CONN_GPUI_CONFIG_DIR").is_none() {
        let (_w, isolated) = mount_app(cx);
        cx.read(|cx| {
            assert_eq!(
                isolated.read(cx).device_db_for_test(),
                None,
                "default test mount without CONN_GPUI_CONFIG_DIR must not touch the live DB"
            );
        });
    }

    let mut threads = Threads::new(Some(PathBuf::from("/tmp/preserved/threads.sqlite3")));
    threads.reset();
    assert_eq!(
        threads.db_path_for_test(),
        Some(std::path::Path::new("/tmp/preserved/threads.sqlite3")),
        "Threads::reset must preserve the device database path"
    );

    // Unavailable disk path: parent is a regular file, so create_dir_all fails on every OS.
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let blocker = dir.path().join("not-a-directory");
    std::fs::write(&blocker, b"file").unwrap_or_else(|e| panic!("write blocker file: {e}"));
    let bad_db = blocker.join("threads.sqlite3");

    let server = GatedFakeServer::spawn(None, move |request, _| {
        let chunk = |values: Vec<Value>| FromServer::Chunk {
            request_id: request.id.clone(),
            values,
        };
        match request.tag.as_str() {
            "orchestration.subscribeShell" => Some(chunk(vec![
                shell_snapshot_json(
                    "proj-fallback",
                    vec![thread_shell_json(
                        "proj-fallback",
                        LIVE_THREAD,
                        "Plain fallback thread",
                        "2026-12-01T12:10:00.000Z",
                    )],
                ),
                json!({ "kind": "synchronized" }),
            ])),
            "orchestration.subscribeThread" => Some(chunk(vec![
                single_message_snapshot_json(LIVE_THREAD, 5, "item-plain-1", 1, "LIVE-PLAIN-MSG"),
                json!({ "kind": "synchronized" }),
            ])),
            _ => None,
        }
    });
    let _gw = GatewayGuard::install(ENV_FAIL, &server.url);
    let env_key = server.url.to_string();

    let (_window, app) = mount_app_with_device_db(cx, None, Some(bad_db));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(
                orbit_fetch(vec![orbit_node_target(ENV_FAIL, &server.url)], ENV_FAIL),
                cx,
            );
        });
    });

    let mut seen = Vec::new();
    pump_until(
        cx,
        &app,
        "unavailable disk falls back to plain live thread subscription without panicking",
        |app, _| {
            matches!(app.status, Some(ConnectionStatus::Connected))
                && app.shell.synchronized
                && assistant_messages(app, LIVE_THREAD) == vec!["LIVE-PLAIN-MSG".to_owned()]
        },
        &mut seen,
        &[&server],
    );
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(
            !app.has_engine_for_test(&env_key),
            "unavailable disk must leave no primary engine"
        );
    });

    // Linked engine failure on unavailable disk must also clear its `opening` entry gracefully.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test(
                LINKED_FAIL,
                ServerConfig {
                    http_base_url: server.url.clone(),
                    credential: Credential::Bearer(TOKEN.to_owned()),
                },
                cx,
            );
        });
    });
    pump_until(
        cx,
        &app,
        "failed linked engine open cleans up opening state",
        |app, _| !app.has_opening_engine_for_test(LINKED_FAIL),
        &mut seen,
        &[&server],
    );
    cx.read(|cx| {
        assert!(
            !app.read(cx).has_engine_for_test(LINKED_FAIL),
            "unavailable disk must leave no linked engine"
        );
    });
    flush_and_shutdown(cx, &app, &[]);
}
