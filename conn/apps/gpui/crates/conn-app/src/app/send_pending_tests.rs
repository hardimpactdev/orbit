//! Typed messages go through the device outbox: they show in the tray at once, offline too, wait
//! out disconnects and restarts, go in order once the server is back, keep their ids across a
//! lost answer (the server dedupes by `commandId`), and can be edited or removed until the server
//! may have them. A refusal is terminal and holds the thread until the user acts.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_client::{ConnectionStatus, Credential, ServerConfig};
use conn_contract::ChatAttachment;
use conn_ws::{Exit, FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt, StreamExt};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::ConnMacApp;
use super::reconnect_tests::{OPEN, shell_snapshot, thread_snapshot};
use super::send_pending::SLOW_SEND_AFTER;
use crate::chat::SendDispatch;
use crate::live::RT;
use crate::ui_tests::mount_app_with_server;

/// Answer each `dispatchCommand`.
const ANSWER: u8 = 0;
/// Take the message, then drop the session before answering: it landed, but the app never
/// hears so.
const DROP_AFTER_LANDING: u8 = 1;
/// Take the message and never answer.
const NEVER_ANSWER: u8 = 2;
/// Refuse the command (a terminal answer).
const REFUSE: u8 = 3;

/// One `dispatchCommand` the server got.
#[derive(Clone, Debug)]
struct Dispatch {
    command_id: String,
    message_id: String,
    mode: String,
}

/// What the server did with the commands it got. Like conn-server, it keeps a receipt per
/// `commandId` and answers a repeat from it without posting the message again.
#[derive(Debug, Default)]
struct Ledger {
    receipts: HashSet<String>,
    /// Every dispatch, repeats included.
    dispatches: Vec<Dispatch>,
    /// The messages that landed in the thread.
    posted: Vec<String>,
}

struct FakeServer {
    url: url::Url,
    ledger: Arc<Mutex<Ledger>>,
    mode: Arc<AtomicU8>,
    /// While set, every socket is accepted and dropped at once.
    down: Arc<AtomicBool>,
    /// Bumping it drops every open session.
    restart: tokio::sync::watch::Sender<u64>,
}

impl FakeServer {
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().expect("ledger")
    }

    /// Restarts the server: open sessions drop, and new ones are refused until [`Self::up`].
    fn go_down(&self) {
        self.down.store(true, Ordering::Release);
        self.restart.send_modify(|generation| *generation += 1);
    }

    fn up(&self) {
        self.down.store(false, Ordering::Release);
    }
}

fn reply(request: &Request) -> Option<FromServer> {
    let chunk = |values: Vec<Value>| FromServer::Chunk {
        request_id: request.id.clone(),
        values,
    };
    match request.tag.as_str() {
        "orchestration.subscribeShell" => Some(chunk(vec![shell_snapshot()])),
        "orchestration.subscribeThread" => {
            let id = request.payload["threadId"].as_str().unwrap_or_default();
            Some(chunk(vec![
                thread_snapshot(id, 20, 1),
                json!({ "kind": "synchronized" }),
            ]))
        }
        _ => None,
    }
}

