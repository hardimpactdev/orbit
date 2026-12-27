//! A send on a shell-only thread (never opened) picks its dispatch mode from running work alone:
//! a running thread that asks for something still queues or steers, while an idle thread with an
//! async question or parked background work starts a new run.
#![expect(
    clippy::expect_used,
    reason = "test harness helpers panic on setup failures, which fail the test"
)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use conn_ffi::{
    ConnCore, CoreListener, FfiConnectionStatus, FfiCredential, FfiSavedSession, FfiSendMode,
    FfiShellSnapshot, FfiThreadAppend, FfiThreadSnapshot,
};
use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const T0: &str = "2026-11-22T10:00:00.000Z";

#[derive(Default)]
struct Listener {
    synchronized: Mutex<bool>,
    notify: Condvar,
}

impl Listener {
    fn wait_synchronized(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready = self.synchronized.lock().expect("listener lock");
        while !*ready {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            ready = self
                .notify
                .wait_timeout(ready, left)
                .expect("listener wait")
                .0;
        }
        true
    }
}

impl CoreListener for Listener {
    fn on_status(&self, _: FfiConnectionStatus) {}
    fn on_bearer_issued(&self, _: FfiSavedSession) {}
    fn on_shell(&self, snapshot: FfiShellSnapshot) {
        if snapshot.synchronized {
            *self.synchronized.lock().expect("listener lock") = true;
            self.notify.notify_all();
        }
    }
    fn on_thread(&self, _: FfiThreadSnapshot) {}
    fn on_thread_append(&self, _: FfiThreadAppend) {}
    fn on_error(&self, _: String) {}
    fn on_providers_changed(&self) {}
    fn on_thread_deleted(&self, _: String) {}
}

fn thread(id: &str, edit: impl FnOnce(&mut Value)) -> Value {
    let mut value = json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": "p1",
        "title": format!("Thread {id}"),
        "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-sonnet-4-5" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
        "forkedFrom": null,
        "activeProviderThreadId": null,
        "latestRunId": null,
        "activeRunId": null,
        "status": "idle",
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": null,
        "hasActionableProposedPlan": false,
        "itemCount": 0,
        "visibleItemCount": 0,
        "createdAt": T0,
        "updatedAt": T0,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "deletedAt": null
    });
    edit(&mut value);
    value
}

fn running(run: &str) -> impl FnOnce(&mut Value) {
    let run = run.to_owned();
    move |t| {
        t["status"] = json!("running");
        t["latestRunId"] = json!(run);
        t["activeRunId"] = json!(run);
    }
}

fn shell_threads() -> Vec<Value> {
    vec![
        thread("running-approval", |t| {
            running("run-approval")(t);
            t["pendingRuntimeRequest"] =
                json!({ "id": "req-1", "kind": "command", "createdAt": T0 });
        }),
        thread("running-guest", |t| {
            running("run-guest")(t);
            t["pendingGuestMessageCount"] = json!(1);
        }),
        thread("idle-question", |t| {
            t["pendingRuntimeRequest"] =
                json!({ "id": "q-1", "kind": "user_input", "createdAt": T0, "blocking": false });
        }),
        thread("idle-parked", |t| {
            t["pendingBackgroundTasks"] = json!([{ "kind": "subagent", "taskId": "s" }]);
        }),
    ]
}

