//! Annotations are claimed, not queued: a pin made in a thread's Browser, Device or Files panel
//! (a drawn Mermaid chart) is saved in that thread's project without a thread, and the
//! annotation popover claims, releases and completes it (`annotations.claim`, `.release`,
//! `.complete`). An older server's annotation runs show as plain queued messages, and their
//! actions act on the run (`queued-run.*`). Nothing queues a draft's pins. There is no annotation
//! strip and no Watch.

use std::time::Duration;

use conn_contract::AnnotationStatus;
use conn_contract::support::JsNumber;
use conn_state::{AnnotationRecord, ThreadState};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{
    kitchen_sink_shell, kitchen_sink_thread, mount_app, open_thread_browser, render_frames,
    settle_timeline,
};
use crate::app::ConnApp;
use crate::chat::ChatView;
use crate::panels::annotations::{AnnotationAction, CreateReply};

const PROJECT: &str = "proj-parity";
const THREAD: &str = "thread-selected";
const OTHER_THREAD: &str = "thread-pinned";

// ---------------------------------------------------------------------------------------------
// Fixtures.
// ---------------------------------------------------------------------------------------------

pub(super) fn record(id: &str, status: AnnotationStatus, question: bool) -> AnnotationRecord {
    AnnotationRecord {
        id: id.to_owned(),
        comment: format!("Fix {id}"),
        source: None,
        url: None,
        pathname: None,
        element: None,
        element_path: None,
        x: None,
        y: None,
        width: None,
        height: None,
        bounding_box: None,
        is_fixed: None,
        timestamp: None,
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: None,
        screenshot: None,
        project_id: PROJECT.to_owned(),
        number: JsNumber(1.0),
        revision: JsNumber(1.0),
        status,
        summary: None,
        question: question.then_some(true),
        has_screenshot: false,
        created_at: "2026-11-21T18:00:00Z".to_owned(),
        claimed_at: None,
        completed_at: None,
        queued_thread_id: None,
        claimed_by_thread_id: None,
        source_thread_id: None,
        source_draft_id: None,
    }
}

/// One queued run of a fixture thread, in the server's queue order.
#[derive(Clone, Copy)]
pub(crate) enum Queued<'a> {
    Message(&'a str),
    /// A legacy annotation run from an older server: its annotation's id, number and comment.
    Annotation(&'a str, i64, &'a str),
}

fn run_json(thread_id: &str, id: &str, ordinal: i64, status: &str, position: Option<i64>) -> Value {
    json!({
        "id": id,
        "threadId": thread_id,
        "ordinal": ordinal,
        "providerInstanceId": "codex",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5.5" },
        "providerThreadId": null,
        "userMessageId": format!("msg-{id}"),
        "rootNodeId": null,
        "activeAttemptId": null,
        "status": status,
        "queuePosition": position,
        "requestedAt": "2026-12-06T12:00:00.000Z",
        "startedAt": null,
        "completedAt": null,
        "checkpointId": null,
        "contextHandoffId": null
    })
}

fn message_json(thread_id: &str, run_id: &str, text: &str) -> Value {
    json!({
        "id": format!("msg-{run_id}"),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": null,
        "role": "user",
        "text": text,
        "attachments": [],
        "streaming": false,
        "createdBy": "user",
        "creationSource": "web",
        "createdAt": "2026-12-06T12:00:00.000Z",
        "updatedAt": "2026-12-06T12:00:00.000Z"
    })
}

/// The run id of queued item `index` (0-based, server order) of a fixture thread.
pub(crate) fn queued_run_id(index: usize) -> String {
    format!("run-q{}", index + 1)
}

/// The timeline entry id the pile keys queued item `index`'s row by.
pub(crate) fn queued_entry_id(index: usize) -> String {
    format!("turn-item:msg-{}", queued_run_id(index))
}

/// `thread_id` as Conn Server sends it: running a turn (or idle) with `queue` waiting behind it,
/// legacy annotation runs and message runs in one order.
pub(crate) fn queued_thread(thread_id: &str, running: bool, queue: &[Queued<'_>]) -> ThreadState {
    let mut runs = vec![run_json(
        thread_id,
        "run-active",
        1,
        if running { "running" } else { "completed" },
        None,
    )];
    let mut messages = vec![message_json(thread_id, "run-active", "Run the checks.")];
    for (index, item) in queue.iter().enumerate() {
        let run_id = queued_run_id(index);
        let ordinal = i64::try_from(index).unwrap_or(0) + 2;
        let position = Some(i64::try_from(index).unwrap_or(0) + 1);
        let mut run = run_json(thread_id, &run_id, ordinal, "queued", position);
        let text = match *item {
            Queued::Message(text) => text.to_owned(),
            Queued::Annotation(id, number, comment) => {
                run["kind"] = json!("annotation");
                run["annotationProjectId"] = json!(PROJECT);
                run["annotationIds"] = json!([id]);
                run["annotations"] = json!([{
                    "id": id, "number": number, "comment": comment, "status": "todo"
                }]);
                format!("1 annotation is waiting (#{number}). Act as the orchestrator…")
            }
        };
        runs.push(run);
        messages.push(message_json(thread_id, &run_id, &text));
    }
    let mut thread = conn_state::ThreadState::new(thread_id);
    let snapshot: conn_contract::OrchestrationV2ThreadStreamItem =
        conn_contract::from_json(json!({
            "kind": "snapshot",
            "snapshotSequence": 1,
            "projection": {
                "thread": thread_shell_json(thread_id, running),
                "runs": runs,
                "attempts": [], "nodes": [], "subagents": [], "providerSessions": [],
                "providerThreads": [], "providerTurns": [], "runtimeRequests": [],
                "messages": messages,
                "plans": [], "turnItems": [], "checkpointScopes": [], "checkpoints": [],
                "contextHandoffs": [], "contextTransfers": [], "visibleTurnItems": [],
                "updatedAt": "2026-12-06T12:00:00.000Z"
            }
        }))
        .expect("a valid thread snapshot");
    thread.apply(snapshot);
    thread
}

fn thread_shell_json(thread_id: &str, running: bool) -> Value {
    json!({
        "createdBy": "user", "creationSource": "web", "id": thread_id,
        "projectId": PROJECT, "title": format!("Thread {thread_id}"),
        "providerInstanceId": "codex",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5.5" },
        "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": thread_id, "parentThreadId": null,
                     "relationshipToParent": null },
        "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": "run-active",
        "activeRunId": if running { json!("run-active") } else { Value::Null },
        "status": if running { "running" } else { "idle" },
        "pendingRuntimeRequest": null, "latestVisibleMessage": null,
        "latestUserMessageAt": null, "hasActionableProposedPlan": false,
        "itemCount": 0, "visibleItemCount": 0,
        "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
        "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null
    })
}

/// A queue from an older server: annotation run #4, a message, annotation run #7, a message.
const MIXED: [Queued<'static>; 4] = [
    Queued::Annotation("ann-4", 4, "Rename the button"),
    Queued::Message("First message"),
    Queued::Annotation("ann-7", 7, "Tighten the padding"),
    Queued::Message("Last message"),
];

// ---------------------------------------------------------------------------------------------
// A loopback server.
// ---------------------------------------------------------------------------------------------

/// What a loopback server heard from the app.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Seen {
    /// Any request, by tag.
    Tag(String),
    /// An `orchestration.dispatchCommand` payload.
    Dispatch(Value),
    /// `annotations.subscribe` for a project.
    Subscribe(String),
    /// An interrupt that ends a project's `annotations.subscribe` stream.
    Cancel(String),
    /// `annotations.create` for a project, the legacy thread it named (none since claims), and
    /// the thread or draft it said made the pin (`sourceThreadId`, `sourceDraftId`).
    Create {
        project: String,
        thread: Option<String>,
        source_thread: Option<String>,
        source_draft: Option<String>,
    },
    /// `annotations.claim` of one annotation for a thread.
    Claim {
        project: String,
        id: String,
        thread: String,
    },
    /// `annotations.release` of one annotation.
    Release { project: String, id: String },
    /// `annotations.complete` of one annotation.
    Complete { project: String, id: String },
    /// `annotations.remove` for a project.
    Remove { project: String, ids: Vec<String> },
    /// `annotations.update` of one annotation's comment.
    Update {
        project: String,
        id: String,
        comment: String,
    },
    /// `annotations.enqueue` of annotations in a thread. Retired: the desktop never sends it.
    Enqueue {
        project: String,
        thread: String,
        ids: Vec<String>,
    },
    /// `orchestration.launchThread` of a new thread, and the draft it launches
    /// (`sourceDraftId`).
    Launch {
        thread: String,
        source_draft: Option<String>,
    },
}

/// How a loopback server answers `orchestration.dispatchCommand`.
#[derive(Clone, Copy)]
pub(super) enum DispatchReply {
    Accept,
    /// A refusal, after `delay`.
    Refuse(Duration),
}