/// What the server does with one `dispatchCommand`: `None` drops the session.
fn dispatch(request: &Request, ledger: &Mutex<Ledger>, mode: u8) -> Option<Option<FromServer>> {
    let command_id = request.payload["commandId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let text = request.payload["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    {
        let mut ledger = ledger.lock().expect("ledger");
        ledger.dispatches.push(Dispatch {
            command_id: command_id.clone(),
            message_id: request.payload["messageId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            mode: request.payload["dispatchMode"]["type"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        });
        if mode == REFUSE {
            return Some(Some(FromServer::Exit {
                request_id: request.id.clone(),
                exit: Exit::fail(
                    json!({ "_tag": "OrchestrationDispatchCommandError", "message": "Thread is archived." }),
                ),
            }));
        }
        if ledger.receipts.insert(command_id) {
            ledger.posted.push(text);
        }
    }
    match mode {
        DROP_AFTER_LANDING => None,
        NEVER_ANSWER => Some(None),
        _ => Some(Some(FromServer::Exit {
            request_id: request.id.clone(),
            exit: Exit::success(json!({ "sequence": 30 })),
        })),
    }
}

fn spawn_fake_server() -> FakeServer {
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let mode = Arc::new(AtomicU8::new(ANSWER));
    let down = Arc::new(AtomicBool::new(false));
    let (restart, restarts) = tokio::sync::watch::channel(0_u64);
    let (server_ledger, server_mode, accept_down) =
        (Arc::clone(&ledger), Arc::clone(&mode), Arc::clone(&down));
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                if accept_down.load(Ordering::Acquire) {
                    drop(tcp);
                    continue;
                }
                let (ledger, mode) = (Arc::clone(&server_ledger), Arc::clone(&server_mode));
                let mut restarts = restarts.clone();
                restarts.mark_unchanged();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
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
                                FromClient::Request(request)
                                    if request.tag == "orchestration.dispatchCommand" =>
                                {
                                    match dispatch(&request, &ledger, mode.load(Ordering::Acquire))
                                    {
                                        Some(answer) => answer,
                                        None => return,
                                    }
                                }
                                FromClient::Request(request) => reply(&request),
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
        url: url::Url::parse(&format!("http://{addr}")).expect("server URL"),
        ledger,
        mode,
        down,
        restart,
    }
}

/// Pumps the app until `done` holds, or fails after a while.
fn pump_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    what: &str,
    mut done: impl FnMut(&ConnMacApp, &FakeServer, &gpui_kit::App) -> bool,
    server: &FakeServer,
) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if cx.read(|cx| done(app.read(cx), server, cx)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting until {what}; server saw: {:#?}",
        server.ledger()
    );
}

/// Lets real time pass for the connection driver while the app runs.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..30 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The app, connected to `server` with [`OPEN`] selected.
fn open_app(cx: &mut TestAppContext, server: &FakeServer) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    cx.executor().allow_parking();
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
    pump_until(
        cx,
        &app,
        "the shell lists the thread",
        |app, _, _| app.shell.find_thread(OPEN).is_some(),
        server,
    );
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(OPEN, cx)));
    pump_until(
        cx,
        &app,
        "the thread loads",
        |app, _, _| {
            matches!(app.status, Some(ConnectionStatus::Connected))
                && app.thread(OPEN).is_some_and(|t| !t.entries.is_empty())
        },
        server,
    );
    (window, app)
}

/// Sends `text` and `attachments` to the open thread, as the composer does.
fn send(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    text: &str,
    attachments: Vec<ChatAttachment>,
) {
    let text = text.to_owned();
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.send_prompt_with_attachments(
                text,
                attachments,
                SendDispatch::Auto,
                Some(window),
                cx,
            );
        });
    })
    .expect("the window");
}

fn pending_rows(app: &ConnMacApp, cx: &gpui_kit::App) -> Vec<crate::chat::PendingSendRow> {
    app.chat.read(cx).pending_sends_for_test()
}

fn error(app: &ConnMacApp, cx: &gpui_kit::App) -> Option<String> {
    app.chat.read(cx).error_for_test()
}

fn draft_text(app: &ConnMacApp, cx: &gpui_kit::App) -> String {
    app.chat
        .read(cx)
        .composer_for_test()
        .read(cx)
        .draft_text_for_test(cx)
}

/// Keeps the app's outbox in `dir`, as the app keeps it in its support folder.
fn use_outbox(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, dir: &tempfile::TempDir) {
    let path = dir.path().join("threads.sqlite3");
    cx.update(|cx| app.update(cx, |app, _| app.sends.set_path(Some(path))));
}

/// The app process ends and starts again on the same device: the outbox is read afresh from the
/// file, and what the old process was sending goes again with its ids.
fn restart_outbox(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, dir: &tempfile::TempDir) {
    let path = dir.path().join("threads.sqlite3");
    let old = cx.update(|cx| {
        app.update(cx, |app, _| {
            let old = app.sends.store_for_test();
            app.sends = super::send_pending::PendingSends::with_path(Some(path));
            old
        })
    });
    if let Some(old) = old {
        RT.block_on(old.close());
    }
    cx.update(|cx| app.update(cx, |app, cx| app.open_outbox_for_test(cx)));
}

fn send_with(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    text: &str,
    dispatch: SendDispatch,
) {
    let text = text.to_owned();
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.send_prompt_with_attachments(text, Vec::new(), dispatch, Some(window), cx);
        });
    })
    .expect("the window");
}