/// Serves the shell above and reports every dispatched command's payload.
async fn serve(listener: TcpListener, calls: mpsc::UnboundedSender<Value>) {
    let mut ws = loop {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        if let Ok(ws) = tokio_tungstenite::accept_async(tcp).await {
            break ws;
        }
    };
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(frames) = conn_ws::decode_client_message(&text) else {
            continue;
        };
        for frame in frames {
            let FromClient::Request(req) = frame else {
                continue;
            };
            let reply = match req.tag.as_str() {
                "orchestration.subscribeShell" => FromServer::Chunk {
                    request_id: req.id,
                    values: vec![
                        json!({
                            "kind": "snapshot",
                            "snapshot": {
                                "schemaVersion": 1,
                                "snapshotSequence": 1,
                                "projects": [{
                                    "id": "p1",
                                    "title": "Demo",
                                    "workspaceRoot": "/tmp/demo",
                                    "defaultModelSelection": {
                                        "instanceId": "claudeAgent",
                                        "model": "claude-sonnet-4-5"
                                    },
                                    "scripts": [],
                                    "createdAt": T0,
                                    "updatedAt": T0,
                                    "archivedAt": null
                                }],
                                "threads": shell_threads(),
                                "archivedThreads": []
                            }
                        }),
                        json!({ "kind": "synchronized" }),
                    ],
                },
                "orchestration.dispatchCommand" => {
                    let _ = calls.send(req.payload.clone());
                    FromServer::Exit {
                        request_id: req.id,
                        exit: Exit::success(json!({ "ok": true })),
                    }
                }
                _ => continue,
            };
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

struct Harness {
    core: Arc<ConnCore>,
    calls: mpsc::UnboundedReceiver<Value>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Harness {
    fn start() -> Self {
        let server_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        let (calls_tx, calls) = mpsc::unbounded_channel();
        let addr = server_rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("local addr");
            tokio::spawn(serve(listener, calls_tx));
            addr
        });
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = std::thread::spawn(move || {
            server_rt.block_on(async {
                let _ = stop_rx.await;
            });
        });

        let listener = Arc::new(Listener::default());
        let core = ConnCore::connect(
            format!("http://{addr}"),
            FfiCredential::Bearer {
                token: "test-bearer".to_owned(),
            },
            listener.clone(),
        )
        .expect("core connects");
        assert!(
            listener.wait_synchronized(),
            "the shell must synchronize before sending"
        );
        Self {
            core,
            calls,
            stop: Some(stop),
            server: Some(server),
        }
    }

    /// Sends without opening the thread and returns the dispatch mode the server saw.
    fn dispatch_mode(&mut self, thread_id: &str, mode: FfiSendMode) -> Value {
        futures::executor::block_on(self.core.send_message(
            thread_id.to_owned(),
            "hello".to_owned(),
            mode,
        ))
        .unwrap_or_else(|err| panic!("send to {thread_id} failed: {err:?}"));
        let payload = self
            .calls
            .try_recv()
            .expect("the server must receive the dispatch");
        assert_eq!(
            payload["type"],
            json!("message.dispatch"),
            "{thread_id}: dispatch type"
        );
        payload["dispatchMode"].clone()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

fn assert_queues_and_steers(harness: &mut Harness, thread_id: &str, run: &str) {
    for mode in [FfiSendMode::Auto, FfiSendMode::Queue] {
        assert_eq!(
            harness.dispatch_mode(thread_id, mode)["type"],
            json!("queue_after_active"),
            "{thread_id}: {mode:?} queues after the active run"
        );
    }
    let steer = harness.dispatch_mode(thread_id, FfiSendMode::Steer);
    assert_eq!(
        steer["type"],
        json!("steer_active"),
        "{thread_id}: steers the active run"
    );
    assert_eq!(
        steer["targetRunId"],
        json!(run),
        "{thread_id}: steers the right run"
    );
}

#[test]
fn a_running_thread_with_a_pending_approval_queues_and_steers() {
    let mut harness = Harness::start();
    assert_queues_and_steers(&mut harness, "running-approval", "run-approval");
}

#[test]
fn a_running_thread_with_a_guest_message_queues_and_steers() {
    let mut harness = Harness::start();
    assert_queues_and_steers(&mut harness, "running-guest", "run-guest");
}

#[test]
fn an_idle_thread_with_an_async_question_starts_immediately() {
    let mut harness = Harness::start();
    for mode in [FfiSendMode::Auto, FfiSendMode::Steer] {
        assert_eq!(
            harness.dispatch_mode("idle-question", mode)["type"],
            json!("start_immediately"),
            "{mode:?} starts a new run"
        );
    }
}

#[test]
fn an_idle_thread_with_parked_background_work_starts_immediately() {
    let mut harness = Harness::start();
    for mode in [FfiSendMode::Auto, FfiSendMode::Steer] {
        assert_eq!(
            harness.dispatch_mode("idle-parked", mode)["type"],
            json!("start_immediately"),
            "{mode:?} starts a new run"
        );
    }
}