/// How a loopback server answers `annotations.create`, `.claim`, `.release` and `.complete`.
#[derive(Clone, Copy)]
pub(super) enum CreateMode {
    /// Saves it, after `delay`.
    Accept(Duration),
    /// Refuses every one of them.
    Refuse,
}

/// The reason a [`CreateMode::Refuse`] server gives.
const REFUSAL: &str = "The annotation store is read-only.";

/// A loopback `conn-server` that reports what it hears and answers commands and annotation
/// calls; annotation streams stay open without items.
pub(super) fn spawn_mock_server(
    reply: DispatchReply,
) -> (url::Url, std::sync::mpsc::Receiver<Seen>) {
    spawn_server(reply, CreateMode::Accept(Duration::ZERO))
}

fn spawn_server(
    reply: DispatchReply,
    create: CreateMode,
) -> (url::Url, std::sync::mpsc::Receiver<Seen>) {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Seen>();
    let addr = crate::live::RT.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let seen = seen_tx.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let (out_tx, mut out_rx) =
                        tokio::sync::mpsc::unbounded_channel::<conn_ws::FromServer>();
                    tokio::spawn(async move {
                        while let Some(frame) = out_rx.recv().await {
                            let text = conn_ws::encode_server_frame(&frame);
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                return;
                            }
                        }
                    });
                    let mut streams = std::collections::HashMap::new();
                    while let Some(Ok(Message::Text(text))) = stream.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let req = match frame {
                                conn_ws::FromClient::Request(req) => req,
                                conn_ws::FromClient::Interrupt { request_id } => {
                                    if let Some(project) = streams.remove(&request_id) {
                                        let _ = seen.send(Seen::Cancel(project));
                                    }
                                    continue;
                                }
                                _ => continue,
                            };
                            let _ = seen.send(Seen::Tag(req.tag.clone()));
                            let payload = req.payload.clone();
                            let text =
                                |key: &str| payload[key].as_str().unwrap_or_default().to_owned();
                            let strings = |key: &str| -> Vec<String> {
                                payload[key]
                                    .as_array()
                                    .map(|ids| {
                                        ids.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            let project = text("projectId");
                            let ok = |request_id, value| conn_ws::FromServer::Exit {
                                request_id,
                                exit: conn_ws::Exit::success(value),
                            };
                            let refuse = |request_id| conn_ws::FromServer::Exit {
                                request_id,
                                exit: conn_ws::Exit::fail(json!({
                                    "_tag": "AnnotationsCreateError",
                                    "message": REFUSAL,
                                })),
                            };
                            match req.tag.as_str() {
                                "orchestration.dispatchCommand" => {
                                    let _ = seen.send(Seen::Dispatch(req.payload));
                                    match reply {
                                        DispatchReply::Accept => {
                                            let _ = out_tx.send(ok(req.id, json!({"sequence": 1})));
                                        }
                                        DispatchReply::Refuse(delay) => {
                                            let out_tx = out_tx.clone();
                                            tokio::spawn(async move {
                                                tokio::time::sleep(delay).await;
                                                let _ = out_tx.send(conn_ws::FromServer::Exit {
                                                    request_id: req.id,
                                                    exit: conn_ws::Exit::fail(json!({
                                                        "_tag": "OrchestrationDispatchCommandError",
                                                        "message": "thread is archived",
                                                    })),
                                                });
                                            });
                                        }
                                    }
                                }
                                "orchestration.launchThread" => {
                                    let thread = text("threadId");
                                    let _ = seen.send(Seen::Launch {
                                        thread: thread.clone(),
                                        source_draft: payload["sourceDraftId"]
                                            .as_str()
                                            .map(str::to_owned),
                                    });
                                    let _ = out_tx.send(ok(req.id, json!({"threadId": thread})));
                                }
                                "annotations.subscribe" => {
                                    let _ = seen.send(Seen::Subscribe(project.clone()));
                                    streams.insert(req.id, project);
                                }
                                "annotations.create" => {
                                    let thread = payload["threadId"].as_str().map(str::to_owned);
                                    let id = payload["annotation"]["id"]
                                        .as_str()
                                        .unwrap_or("created")
                                        .to_owned();
                                    let source =
                                        |key: &str| payload[key].as_str().map(str::to_owned);
                                    let _ = seen.send(Seen::Create {
                                        project: project.clone(),
                                        thread,
                                        source_thread: source("sourceThreadId"),
                                        source_draft: source("sourceDraftId"),
                                    });
                                    let created = conn_contract::to_json(
                                        &conn_contract::AnnotationCreateResult {
                                            annotation: AnnotationRecord {
                                                comment: payload["annotation"]["comment"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_owned(),
                                                ..record(&id, AnnotationStatus::Todo, false)
                                            },
                                        },
                                    );
                                    let out_tx = out_tx.clone();
                                    match create {
                                        CreateMode::Refuse => {
                                            let _ = out_tx.send(refuse(req.id));
                                        }
                                        CreateMode::Accept(delay) => {
                                            tokio::spawn(async move {
                                                tokio::time::sleep(delay).await;
                                                let _ = out_tx.send(ok(req.id, created));
                                            });
                                        }
                                    }
                                }
                                tag @ ("annotations.claim"
                                | "annotations.release"
                                | "annotations.complete") => {
                                    let id = text("id");
                                    let (event, status) = match tag {
                                        "annotations.claim" => (
                                            Seen::Claim {
                                                project,
                                                id: id.clone(),
                                                thread: text("threadId"),
                                            },
                                            AnnotationStatus::InProgress,
                                        ),
                                        "annotations.release" => (
                                            Seen::Release {
                                                project,
                                                id: id.clone(),
                                            },
                                            AnnotationStatus::Todo,
                                        ),
                                        _ => (
                                            Seen::Complete {
                                                project,
                                                id: id.clone(),
                                            },
                                            AnnotationStatus::Done,
                                        ),
                                    };
                                    let _ = seen.send(event);
                                    let _ = out_tx.send(match create {
                                        CreateMode::Refuse => refuse(req.id),
                                        CreateMode::Accept(_) => ok(
                                            req.id,
                                            json!({"annotation": conn_contract::to_json(
                                                &record(&id, status, false),
                                            )}),
                                        ),
                                    });
                                }
                                "annotations.remove" => {
                                    let _ = seen.send(Seen::Remove {
                                        project,
                                        ids: strings("ids"),
                                    });
                                    let _ = out_tx.send(ok(req.id, json!({})));
                                }
                                "annotations.update" => {
                                    let _ = seen.send(Seen::Update {
                                        project,
                                        id: text("id"),
                                        comment: text("comment"),
                                    });
                                    let _ = out_tx.send(ok(
                                        req.id,
                                        conn_contract::to_json(&record(
                                            "updated",
                                            AnnotationStatus::Todo,
                                            false,
                                        )),
                                    ));
                                }
                                "annotations.enqueue" => {
                                    let _ = seen.send(Seen::Enqueue {
                                        project,
                                        thread: text("threadId"),
                                        ids: strings("annotationIds"),
                                    });
                                    let _ = out_tx.send(ok(req.id, json!({"runIds": []})));
                                }
                                _ => {}
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
        seen_rx,
    )
}

fn server_config(http_base_url: url::Url) -> conn_client::ServerConfig {
    conn_client::ServerConfig {
        http_base_url,
        credential: conn_client::Credential::Bearer("test-token".to_owned()),
    }
}

/// Waits until the server hears something `matches` accepts, and returns it. Everything heard
/// on the way lands in `log`.
fn wait_for(
    cx: &mut TestAppContext,
    seen: &std::sync::mpsc::Receiver<Seen>,
    log: &mut Vec<Seen>,
    mut matches: impl FnMut(&Seen) -> bool,
) -> Seen {
    for _ in 0..400 {
        cx.run_until_parked();
        match seen.recv_timeout(Duration::from_millis(25)) {
            Ok(event) => {
                log.push(event.clone());
                if matches(&event) {
                    return event;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing the app: {err}"),
        }
    }
    panic!("the server never heard the expected request; it heard {log:?}");
}

/// Lets the app and the server settle for a while, and returns what the server heard.
fn quiet(cx: &mut TestAppContext, seen: &std::sync::mpsc::Receiver<Seen>) -> Vec<Seen> {
    let mut log = Vec::new();
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
        log.extend(seen.try_iter());
    }
    log
}

/// The annotation calls among what a server heard.
fn annotation_calls(log: &[Seen]) -> Vec<Seen> {
    log.iter()
        .filter(|event| {
            matches!(
                event,
                Seen::Create { .. }
                    | Seen::Remove { .. }
                    | Seen::Update { .. }
                    | Seen::Enqueue { .. }
                    | Seen::Claim { .. }
                    | Seen::Release { .. }
                    | Seen::Complete { .. }
            )
        })
        .cloned()
        .collect()
}

fn dispatches(log: &[Seen]) -> Vec<Value> {
    log.iter()
        .filter_map(|event| match event {
            Seen::Dispatch(command) => Some(command.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Mounting.
// ---------------------------------------------------------------------------------------------

struct Mounted {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    chat: Entity<ChatView>,
}

impl Mounted {
    fn show(&self, cx: &mut TestAppContext, thread_id: &str, thread: ThreadState) {
        self.app.update(cx, |app, cx| {
            app.set_thread_for_test(thread_id.to_owned(), thread, cx);
        });
        settle_timeline(cx, self.window);
    }

    fn rows(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.chat
            .read_with(cx, |chat, _| chat.queue_tray_run_ids_for_test())
    }

    fn error(&self, cx: &mut TestAppContext) -> Option<String> {
        self.chat.read_with(cx, |chat, _| chat.error_for_test())
    }

    fn click(&self, cx: &mut TestAppContext, id: String) {
        if id.starts_with("chat-queue-") && !id.starts_with("chat-queue-menu-") {
            self.open_pile(cx);
        }
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(id), cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    fn open_pile(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.hover("chat-queue-tray", cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    /// The labels of the pile's rows, top to bottom, with the pile open.
    fn row_labels(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.open_pile(cx);
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            let mut rows: Vec<(f32, String)> = window
                .elements()
                .iter()
                .filter_map(|element| {
                    let label = element.label()?;
                    (label.starts_with("Queued message ") && label.contains(" of "))
                        .then(|| (f32::from(element.bounds().top()), label.to_string()))
                })
                .collect();
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.into_iter().map(|(_, label)| label).collect()
        })
        .expect("mounted window")
    }
}

/// The kitchen sink with no server.
fn mount(cx: &mut TestAppContext) -> Mounted {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    settle_timeline(cx, window);
    Mounted { window, app, chat }
}

/// The kitchen sink against a loopback server, with `thread-selected` open.
fn mount_with_server(
    cx: &mut TestAppContext,
    reply: DispatchReply,
    create: CreateMode,
) -> (Mounted, std::sync::mpsc::Receiver<Seen>) {
    cx.executor().allow_parking();
    let (http_base_url, seen) = spawn_server(reply, create);
    let (window, app) = super::mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: server_config(http_base_url),
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for(cx, &seen, &mut Vec::new(), |event| {
        *event == Seen::Tag("subscribeServerConfig".to_owned())
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    settle_timeline(cx, window);
    (Mounted { window, app, chat }, seen)
}

/// An annotation capture payload as created by a panel.
fn capture_json(id: &str, comment: &str) -> Value {
    json!({
        "id": id, "comment": comment, "timestamp": 1.0,
        "url": "http://localhost:3000/settings", "pathname": "/settings",
        "element": "button.save", "x": 40.0, "y": 60.0, "source": "browser"
    })
}

fn capture(id: &str, comment: &str) -> conn_contract::AnnotationCapture {
    conn_contract::from_json(capture_json(id, comment)).expect("a capture decodes")
}

/// `annotations.create` in the fixture project of a pin made in thread `thread`: it names the
/// thread as `sourceThreadId` and leaves the legacy `threadId` unset.
fn created_in_thread(thread: &str) -> Seen {
    Seen::Create {
        project: PROJECT.to_owned(),
        thread: None,
        source_thread: Some(thread.to_owned()),
        source_draft: None,
    }
}

/// `annotations.create` in the fixture project of a pin made in new-thread draft `draft`.
fn created_in_draft(draft: &str) -> Seen {
    Seen::Create {
        project: PROJECT.to_owned(),
        thread: None,
        source_thread: None,
        source_draft: Some(draft.to_owned()),
    }
}

// ---------------------------------------------------------------------------------------------
// Creating a pin.
// ---------------------------------------------------------------------------------------------

/// An annotation action owned by a thread's browser tab is saved in that thread's project and
/// queues nowhere: `annotations.create` names the thread only as the pin's `sourceThreadId`,
/// never the legacy `threadId`, and no run joins the pile.
#[gpui_kit::test]
fn a_pin_in_a_threads_browser_tab_is_saved_without_a_thread(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let (tab, _) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });

    mounted.show(cx, THREAD, queued_thread(THREAD, true, &[]));
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::Create {
                capture: capture("ann-new", "Make the save button blue"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        created_in_thread(THREAD),
        "annotations.create names the thread that made the pin, and no legacy thread"
    );
    for _ in 0..60 {
        render_frames(cx, mounted.window);
        if !replied.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *replied.borrow(),
        vec![Ok("ann-new".to_owned())],
        "the caller gets the saved annotation"
    );
    let calls = annotation_calls(&quiet(cx, &seen));
    assert!(calls.is_empty(), "nothing queues the pin: {calls:?}");
    assert!(
        mounted.rows(cx).is_empty(),
        "no annotation row joins the pile"
    );
    assert_eq!(mounted.error(cx), None);
}

/// A pin on a drawn Mermaid chart in Files is saved in the project of the thread whose files the
/// panel shows, keyed to the file, the way a browser pin is.
#[gpui_kit::test]
fn a_pin_on_a_files_diagram_is_saved_in_the_shown_threads_project(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Files, cx);
        });
    });
    render_frames(cx, mounted.window);
    let files = cx.update(|cx| {
        let app = mounted.app.read(cx);
        app.right_panel_for_test().read(cx).files_for_test()
    });
    let replies = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let capture: conn_contract::AnnotationCapture = conn_contract::from_json(json!({
        "id": "diagram-ann-1", "comment": "Name the Nodes", "source": "browser",
        "url": "conn-file:docs/flows/create.mmd", "pathname": "docs/flows/create.mmd",
        "element": "Step 8 · Route active, free Nodes",
        "elementPath": "docs/flows/create.mmd:70",
        "metadata": {"connDiagram": {"v": 1, "x": 337.5, "y": 537.1}},
    }))
    .expect("a capture decodes");
    cx.update(|cx| {
        let replies = replies.clone();
        let reply = CreateReply::new(move |result, _| {
            replies.borrow_mut().push(result.map(|record| record.id));
        });
        files.update(cx, |_, cx| {
            cx.emit(AnnotationAction::Create {
                capture,
                reply: Some(reply),
            });
        });
    });
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        created_in_thread(THREAD),
        "annotations.create goes to the project of the thread whose files the panel shows"
    );
    for _ in 0..40 {
        render_frames(cx, mounted.window);
        if !replies.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *replies.borrow(),
        vec![Ok("diagram-ann-1".to_owned())],
        "the panel gets the saved annotation"
    );
}

/// A refused create shows an error in the chat, and the panel hears it so it keeps the pin
/// and its comment.
#[gpui_kit::test]
fn a_refused_create_shows_an_error_and_keeps_the_pin(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(cx, DispatchReply::Accept, CreateMode::Refuse);
    let (tab, _) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    let browser_replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let browser_sink = browser_replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::Create {
                capture: capture("ann-refused", "Bigger title"),
                reply: Some(CreateReply::new(move |result, _| {
                    browser_sink
                        .borrow_mut()
                        .push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    for _ in 0..60 {
        render_frames(cx, mounted.window);
        if !browser_replied.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let replies = browser_replied.borrow().clone();
    assert_eq!(replies.len(), 1, "the caller hears back once: {replies:?}");
    let error = replies[0].clone().expect_err("the create was refused");
    assert!(
        error.starts_with("Could not save the annotation: ") && error.contains(REFUSAL),
        "{error}"
    );
    assert_eq!(mounted.error(cx), Some(error.clone()));
    // The pin is not created some other way behind the user's back.
    let calls = annotation_calls(&quiet(cx, &seen));
    assert!(calls.is_empty(), "no second call: {calls:?}");

    // The Device panel's reply keeps its open pin too.
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            None,
            AnnotationAction::Create {
                capture: capture("dev-1", "Rounder corners"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    for _ in 0..60 {
        cx.run_until_parked();
        if !replied.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*replied.borrow(), vec![Err(error)]);
}

/// Without a server the pin is not saved, and the panel hears so.
#[gpui_kit::test]
fn without_a_connection_the_pin_is_not_saved_and_the_panel_hears_why(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            None,
            AnnotationAction::Create {
                capture: capture("a", "Fix it"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        *replied.borrow(),
        vec![Err(
            "Could not save the annotation: not connected.".to_owned()
        )]
    );
    assert_eq!(
        mounted.error(cx).as_deref(),
        Some("Could not save the annotation: not connected.")
    );
}

/// Opens a new-thread draft of the fixture project with a Browser tab, and returns the tab.
fn open_draft_browser(cx: &mut TestAppContext, mounted: &Mounted) -> conn_state::BrowserTabId {
    cx.update_window(mounted.window, |_, window, cx| {
        mounted.app.update(cx, |app, cx| {
            app.open_project_draft(PROJECT.to_owned(), Some(window), cx)
        })
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    mounted.app.update(cx, |app, cx| {
        app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
    });
    render_frames(cx, mounted.window);
    cx.update(|cx| {
        mounted
            .app
            .read(cx)
            .right_panel_tabs()
            .browser_ids()
            .last()
            .expect("a browser tab is open")
    })
}

/// A new-thread draft's pins are saved in its project with its `sourceDraftId`, and its launch
/// names the same `sourceDraftId` so Station moves them onto the new thread. The launch queues
/// nothing: no `annotations.enqueue`. A draft cannot claim, as it has no thread yet.
#[gpui_kit::test]
fn draft_pins_are_saved_and_its_launch_queues_nothing(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let tab = open_draft_browser(cx, &mounted);
    let draft = mounted
        .app
        .read_with(cx, |app, _| app.open_draft_id_for_test())
        .expect("a draft is open");

    let mut log = Vec::new();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::Create {
                capture: capture("draft-1", "First pin"),
                reply: None,
            },
            cx,
        );
    });
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        annotation_calls(&log),
        vec![created_in_draft(&draft)],
        "the pin names its draft as `sourceDraftId`"
    );

    // Claim from the draft's panel: there is no thread to hold it, so nothing is sent.
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::ChangeClaim {
                id: "draft-1".to_owned(),
                change: conn_state::ClaimChange::Claim,
            },
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        mounted.error(cx).as_deref(),
        Some("Could not claim the annotation: send this thread's first message, then claim it.")
    );

    mounted.app.update(cx, |app, cx| {
        app.send_prompt("Build the page".to_owned(), cx)
    });
    let launched = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Launch { .. }));
    let Seen::Launch { source_draft, .. } = launched else {
        unreachable!("wait_for returns the launch");
    };
    assert_eq!(
        source_draft.as_deref(),
        Some(draft.as_str()),
        "the launch names the same `sourceDraftId` as the draft's pins, so Station moves them \
         onto the new thread"
    );
    log.extend(quiet(cx, &seen));
    let calls = annotation_calls(&log);
    assert_eq!(
        calls,
        vec![created_in_draft(&draft)],
        "the launch queues nothing and nothing claims the pin"
    );
}

// ---------------------------------------------------------------------------------------------
// Claim, Release and Complete.
// ---------------------------------------------------------------------------------------------

/// Clicks `id` in the window and lets the app settle.
fn click_id(cx: &mut TestAppContext, mounted: &Mounted, id: String) {
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(gpui_kit::SharedString::from(id), cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    cx.run_until_parked();
}

/// The popover of a thread's Browser tab claims a waiting annotation for that thread, and
/// releases or completes one in progress, whoever holds it. The row names the claiming thread.
#[gpui_kit::test]
fn the_popover_claims_releases_and_completes_annotations(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let _ = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    let mut held = record("held", AnnotationStatus::InProgress, false);
    held.claimed_by_thread_id = Some(OTHER_THREAD.to_owned());
    held.number = JsNumber(2.0);
    let mut lost = record("lost", AnnotationStatus::InProgress, false);
    lost.claimed_by_thread_id = Some("thread-deleted".to_owned());
    lost.number = JsNumber(3.0);
    let mut done = record("done", AnnotationStatus::Done, false);
    done.number = JsNumber(4.0);
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(
            PROJECT,
            vec![
                record("wait", AnnotationStatus::Todo, false),
                held,
                lost,
                done,
            ],
            cx,
        );
    });
    render_frames(cx, mounted.window);
    click_id(cx, &mounted, "browser-annotations-queue".to_owned());

    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        // The claiming thread's title, or a fallback for a thread that is not known here.
        assert!(
            window
                .try_find_by_label("Claimed by Pinned active thread")
                .is_some()
        );
        assert!(
            window
                .try_find_by_label("Claimed by Unknown thread")
                .is_some()
        );
        assert!(
            window
                .try_find_by_label("Annotation #2, Working · Pinned active thread")
                .is_some()
        );
        // Waiting: Claim. In progress: Release and Complete. Done: neither.
        assert!(window.try_find("ann-claim-wait").is_some());
        assert!(window.try_find("ann-release-wait").is_none());
        assert!(window.try_find("ann-claim-held").is_none());
        assert!(window.try_find("ann-release-held").is_some());
        assert!(window.try_find("ann-complete-held").is_some());
        for id in ["ann-claim-done", "ann-release-done", "ann-complete-done"] {
            assert!(window.try_find(id).is_none(), "{id}");
        }
    })
    .expect("mounted window");

    click_id(cx, &mounted, "ann-claim-wait".to_owned());
    let claimed = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Claim { .. }));
    assert_eq!(
        claimed,
        Seen::Claim {
            project: PROJECT.to_owned(),
            id: "wait".to_owned(),
            thread: THREAD.to_owned(),
        },
        "Claim claims it for the thread that owns the tab"
    );
    click_id(cx, &mounted, "ann-release-held".to_owned());
    let released = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Release { .. }));
    assert_eq!(
        released,
        Seen::Release {
            project: PROJECT.to_owned(),
            id: "held".to_owned(),
        },
        "Release frees another thread's claim"
    );
    click_id(cx, &mounted, "ann-complete-lost".to_owned());
    let completed = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Complete { .. }));
    assert_eq!(
        completed,
        Seen::Complete {
            project: PROJECT.to_owned(),
            id: "lost".to_owned(),
        }
    );
    assert_eq!(mounted.error(cx), None);
    let calls = annotation_calls(&quiet(cx, &seen));
    assert!(calls.is_empty(), "one call per click: {calls:?}");
}