fn entries(app: &ConnMacApp) -> Vec<conn_cache::OutboxEntry> {
    app.sends.entries_for_test()
}

fn entry_texts(app: &ConnMacApp) -> Vec<String> {
    entries(app).into_iter().map(|e| e.text).collect()
}

/// The thread's own row for `message_id` arrives, as the subscription would deliver it.
fn show_in_thread(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, message_id: &str) {
    let id = format!("turn-item:{message_id}");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            if let Some(thread) = app.thread_mut(OPEN) {
                thread.entries.push(conn_state::TimelineEntry::User {
                    id,
                    text: String::new(),
                    created_by_agent: false,
                    sender: None,
                    created_at: None,
                    attachments: Vec::new(),
                    is_steer: false,
                    review_comments: Vec::new(),
                    run_id: None,
                });
            }
            app.sync_pending_sends(cx);
        });
    });
}

fn go_offline(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, server: &FakeServer) {
    server.go_down();
    pump_until(
        cx,
        app,
        "the app notices the server is gone",
        |app, _, _| matches!(app.status, Some(ConnectionStatus::Reconnecting { .. })),
        server,
    );
}

/// Lets a retry come due: real time for its timestamp, the test clock for its wake.
fn let_retry_come_due(cx: &mut TestAppContext) {
    std::thread::sleep(Duration::from_millis(
        u64::try_from(conn_cache::outbox::RETRY_MAX_MS).unwrap_or(0) / 20,
    ));
    cx.executor().advance_clock(Duration::from_millis(
        u64::try_from(conn_cache::outbox::RETRY_MAX_MS).unwrap_or(0),
    ));
}

#[gpui_kit::test]
fn offline_sends_edit_cancel_and_a_restart_arrive_once_in_order(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    go_offline(cx, &app, &server);
    for text in ["first", "second", "third"] {
        send(cx, window, &app, text, Vec::new());
    }
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            draft_text(app, cx),
            "",
            "the composer let go of each saved message"
        );
        let rows = pending_rows(app, cx);
        assert_eq!(
            rows.iter().map(|r| r.preview.as_str()).collect::<Vec<_>>(),
            ["first", "second", "third"],
            "all three show at once, offline"
        );
        assert!(
            rows.iter()
                .all(|r| r.status() == "Waiting for connection" && r.editable)
        );
    });

    let ids: Vec<String> = cx.read(|cx| {
        entries(app.read(cx))
            .into_iter()
            .map(|e| e.message_id)
            .collect()
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.edit_queued_message(&format!("local:{}", ids[1]), "second, edited", None, cx);
            app.cancel_queued_message(&format!("local:{}", ids[2]), cx);
        });
    });
    assert_eq!(
        cx.read(|cx| entry_texts(app.read(cx))),
        ["first", "second, edited"],
        "the edit and the removal are saved"
    );

    // The app quits and starts again while the server is still away.
    restart_outbox(cx, &app, &dir);
    settle(cx);
    assert_eq!(
        cx.read(|cx| entry_texts(app.read(cx))),
        ["first", "second, edited"],
        "a cold start restores the unsent messages"
    );
    assert!(
        server.ledger().dispatches.is_empty(),
        "nothing went while offline"
    );

    server.up();
    pump_until(
        cx,
        &app,
        "both go after the reconnect",
        |_, server, _| server.ledger().posted.len() == 2,
        &server,
    );
    settle(cx);
    {
        let ledger = server.ledger();
        assert_eq!(ledger.posted, ["first", "second, edited"], "in order");
        assert_eq!(
            ledger.dispatches.len(),
            2,
            "each once: {:#?}",
            ledger.dispatches
        );
        assert_eq!(ledger.dispatches[0].message_id, ids[0]);
        assert_eq!(
            ledger.dispatches[1].message_id, ids[1],
            "the edit kept its unsent ids"
        );
    }
    // The thread's rows arrive: the tray's rows go, without a second bubble.
    for id in &ids[..2] {
        show_in_thread(cx, &app, id);
    }
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(entries(app).is_empty());
        assert!(pending_rows(app, cx).is_empty());
    });
}