/// A refused claim change says which one failed and why.
#[gpui_kit::test]
fn a_refused_claim_change_shows_why(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(cx, DispatchReply::Accept, CreateMode::Refuse);
    let (tab, _) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    let mut log = Vec::new();
    for (change, failed) in [
        (
            conn_state::ClaimChange::Claim,
            "Could not claim the annotation",
        ),
        (
            conn_state::ClaimChange::Release,
            "Could not release the annotation",
        ),
        (
            conn_state::ClaimChange::Complete,
            "Could not complete the annotation",
        ),
    ] {
        mounted.app.update(cx, |app, cx| {
            app.annotation_action_for_test(
                Some(tab),
                AnnotationAction::ChangeClaim {
                    id: "ann-1".to_owned(),
                    change,
                },
                cx,
            );
        });
        wait_for(cx, &seen, &mut log, |e| {
            matches!(
                e,
                Seen::Claim { .. } | Seen::Release { .. } | Seen::Complete { .. }
            )
        });
        let mut error = None;
        for _ in 0..60 {
            cx.run_until_parked();
            error = mounted.error(cx).filter(|error| error.starts_with(failed));
            if error.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let error = error.unwrap_or_else(|| panic!("no error for {change:?}"));
        assert!(error.contains(REFUSAL), "{error}");
    }
}

// ---------------------------------------------------------------------------------------------
// Rows in the pile.
// ---------------------------------------------------------------------------------------------

/// An older server's annotation runs show as plain queued messages, in the server's order, with
/// their message (the server's prompt) as the text and the same actions as every row.
#[gpui_kit::test]
fn legacy_annotation_runs_show_as_queued_messages(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    assert_eq!(
        mounted.rows(cx),
        (0..4).map(queued_run_id).collect::<Vec<_>>()
    );
    // Top to bottom: the last in line sits at the top.
    assert_eq!(
        mounted.row_labels(cx),
        vec![
            "Queued message 4 of 4: Last message".to_owned(),
            "Queued message 3 of 4: 1 annotation is waiting (#7). Act as the orchestrator…"
                .to_owned(),
            "Queued message 2 of 4: First message".to_owned(),
            "Queued message 1 of 4: 1 annotation is waiting (#4). Act as the orchestrator…"
                .to_owned(),
        ]
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find_all_by_label("Steer").len(), 4);
        assert_eq!(window.find_all_by_label("Remove queued message").len(), 4);
        assert_eq!(
            window
                .find_all_by_label("More actions for queued message")
                .len(),
            4
        );
    })
    .expect("mounted window");
}

/// The bin on a legacy annotation row cancels its run (`queued-run.cancel`) like any queued
/// message; it sends no annotation call.
#[gpui_kit::test]
fn the_bin_on_a_legacy_annotation_row_cancels_its_run(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    mounted.click(cx, format!("chat-queue-remove-2-{}", queued_entry_id(2)));
    let mut log = Vec::new();
    let Seen::Dispatch(command) = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)))
    else {
        unreachable!()
    };
    assert_eq!(command["type"], "queued-run.cancel");
    assert_eq!(command["runId"], queued_run_id(2));
    log.extend(quiet(cx, &seen));
    assert_eq!(dispatches(&log).len(), 1, "one command: {log:?}");
    assert!(annotation_calls(&log).is_empty(), "{log:?}");
}

/// A row leaves the pile when its run starts; the rest keep their places.
#[gpui_kit::test]
fn a_row_leaves_the_pile_when_its_run_starts(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    assert_eq!(mounted.rows(cx).len(), 4);
    // The first turn ends and annotation run #4 starts: the server's queue is the other three.
    let mut next = queued_thread(THREAD, true, &MIXED[1..]);
    next.revision += 10;
    mounted.show(cx, THREAD, next);
    assert_eq!(
        mounted.rows(cx),
        (0..3).map(queued_run_id).collect::<Vec<_>>()
    );
    assert!(
        !mounted
            .row_labels(cx)
            .iter()
            .any(|label| label.contains("(#4)")),
        "the started run's row is gone"
    );
}