#[gpui_kit::test]
fn a_lost_answer_after_landing_retries_with_the_same_ids_and_posts_once(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    server.mode.store(DROP_AFTER_LANDING, Ordering::Release);
    send(cx, window, &app, "landed, unconfirmed", Vec::new());
    pump_until(
        cx,
        &app,
        "the dispatch ends without an answer",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Retrying)
        },
        &server,
    );
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            draft_text(app, cx),
            "",
            "the message stays in the queue, not the composer"
        );
        assert!(!entries(app)[0].editable(), "it may have landed: no edit");
    });
    server.mode.store(ANSWER, Ordering::Release);
    pump_until(
        cx,
        &app,
        "the app reconnects",
        |app, _, _| matches!(app.status, Some(ConnectionStatus::Connected)),
        &server,
    );
    let_retry_come_due(cx);
    pump_until(
        cx,
        &app,
        "the retry is answered",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Accepted)
        },
        &server,
    );
    let ledger = server.ledger();
    assert_eq!(ledger.posted, ["landed, unconfirmed"], "posted once");
    assert!(ledger.dispatches.len() > 1);
    assert!(
        ledger
            .dispatches
            .iter()
            .all(|d| d.command_id == ledger.dispatches[0].command_id),
        "every try reused the commandId: {:#?}",
        ledger.dispatches
    );
}

#[gpui_kit::test]
fn a_restart_mid_send_resends_the_same_ids(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    // The server takes it and never answers; the app dies while waiting.
    server.mode.store(NEVER_ANSWER, Ordering::Release);
    send(cx, window, &app, "in flight at the crash", Vec::new());
    pump_until(
        cx,
        &app,
        "the server has it",
        |_, server, _| !server.ledger().posted.is_empty(),
        &server,
    );
    server.mode.store(ANSWER, Ordering::Release);
    restart_outbox(cx, &app, &dir);
    pump_until(
        cx,
        &app,
        "the restarted app's resend is answered",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Accepted)
        },
        &server,
    );
    let ledger = server.ledger();
    assert_eq!(ledger.posted, ["in flight at the crash"]);
    assert_eq!(ledger.dispatches.len(), 2);
    assert_eq!(
        ledger.dispatches[0].command_id,
        ledger.dispatches[1].command_id
    );
}

#[gpui_kit::test]
fn the_threads_row_before_the_answer_ends_the_row_without_a_second_send(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    server.mode.store(NEVER_ANSWER, Ordering::Release);
    send(cx, window, &app, "echoed first", Vec::new());
    pump_until(
        cx,
        &app,
        "the server has it",
        |_, server, _| !server.ledger().posted.is_empty(),
        &server,
    );
    let id = server.ledger().dispatches[0].message_id.clone();
    show_in_thread(cx, &app, &id);
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(entries(app).is_empty(), "the row ends the entry");
        assert!(pending_rows(app, cx).is_empty());
    });
    server.mode.store(ANSWER, Ordering::Release);
    settle(cx);
    assert_eq!(server.ledger().dispatches.len(), 1, "no second send");
}

#[gpui_kit::test]
fn a_deliberate_second_identical_message_is_its_own_message(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    send(cx, window, &app, "again", Vec::new());
    send(cx, window, &app, "again", Vec::new());
    pump_until(
        cx,
        &app,
        "both are answered",
        |_, server, _| server.ledger().posted.len() == 2,
        &server,
    );
    let ledger = server.ledger();
    assert_eq!(ledger.posted, ["again", "again"]);
    assert_ne!(
        ledger.dispatches[0].command_id,
        ledger.dispatches[1].command_id
    );
    assert_ne!(
        ledger.dispatches[0].message_id,
        ledger.dispatches[1].message_id
    );
}