// ---------------------------------------------------------------------------------------------
// What is gone.
// ---------------------------------------------------------------------------------------------

/// No annotation strip above the composer and no Watch switch in the Browser popover, however
/// many annotations wait.
#[gpui_kit::test]
fn there_is_no_annotation_strip_and_no_watch_switch(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(
            PROJECT,
            vec![
                record("a", AnnotationStatus::Todo, false),
                record("b", AnnotationStatus::Todo, false),
                record("q", AnnotationStatus::Todo, true),
            ],
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    let (_, page) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    cx.update_window(mounted.window, |_, window, cx| {
        window.click("browser-annotations-queue", cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    render_frames(cx, mounted.window);
    assert!(
        cx.update(|cx| page
            .upgrade()
            .expect("alive")
            .read(cx)
            .annotations_for_test()
            .queue_open),
        "the popover is open"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        for gone in [
            "chat-annotations-banner",
            "chat-annotations-banner-send",
            "chat-annotations-banner-stop",
            "annotations-watch-row",
            "annotations-watch-switch",
            "ann-queue-send-waiting",
        ] {
            assert!(window.try_find(gone).is_none(), "{gone} is gone");
        }
        for gone in [
            "Send waiting annotations",
            "Stop watching annotations",
            "Watch",
            "Watching annotations",
        ] {
            assert!(window.try_find_by_label(gone).is_none(), "`{gone}` is gone");
        }
        // Browser uses standalone macOS Annotator, so the in-page Annotate switch is gone too.
        assert!(window.try_find("annotations-annotate-row").is_none());
        assert!(window.try_find("annotations-annotate-switch").is_none());
    })
    .expect("mounted window");
}

// ---------------------------------------------------------------------------------------------
// A thread only uses its own environment's annotations.
// ---------------------------------------------------------------------------------------------

/// A thread of mini's project, as its shell lists it.
fn mini_thread(id: &str, title: &str) -> conn_state::ThreadShell {
    conn_contract::from_json(json!({
        "createdBy": "user", "creationSource": "web", "id": id,
        "projectId": PROJECT, "title": title, "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
        "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": id, "parentThreadId": null,
                     "relationshipToParent": null },
        "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": null,
        "activeRunId": null, "status": "idle", "pendingRuntimeRequest": null,
        "latestVisibleMessage": null, "latestUserMessageAt": null,
        "hasActionableProposedPlan": false, "itemCount": 0, "visibleItemCount": 0,
        "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
        "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null
    }))
    .expect("thread decodes")
}

/// mini's shell: a project with the primary's project id, and its thread `thread-mini`.
fn mini_shell() -> conn_state::ShellState {
    mini_shell_of(vec![mini_thread("thread-mini", "Mini thread")])
}

/// [`mini_shell`] with a second thread, `thread-mini-worker`.
fn mini_shell_with_worker() -> conn_state::ShellState {
    mini_shell_of(vec![
        mini_thread("thread-mini", "Mini thread"),
        mini_thread("thread-mini-worker", "Mini worker"),
    ])
}

fn mini_shell_of(threads: Vec<conn_state::ThreadShell>) -> conn_state::ShellState {
    let project: conn_state::ProjectShell = conn_contract::from_json(json!({
        "id": PROJECT, "title": "Parity on mini", "workspaceRoot": "/Users/mini/parity",
        "defaultModelSelection": null, "scripts": [],
        "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
    }))
    .expect("project decodes");
    let mut mini = conn_state::ShellState::from_parts(vec![project], threads, Vec::new(), Some(9));
    mini.synchronized = true;
    mini
}

fn select_mini(cx: &mut TestAppContext, mounted: &Mounted) {
    mounted.show(cx, "thread-mini", ThreadState::new("thread-mini"));
}

/// The ids of the annotations a Browser or Device panel shows.
fn panel_annotations(cx: &mut TestAppContext, mounted: &Mounted) -> Vec<String> {
    mounted.app.read_with(cx, |app, cx| {
        app.right_panel_for_test()
            .read(cx)
            .annotations_for_test()
            .into_iter()
            .map(|record| record.id)
            .collect()
    })
}

/// A linked environment's thread shows its own server's annotations, never the primary's, even
/// when both environments have a project with the same id.
#[gpui_kit::test]
fn each_environment_shows_its_own_annotations_for_a_shared_project_id(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test(
            "mini",
            server_config(url::Url::parse("http://127.0.0.1:9").expect("a URL")),
            cx,
        );
    });
    let snapshot = |records: Vec<AnnotationRecord>| conn_client::ClientEvent::Annotations {
        project_id: PROJECT.to_owned(),
        annotations: records,
    };
    let primary = |cx: &mut TestAppContext, ids: &[&str]| {
        let records = ids
            .iter()
            .map(|id| record(id, AnnotationStatus::Todo, false))
            .collect();
        mounted.app.update(cx, |app, cx| {
            app.apply_event_for_test(snapshot(records), cx)
        });
        settle_timeline(cx, mounted.window);
    };
    let linked = |cx: &mut TestAppContext, ids: &[&str]| {
        let records = ids
            .iter()
            .map(|id| record(id, AnnotationStatus::Todo, false))
            .collect();
        mounted.app.update(cx, |app, cx| {
            app.apply_linked_event_for_test("mini", snapshot(records), cx);
        });
        settle_timeline(cx, mounted.window);
    };

    primary(cx, &["p1"]);
    assert_eq!(panel_annotations(cx, &mounted), ["p1"]);

    select_mini(cx, &mounted);
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "no stale primary list"
    );
    primary(cx, &["p1", "p2"]);
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "the primary's update is not mini's"
    );
    linked(cx, &["m1", "m2"]);
    assert_eq!(panel_annotations(cx, &mounted), ["m1", "m2"]);

    mounted.show(cx, THREAD, kitchen_sink_thread());
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "no stale mini list"
    );
    primary(cx, &["p1"]);
    linked(cx, &["m1"]);
    assert_eq!(panel_annotations(cx, &mounted), ["p1"]);
}