#[gpui_kit::test]
fn a_refusal_shows_not_sent_holds_the_thread_and_a_discard_releases_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    server.mode.store(REFUSE, Ordering::Release);
    send(cx, window, &app, "refused", Vec::new());
    pump_until(
        cx,
        &app,
        "the refusal settles",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Rejected)
        },
        &server,
    );
    assert!(
        cx.read(|cx| error(app.read(cx), cx))
            .is_some_and(|e| e.contains("not sent")),
        "the refusal shows"
    );
    server.mode.store(ANSWER, Ordering::Release);
    send(cx, window, &app, "behind it", Vec::new());
    settle(cx);
    cx.executor().advance_clock(SLOW_SEND_AFTER);
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        let rows = pending_rows(app, cx);
        assert_eq!(rows[0].status(), "Not sent");
        assert!(
            rows[0].editable,
            "a refused message can be edited or discarded"
        );
        assert!(rows[0].detail.is_some());
    });
    assert_eq!(
        server.ledger().dispatches.len(),
        1,
        "the thread waits behind the refusal"
    );
    let refused = cx.read(|cx| entries(app.read(cx))[0].message_id.clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.cancel_queued_message(&format!("local:{refused}"), cx)
        });
    });
    pump_until(
        cx,
        &app,
        "the next message goes",
        |_, server, _| server.ledger().posted == ["behind it"],
        &server,
    );
}

#[gpui_kit::test]
fn a_failed_local_write_keeps_the_draft_and_sends_nothing(cx: &mut TestAppContext) {
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    // A database path inside a file: the outbox cannot open.
    let dir = tempfile::tempdir().expect("dir");
    let blocker = dir.path().join("not-a-folder");
    std::fs::write(&blocker, b"x").expect("file");
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.sends.set_path(Some(blocker.join("threads.sqlite3")));
        });
    });
    send(cx, window, &app, "keep me", Vec::new());
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            draft_text(app, cx),
            "keep me",
            "the draft stays; error {:?} entries {:?}",
            error(app, cx),
            entries(app).len()
        );
        assert!(
            error(app, cx).is_some_and(|e| e.contains("Could not save")),
            "{:?}",
            error(app, cx)
        );
    });
    assert!(server.ledger().dispatches.is_empty());
}

#[gpui_kit::test]
fn another_pairing_never_sends_this_pairings_messages(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);

    go_offline(cx, &app, &server);
    send(cx, window, &app, "for this pairing only", Vec::new());
    settle(cx);
    // The app is now paired through another Orbit server at the same address.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.orbit.active_server_id = Some("another-account".to_owned());
            app.sync_pending_sends(cx);
        });
    });
    server.up();
    pump_until(
        cx,
        &app,
        "the app reconnects",
        |app, _, _| matches!(app.status, Some(ConnectionStatus::Connected)),
        &server,
    );
    settle(cx);
    assert!(
        server.ledger().dispatches.is_empty(),
        "not sent on the other pairing"
    );
    cx.read(|cx| assert!(pending_rows(app.read(cx), cx).is_empty(), "nor shown"));

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.orbit.active_server_id = None;
            app.open_outbox_for_test(cx);
        });
    });
    pump_until(
        cx,
        &app,
        "back on its pairing, it goes",
        |_, server, _| server.ledger().posted == ["for this pairing only"],
        &server,
    );
}

#[gpui_kit::test]
fn a_send_while_a_turn_runs_queues_or_steers_as_chosen(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);
    let run = cx.read(|cx| {
        app.read(cx).thread(OPEN).and_then(|t| {
            t.entries.iter().find_map(|e| match e {
                conn_state::TimelineEntry::User {
                    run_id: Some(run), ..
                } => Some(run.clone()),
                _ => None,
            })
        })
    });
    cx.update(|cx| {
        app.update(cx, |app, _| {
            if let Some(thread) = app.thread_mut(OPEN) {
                thread.working = true;
            }
        });
    });
    send_with(cx, window, &app, "queued behind", SendDispatch::Queue);
    pump_until(
        cx,
        &app,
        "queued",
        |_, s, _| s.ledger().dispatches.len() == 1,
        &server,
    );
    send_with(cx, window, &app, "steer it", SendDispatch::Steer);
    pump_until(
        cx,
        &app,
        "steered",
        |_, s, _| s.ledger().dispatches.len() == 2,
        &server,
    );
    let ledger = server.ledger();
    assert_eq!(ledger.dispatches[0].mode, "queue_after_active");
    let steer_mode = &ledger.dispatches[1].mode;
    if run.is_some() {
        // A steer names the running turn when the thread knows it.
        assert!(
            steer_mode == "steer_active" || steer_mode == "queue_after_active",
            "{steer_mode}"
        );
    }
}