/// A linked environment's claim holder that is not the open thread is renamed: the popover and
/// pins show the new title without waiting for the open thread to change.
#[gpui_kit::test]
fn a_renamed_linked_claim_holder_shows_its_new_title(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell_with_worker(), cx);
        app.connect_linked_for_test(
            "mini",
            server_config(url::Url::parse("http://127.0.0.1:9").expect("a URL")),
            cx,
        );
    });
    select_mini(cx, &mounted);
    let mut held = record("held", AnnotationStatus::InProgress, false);
    held.claimed_by_thread_id = Some("thread-mini-worker".to_owned());
    mounted.app.update(cx, |app, cx| {
        app.apply_linked_event_for_test(
            "mini",
            conn_client::ClientEvent::Annotations {
                project_id: PROJECT.to_owned(),
                annotations: vec![held],
            },
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    let claimers = |cx: &mut TestAppContext| {
        mounted.app.read_with(cx, |app, cx| {
            app.right_panel_for_test()
                .read(cx)
                .annotation_claimers_for_test()
        })
    };
    assert_eq!(
        claimers(cx).get("thread-mini-worker").map(String::as_str),
        Some("Mini worker")
    );

    let renamed: conn_state::ShellStreamItem = conn_contract::from_json(json!({
        "kind": "thread.updated", "sequence": 10, "location": "active",
        "thread": conn_contract::to_json(&mini_thread("thread-mini-worker", "Renamed worker")),
    }))
    .expect("a thread update decodes");
    mounted.app.update(cx, |app, cx| {
        app.apply_linked_shell_batch_for_test("mini", vec![renamed], cx);
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        claimers(cx).get("thread-mini-worker").map(String::as_str),
        Some("Renamed worker"),
        "the rename reaches the annotation panels"
    );
}

/// Two environments with the same project id: pins are created, claimed and removed on the
/// server of the thread that owns the panel only, and a claim names that server's thread.
#[gpui_kit::test]
fn pins_go_to_the_owning_threads_environment_for_a_shared_project_id(cx: &mut TestAppContext) {
    let (mounted, primary) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let (mini_url, mini) = spawn_mock_server(DispatchReply::Accept);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test("mini", server_config(mini_url), cx);
    });
    let (mut on_primary, mut on_mini) = (Vec::new(), Vec::new());
    let pin_and_remove =
        |cx: &mut TestAppContext, server: &std::sync::mpsc::Receiver<Seen>, log: &mut Vec<Seen>| {
            mounted.app.update(cx, |app, cx| {
                app.annotation_action_for_test(
                    None,
                    AnnotationAction::Create {
                        capture: capture("capture-1", "Tighten the header"),
                        reply: None,
                    },
                    cx,
                );
            });
            wait_for(cx, server, log, |e| matches!(e, Seen::Create { .. }));
            mounted.app.update(cx, |app, cx| {
                app.annotation_action_for_test(
                    None,
                    AnnotationAction::ChangeClaim {
                        id: "capture-1".to_owned(),
                        change: conn_state::ClaimChange::Claim,
                    },
                    cx,
                );
            });
            wait_for(cx, server, log, |e| matches!(e, Seen::Claim { .. }));
            mounted.app.update(cx, |app, cx| {
                app.annotation_action_for_test(
                    None,
                    AnnotationAction::Remove {
                        ids: vec!["capture-1".to_owned()],
                    },
                    cx,
                );
            });
            wait_for(cx, server, log, |e| matches!(e, Seen::Remove { .. }));
        };

    wait_for(cx, &primary, &mut on_primary, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    pin_and_remove(cx, &primary, &mut on_primary);
    select_mini(cx, &mounted);
    wait_for(cx, &mini, &mut on_mini, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    pin_and_remove(cx, &mini, &mut on_mini);
    on_primary.extend(quiet(cx, &primary));
    on_mini.extend(quiet(cx, &mini));

    let claim = |thread: &str| Seen::Claim {
        project: PROJECT.to_owned(),
        id: "capture-1".to_owned(),
        thread: thread.to_owned(),
    };
    let remove = Seen::Remove {
        project: PROJECT.to_owned(),
        ids: vec!["capture-1".to_owned()],
    };
    assert_eq!(
        annotation_calls(&on_primary),
        vec![created_in_thread(THREAD), claim(THREAD), remove.clone()],
        "the primary server hears only its own thread's pin"
    );
    assert_eq!(
        annotation_calls(&on_mini),
        vec![
            created_in_thread("thread-mini"),
            claim("thread-mini"),
            remove
        ],
        "mini hears only its own thread's pin"
    );
}

// ---------------------------------------------------------------------------------------------
// Who sees a pin.
// ---------------------------------------------------------------------------------------------

/// A waiting pin made in thread `thread`.
fn thread_pin(id: &str, thread: &str) -> AnnotationRecord {
    AnnotationRecord {
        source_thread_id: Some(thread.to_owned()),
        ..record(id, AnnotationStatus::Todo, false)
    }
}

/// A waiting pin made in new-thread draft `draft`.
fn draft_pin(id: &str, draft: &str) -> AnnotationRecord {
    AnnotationRecord {
        source_draft_id: Some(draft.to_owned()),
        ..record(id, AnnotationStatus::Todo, false)
    }
}

/// A thread sees its own pins and the project's legacy, ownerless ones, never a sibling
/// thread's or a draft's. Switching to a sibling of the same project recomputes the list from
/// the same subscription: the sibling sees its pins, and the legacy ones still show.
#[gpui_kit::test]
fn annotation_queue_a_thread_sees_its_own_and_legacy_pins_never_a_siblings(
    cx: &mut TestAppContext,
) {
    let mounted = mount(cx);
    let records = vec![
        thread_pin("own", THREAD),
        thread_pin("sibling", OTHER_THREAD),
        record("legacy", AnnotationStatus::Todo, false),
        draft_pin("unsent", "draft-elsewhere"),
    ];
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(PROJECT, records, cx);
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(panel_annotations(cx, &mounted), ["own", "legacy"]);

    mounted.show(cx, OTHER_THREAD, ThreadState::new(OTHER_THREAD));
    assert_eq!(
        panel_annotations(cx, &mounted),
        ["sibling", "legacy"],
        "the sibling sees its own pins and the legacy one, not the first thread's"
    );

    mounted.show(cx, THREAD, kitchen_sink_thread());
    assert_eq!(panel_annotations(cx, &mounted), ["own", "legacy"]);
}

/// A claim held by a sibling's hidden pin does not make that sibling a shown claim holder.
#[gpui_kit::test]
fn annotation_queue_a_hidden_siblings_claim_names_no_claimer(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    let mut held = thread_pin("held", OTHER_THREAD);
    held.status = AnnotationStatus::InProgress;
    held.claimed_by_thread_id = Some(OTHER_THREAD.to_owned());
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(PROJECT, vec![held], cx);
    });
    settle_timeline(cx, mounted.window);
    let claimers = mounted.app.read_with(cx, |app, cx| {
        app.right_panel_for_test()
            .read(cx)
            .annotation_claimers_for_test()
    });
    assert!(panel_annotations(cx, &mounted).is_empty());
    assert!(
        claimers.is_empty(),
        "no claimer of a pin that does not show: {claimers:?}"
    );
}

/// An open new-thread draft sees its own pins and the legacy ones, never a thread's or another
/// draft's.
#[gpui_kit::test]
fn annotation_queue_a_draft_sees_its_own_and_legacy_pins(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    open_draft_browser(cx, &mounted);
    let draft = mounted
        .app
        .read_with(cx, |app, _| app.open_draft_id_for_test())
        .expect("a draft is open");
    let records = vec![
        draft_pin("mine", &draft),
        draft_pin("other-draft", "draft-elsewhere"),
        thread_pin("thread", THREAD),
        record("legacy", AnnotationStatus::Todo, false),
    ];
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(PROJECT, records, cx);
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(panel_annotations(cx, &mounted), ["mine", "legacy"]);
}

/// With neither a thread nor a draft open the panel has no owner: the pin is refused with the
/// not-connected reason, and no ownerless `annotations.create` is sent.
#[gpui_kit::test]
fn annotation_queue_a_pin_without_an_owner_is_never_sent(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    mounted
        .app
        .update(cx, |app, cx| app.clear_thread_for_test(cx));
    settle_timeline(cx, mounted.window);
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            None,
            AnnotationAction::Create {
                capture: capture("orphan", "Nobody owns this"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        *replied.borrow(),
        vec![Err(
            "Could not save the annotation: not connected.".to_owned()
        )]
    );
    log.extend(quiet(cx, &seen));
    let calls = annotation_calls(&log);
    assert!(calls.is_empty(), "no ownerless create: {calls:?}");
}

/// Two environments share a project id and thread ids can collide across them: each thread
/// sees only its own environment's pins that it made, plus that environment's legacy ones.
#[gpui_kit::test]
fn annotation_queue_linked_environments_sharing_a_project_id_scope_pins_by_owner(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test(
            "mini",
            server_config(url::Url::parse("http://127.0.0.1:9").expect("a URL")),
            cx,
        );
    });
    let snapshot = |records: Vec<AnnotationRecord>| conn_client::ClientEvent::Annotations {
        project_id: PROJECT.to_owned(),
        annotations: records,
    };
    let primary = |cx: &mut TestAppContext| {
        let records = vec![
            thread_pin("p-own", THREAD),
            thread_pin("p-mini-named", "thread-mini"),
            record("p-legacy", AnnotationStatus::Todo, false),
        ];
        mounted.app.update(cx, |app, cx| {
            app.apply_event_for_test(snapshot(records), cx)
        });
        settle_timeline(cx, mounted.window);
    };
    let linked = |cx: &mut TestAppContext| {
        let records = vec![
            thread_pin("m-own", "thread-mini"),
            thread_pin("m-selected-named", THREAD),
            record("m-legacy", AnnotationStatus::Todo, false),
        ];
        mounted.app.update(cx, |app, cx| {
            app.apply_linked_event_for_test("mini", snapshot(records), cx);
        });
        settle_timeline(cx, mounted.window);
    };

    primary(cx);
    linked(cx);
    assert_eq!(panel_annotations(cx, &mounted), ["p-own", "p-legacy"]);

    select_mini(cx, &mounted);
    primary(cx);
    linked(cx);
    assert_eq!(
        panel_annotations(cx, &mounted),
        ["m-own", "m-legacy"],
        "mini's thread sees its own pins on mini, never the primary's thread-mini pin"
    );

    mounted.show(cx, THREAD, kitchen_sink_thread());
    linked(cx);
    primary(cx);
    assert_eq!(panel_annotations(cx, &mounted), ["p-own", "p-legacy"]);
}

// ---------------------------------------------------------------------------------------------
// Task previews from a pinned page.
// ---------------------------------------------------------------------------------------------

/// A pin's capture names the page it was made on, a privileged-looking task preview included.
/// That address is never a destination: saving the pin opens no tab, and opening the task's
/// preview from the same panel loads only the address Hub's fresh read names.
#[gpui_kit::test]
fn annotation_queue_capture_urls_never_open_a_task_preview(cx: &mut TestAppContext) {
    use super::browser_tabs::{
        HubTasks, PREVIEW_TASK, mount_preview_app, settle_preview, shown_targets, task_reply,
    };
    const CAPTURED: &str = "https://task-629.orbit.test";
    const FRESH: &str = "https://task-629-b.orbit.test";
    let hub = HubTasks::new(vec![task_reply(THREAD, Some((FRESH, "nick")))]);
    let (window, app) = mount_preview_app(cx, &hub);
    let (tab, _) = open_thread_browser(cx, window, &app, THREAD);
    let before = shown_targets(cx, &app);

    let mut wire = capture_json("ann-preview", "Check the preview");
    wire["url"] = json!(CAPTURED);
    wire["pathname"] = json!("/");
    let pinned: conn_contract::AnnotationCapture =
        conn_contract::from_json(wire).expect("a capture decodes");
    app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::Create {
                capture: pinned.clone(),
                reply: None,
            },
            cx,
        );
    });
    render_frames(cx, window);
    assert_eq!(
        shown_targets(cx, &app),
        before,
        "saving a pin navigates nothing"
    );
    assert!(hub.reads().is_empty(), "nor reads a task");

    // A capture is never a preview the user chose: passing its address as one is refused,
    // since Hub now names another.
    let forged = conn_desktop::orbit::tasks::TaskPreview {
        url: pinned.url.clone().expect("the capture names its page"),
        node: "nick".to_owned(),
    };
    app.update(cx, |app, cx| {
        app.open_task_preview_from(Some(tab), PREVIEW_TASK, Some(forged), cx);
    });
    let outcome = settle_preview(cx, window, &app);
    assert!(outcome.is_err_and(|error| error.contains("changed")));
    assert_eq!(shown_targets(cx, &app), before);

    // Without one, the panel opens what Hub names, never the captured page.
    let hub = HubTasks::new(vec![task_reply(THREAD, Some((FRESH, "nick")))]);
    let client = conn_desktop::orbit::OrbitTasksClient::new(hub);
    app.update(cx, |app, cx| {
        app.set_task_preview_client_for_test(client);
        app.open_task_preview_from(Some(tab), PREVIEW_TASK, None, cx);
    });
    assert_eq!(settle_preview(cx, window, &app), Ok(FRESH.to_owned()));
    let targets = shown_targets(cx, &app);
    assert!(targets.iter().all(|t| t.as_deref() != Some(CAPTURED)));
    assert_eq!(targets.last().and_then(Option::as_deref), Some(FRESH));
}