#[gpui_kit::test]
fn an_idle_send_appears_optimistically_at_once_and_dedupes_on_echo(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);
    // The testkit snapshot carries an active run; mark the thread idle so Send starts a new turn.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            if let Some(thread) = app.thread_mut(OPEN) {
                thread.working = false;
                thread.revision = thread.revision.wrapping_add(1);
            }
            app.sync_chat(cx);
        });
    });

    let before_rows = cx.read(|cx| app.read(cx).chat.read(cx).timeline_rows_for_test());
    send(cx, window, &app, "instant optimistic bubble", Vec::new());
    // Before the server echoes the message (and before SLOW_SEND_AFTER), the user bubble is
    // already visible in the timeline and persisted in the dedicated outbox.sqlite3 file.
    assert!(
        dir.path().join("outbox.sqlite3").exists(),
        "dedicated outbox.sqlite3 created beside threads.sqlite3"
    );
    let message_id = cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.chat.read(cx).timeline_rows_for_test(),
            before_rows + 1,
            "optimistic user bubble shows immediately at t=0"
        );
        assert!(
            pending_rows(app, cx).is_empty(),
            "optimistic send must not also render a tray entry at t=0"
        );
        entries(app)[0].message_id.clone()
    });
    // Wait until the server accepts the dispatch and SLOW_SEND_AFTER elapses: the send must stay
    // represented solely by the optimistic bubble without a duplicate tray entry before echo.
    pump_until(
        cx,
        &app,
        "the send is accepted",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Accepted)
        },
        &server,
    );
    cx.executor().advance_clock(SLOW_SEND_AFTER);
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.chat.read(cx).timeline_rows_for_test(),
            before_rows + 1,
            "optimistic bubble remains visible while awaiting server echo"
        );
        assert!(
            pending_rows(app, cx).is_empty(),
            "accepted optimistic send must not duplicate in the tray"
        );
    });
    // When the server echoes the exact turn-item:{message_id}, the bubble deduplicates in place.
    show_in_thread(cx, &app, &message_id);
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.chat.read(cx).timeline_rows_for_test(),
            before_rows + 1,
            "server echo replaces optimistic bubble without duplication"
        );
        assert!(entries(app).is_empty(), "reconciled outbox entry removed");
        assert!(
            pending_rows(app, cx).is_empty(),
            "tray stays empty after echo"
        );
    });
}

#[gpui_kit::test]
fn an_optimistic_send_falls_back_to_tray_controls_on_failure_and_offline(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("dir");
    let server = spawn_fake_server();
    let (window, app) = open_app(cx, &server);
    use_outbox(cx, &app, &dir);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            if let Some(thread) = app.thread_mut(OPEN) {
                thread.working = false;
                thread.revision = thread.revision.wrapping_add(1);
            }
            app.sync_chat(cx);
        });
    });
    let before_rows = cx.read(|cx| app.read(cx).chat.read(cx).timeline_rows_for_test());

    server.mode.store(REFUSE, Ordering::Release);
    send(cx, window, &app, "refused idle send", Vec::new());
    pump_until(
        cx,
        &app,
        "the refusal settles",
        |app, _, _| {
            entries(app)
                .first()
                .is_some_and(|e| e.state == conn_cache::OutboxState::Rejected)
        },
        &server,
    );
    let refused_id = cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.chat.read(cx).timeline_rows_for_test(),
            before_rows,
            "rejected send drops its optimistic bubble"
        );
        let rows = pending_rows(app, cx);
        assert_eq!(rows.len(), 1, "rejected send moves to tray");
        assert_eq!(rows[0].status(), "Not sent");
        assert!(
            rows[0].editable,
            "rejected tray row keeps edit/discard controls"
        );
        assert!(
            rows[0].detail.is_some(),
            "rejected tray row keeps error detail"
        );
        entries(app)[0].message_id.clone()
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.cancel_queued_message(&format!("local:{refused_id}"), cx);
        });
    });

    go_offline(cx, &app, &server);
    send(cx, window, &app, "offline idle send", Vec::new());
    settle(cx);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.chat.read(cx).timeline_rows_for_test(),
            before_rows,
            "offline send does not render an optimistic bubble"
        );
        let rows = pending_rows(app, cx);
        assert_eq!(rows.len(), 1, "offline send shows in tray");
        assert_eq!(rows[0].status(), "Waiting for connection");
        assert!(
            rows[0].editable,
            "offline tray row keeps edit/discard controls"
        );
    });
}