/// A panel no thread owns (none is shown) asks Hub nothing and opens nothing.
#[gpui_kit::test]
fn annotation_queue_a_panel_without_a_thread_opens_no_task_preview(cx: &mut TestAppContext) {
    use super::browser_tabs::{
        HubTasks, PREVIEW_TASK, cached_preview, mount_preview_app, settle_preview, task_reply,
    };
    let hub = HubTasks::new(vec![task_reply(
        THREAD,
        Some(("https://x.orbit.test", "nick")),
    )]);
    let (window, app) = mount_preview_app(cx, &hub);
    app.update(cx, |app, cx| {
        app.clear_thread_for_test(cx);
        app.open_task_preview_from(None, PREVIEW_TASK, Some(cached_preview()), cx);
    });
    let outcome = settle_preview(cx, window, &app);
    assert!(outcome.is_err_and(|error| error.contains("no thread")));
    assert!(hub.reads().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Move to… (8D-1b Pt2): an Orbit-managed pin moves through the Hub's `annotation:reassign`.
// ---------------------------------------------------------------------------------------------

mod move_to {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
    use conn_desktop::orbit::{
        GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitFleet,
        OrbitServerTarget, OrbitTargetKind,
    };

    use super::*;
    use crate::panels::annotations::{AnnotationMoves, MoveDestination};
    use crate::ui_tests::linked_environments::{node_target, unlinked_instance};
    use crate::ui_tests::server_config_of;

    /// The Orbit Project the Instances serve, and another one.
    const ORBIT_PROJECT: i64 = 78;
    const OTHER_ORBIT_PROJECT: i64 = 99;
    /// The Station project of each Instance's Orbit workspace, and a local one beside it.
    const WS: &str = "proj-ws";
    const LOCAL: &str = "proj-local";

    /// A scripted Gateway: answers each request in turn and keeps what was sent.
    #[derive(Default)]
    struct Hub {
        replies: Mutex<VecDeque<(u16, Value)>>,
        seen: Mutex<Vec<GatewayRequest>>,
    }

    impl Hub {
        fn answering(replies: Vec<(u16, Value)>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::default(),
            })
        }

        fn seen(&self) -> Vec<GatewayRequest> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    impl GatewayTransport for Hub {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request);
            let next = self
                .replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .map(|(status, body)| GatewayResponse {
                    status,
                    body: body.to_string(),
                })
                .ok_or_else(|| GatewayError::Network("no script".to_owned()));
            Box::pin(async move { next })
        }
    }

    fn instance(target: &str, orbit_project: i64) -> OrbitServerTarget {
        let mut target = unlinked_instance(target);
        if let OrbitTargetKind::Instance { project_id, .. } = &mut target.kind {
            *project_id = Some(orbit_project);
        }
        target
    }

    fn project(id: &str, root: &str) -> conn_state::ProjectShell {
        conn_contract::from_json(json!({
            "id": id, "title": id, "workspaceRoot": root,
            "defaultModelSelection": null, "scripts": [],
            "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
        }))
        .expect("project decodes")
    }

    fn thread(id: &str, title: &str, project_id: &str) -> conn_state::ThreadShell {
        let mut thread = mini_thread(id, title);
        thread.project_id = project_id.to_owned();
        thread
    }

    /// An environment's shell: its Orbit workspace project (`root`), a local project, and
    /// `threads` as `(id, title, project)`.
    fn shell(root: &str, threads: &[(&str, &str, &str)]) -> conn_state::ShellState {
        let threads = threads
            .iter()
            .map(|(id, title, project)| thread(id, title, project))
            .collect();
        let mut shell = conn_state::ShellState::from_parts(
            vec![project(WS, root), project(LOCAL, "/Users/me/local")],
            threads,
            Vec::new(),
            Some(3),
        );
        shell.synchronized = true;
        shell
    }

    /// Linked environments, by Orbit target id:
    /// - `task-a`, Instance of Orbit Project 78, reports `env-a-server`: `thread-a1` (shown),
    ///   `thread-a2` and `thread-a-local` in the local project;
    /// - `task-b`, Instance of Orbit Project 78 on a macOS guest, reports `env-b-server`;
    /// - `task-c`, Instance of another Orbit Project, reports `env-c-server`;
    /// - `task-d`, Instance of Orbit Project 78 whose server has not reported its id;
    /// - `node-e`, a Node serving no Orbit Project, reports `env-e-server`.
    fn mount_fleet(cx: &mut TestAppContext) -> Mounted {
        let mounted = mount(cx);
        mounted.app.update(cx, |app, cx| {
            app.set_fleet_for_test(OrbitFleet {
                nodes: vec![node_target("node-e")],
                instances: vec![
                    instance("task-a", ORBIT_PROJECT),
                    instance("task-b", ORBIT_PROJECT),
                    instance("task-c", OTHER_ORBIT_PROJECT),
                    instance("task-d", ORBIT_PROJECT),
                ],
                ..OrbitFleet::default()
            });
            let environments: [(&str, &str, &[(&str, &str, &str)]); 5] = [
                (
                    "task-a",
                    "/srv/workspace",
                    &[
                        ("thread-a1", "A1", WS),
                        ("thread-a2", "A2", WS),
                        ("thread-a-local", "A local", LOCAL),
                    ],
                ),
                (
                    "task-b",
                    "/Users/Shared/srv/workspace/",
                    &[("thread-b1", "B1", WS)],
                ),
                ("task-c", "/srv/workspace", &[("thread-c1", "C1", WS)]),
                ("task-d", "/srv/workspace", &[("thread-d1", "D1", WS)]),
                ("node-e", "/srv/workspace", &[("thread-e1", "E1", WS)]),
            ];
            for (target, root, threads) in environments {
                app.add_linked_shell_for_test(target, target, shell(root, threads), cx);
            }
            for (target, reported) in [
                ("task-a", "env-a-server"),
                ("task-b", "env-b-server"),
                ("task-c", "env-c-server"),
                ("node-e", "env-e-server"),
            ] {
                app.set_linked_config_for_test(target, server_config_of(reported));
            }
        });
        mounted
    }

    /// A waiting pin of `thread` with Hub id `id` at `revision`.
    fn hub_pin(id: &str, thread: &str, revision: f64) -> AnnotationRecord {
        AnnotationRecord {
            project_id: WS.to_owned(),
            revision: JsNumber(revision),
            ..thread_pin(id, thread)
        }
    }

    fn show_with(
        cx: &mut TestAppContext,
        mounted: &Mounted,
        thread: &str,
        pins: Vec<AnnotationRecord>,
    ) {
        mounted.show(cx, thread, ThreadState::new(thread));
        mounted.app.update(cx, |app, cx| {
            app.set_annotations_for_test(WS, pins, cx);
        });
        settle_timeline(cx, mounted.window);
    }

    fn moves(cx: &mut TestAppContext, mounted: &Mounted) -> AnnotationMoves {
        mounted.app.read_with(cx, |app, cx| {
            app.right_panel_for_test()
                .read(cx)
                .annotation_moves_for_test()
        })
    }

    fn reassign(id: &str, revision: i64, environment: &str, thread: &str) -> AnnotationAction {
        AnnotationAction::Reassign {
            id: id.to_owned(),
            expected_revision: revision,
            to_environment_id: environment.to_owned(),
            to_thread_id: thread.to_owned(),
        }
    }

    fn act(cx: &mut TestAppContext, mounted: &Mounted, action: AnnotationAction) {
        mounted.app.update(cx, |app, cx| {
            app.annotation_action_for_test(None, action, cx);
        });
        settle_timeline(cx, mounted.window);
    }

    fn install(cx: &mut TestAppContext, mounted: &Mounted, hub: &Arc<Hub>) {
        let transport: Arc<dyn GatewayTransport> = hub.clone();
        mounted.app.update(cx, |app, _| {
            app.install_annotation_gateway_for_test(transport);
        });
    }

    /// Only live threads of the same Orbit Project on environments with a known
    /// server-reported id are offered, each named by that id, never by its Orbit target id.
    #[gpui_kit::test]
    fn annotation_move_targets_are_the_same_orbit_projects_threads(cx: &mut TestAppContext) {
        let mounted = mount_fleet(cx);
        show_with(
            cx,
            &mounted,
            "thread-a1",
            vec![hub_pin("41", "thread-a1", 3.0)],
        );
        assert_eq!(
            moves(cx, &mounted),
            AnnotationMoves {
                owner_thread: Some("thread-a1".to_owned()),
                destinations: vec![
                    MoveDestination {
                        environment_id: "env-a-server".to_owned(),
                        thread_id: "thread-a2".to_owned(),
                        title: "A2".to_owned(),
                        environment_label: None,
                    },
                    MoveDestination {
                        environment_id: "env-b-server".to_owned(),
                        thread_id: "thread-b1".to_owned(),
                        title: "B1".to_owned(),
                        environment_label: Some("task-b".to_owned()),
                    },
                ],
                unavailable: None,
            },
            "not the shown thread, a local project's, another Orbit Project's, a Node's, an \
             unknown environment's or the primary's unmanaged threads"
        );
    }

    /// An Orbit-managed environment whose server has not reported its id offers no move; an
    /// unmanaged project offers none at all, even for a numeric id at revision 1 or more.
    #[gpui_kit::test]
    fn annotation_moves_need_a_known_environment_and_a_managed_project(cx: &mut TestAppContext) {
        let mounted = mount_fleet(cx);
        show_with(
            cx,
            &mounted,
            "thread-d1",
            vec![hub_pin("41", "thread-d1", 3.0)],
        );
        let unknown = moves(cx, &mounted);
        assert!(unknown.unavailable.is_some(), "{unknown:?}");
        assert!(unknown.destinations.is_empty());

        for (thread, project) in [
            ("thread-a-local", LOCAL),
            ("thread-e1", WS),
            ("thread-c1", WS),
        ] {
            mounted.show(cx, thread, ThreadState::new(thread));
            let pin = AnnotationRecord {
                project_id: project.to_owned(),
                ..hub_pin("7", thread, 2.0)
            };
            mounted.app.update(cx, |app, cx| {
                app.set_annotations_for_test(project, vec![pin], cx);
            });
            settle_timeline(cx, mounted.window);
            let shown = moves(cx, &mounted);
            if thread == "thread-c1" {
                // Managed, but alone in its Orbit Project here: nothing to move to.
                assert!(shown.destinations.is_empty(), "{shown:?}");
            } else {
                assert_eq!(shown, AnnotationMoves::default(), "{thread}");
            }
        }

        // The primary's kitchen sink is an unmanaged local project.
        mounted.show(cx, THREAD, kitchen_sink_thread());
        mounted.app.update(cx, |app, cx| {
            let pin = AnnotationRecord {
                revision: JsNumber(2.0),
                ..thread_pin("7", THREAD)
            };
            app.set_annotations_for_test(PROJECT, vec![pin], cx);
        });
        settle_timeline(cx, mounted.window);
        assert_eq!(moves(cx, &mounted), AnnotationMoves::default());
    }

    /// The move sends the server-reported ids of both threads and the pin's revision; the pin
    /// leaves the shown thread's list at once.
    #[gpui_kit::test]
    fn annotation_a_moved_pin_leaves_the_thread(cx: &mut TestAppContext) {
        let mounted = mount_fleet(cx);
        let hub = Hub::answering(vec![(200, json!({"data": {"id": 41, "revision": 4}}))]);
        install(cx, &mounted, &hub);
        show_with(
            cx,
            &mounted,
            "thread-a1",
            vec![
                hub_pin("41", "thread-a1", 3.0),
                hub_pin("50", "thread-a1", 1.0),
            ],
        );
        assert_eq!(panel_annotations(cx, &mounted), ["41", "50"]);

        act(cx, &mounted, reassign("41", 3, "env-b-server", "thread-b1"));

        let seen = hub.seen();
        assert_eq!(seen.len(), 1);
        let request = &seen[0];
        assert!(request.root);
        assert_eq!(request.method, GatewayMethod::Post);
        assert_eq!(request.path, "/annotations/41/reassign");
        let body: Value =
            serde_json::from_str(request.body.as_deref().expect("a body")).expect("JSON");
        assert_eq!(
            body,
            json!({
                "environment_id": "env-a-server",
                "thread_id": "thread-a1",
                "expected_revision": 3,
                "to": {"environment_id": "env-b-server", "thread_id": "thread-b1"},
            })
        );
        assert_eq!(panel_annotations(cx, &mounted), ["50"]);
        assert_eq!(mounted.error(cx), None);
    }

    /// Every refusal, and no answer, keeps the pin as it was and says why.
    #[gpui_kit::test]
    fn annotation_a_refused_move_keeps_the_pin(cx: &mut TestAppContext) {
        let mounted = mount_fleet(cx);
        let refusal = |status: u16, code: &str, details: Value| {
            (
                status,
                json!({"error": {"code": code, "message": "No.", "details": details}}),
            )
        };
        let hub = Hub::answering(vec![
            refusal(
                409,
                "annotation.revision_conflict",
                json!({"current_revision": 5}),
            ),
            refusal(409, "annotations.task_archived", Value::Null),
            refusal(404, "not_found", Value::Null),
            refusal(403, "node_access.required", Value::Null),
            refusal(
                422,
                "validation.failed",
                json!({"to.thread_id": ["is invalid"]}),
            ),
        ]);
        install(cx, &mounted, &hub);
        show_with(
            cx,
            &mounted,
            "thread-a1",
            vec![hub_pin("41", "thread-a1", 3.0)],
        );

        for expected in [
            "changed",
            "archived",
            "no longer finds",
            "node access",
            "invalid",
        ] {
            mounted.chat.update(cx, |chat, cx| chat.set_error(None, cx));
            act(cx, &mounted, reassign("41", 3, "env-a-server", "thread-a2"));
            assert_eq!(panel_annotations(cx, &mounted), ["41"], "{expected}");
            let error = mounted.error(cx).expect("an error shows");
            assert!(error.contains(expected), "{expected}: {error}");
        }
        // No answer at all: the script is empty.
        mounted.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        act(cx, &mounted, reassign("41", 3, "env-a-server", "thread-a2"));
        assert_eq!(panel_annotations(cx, &mounted), ["41"]);
        assert!(
            mounted
                .error(cx)
                .is_some_and(|e| e.contains("did not answer"))
        );
        assert_eq!(hub.seen().len(), 6);
    }

    /// A destination outside the offered list, a stale revision or another thread's pin is
    /// refused before anything is sent.
    #[gpui_kit::test]
    fn annotation_a_move_the_popover_did_not_offer_is_never_sent(cx: &mut TestAppContext) {
        let mounted = mount_fleet(cx);
        let hub = Hub::answering(Vec::new());
        install(cx, &mounted, &hub);
        let mut legacy = hub_pin("60", "thread-a1", 1.0);
        legacy.source_thread_id = None;
        show_with(
            cx,
            &mounted,
            "thread-a1",
            vec![hub_pin("41", "thread-a1", 3.0), legacy],
        );
        for action in [
            reassign("41", 3, "env-c-server", "thread-c1"),
            reassign("41", 3, "task-b", "thread-b1"),
            reassign("41", 3, "env-a-server", "thread-a-local"),
            reassign("41", 3, "env-a-server", "thread-a1"),
            reassign("41", 2, "env-b-server", "thread-b1"),
            reassign("60", 1, "env-b-server", "thread-b1"),
            reassign("missing", 1, "env-b-server", "thread-b1"),
        ] {
            mounted.chat.update(cx, |chat, cx| chat.set_error(None, cx));
            act(cx, &mounted, action.clone());
            assert!(mounted.error(cx).is_some(), "{action:?}");
        }
        assert!(hub.seen().is_empty());
        assert_eq!(panel_annotations(cx, &mounted), ["41", "60"]);
    }
}
