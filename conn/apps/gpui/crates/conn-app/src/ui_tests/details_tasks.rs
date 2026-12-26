use super::*;

pub(crate) const THREAD: &str = "thread-selected";
pub(crate) const LINK: &str = "#482 · Older task";

pub(crate) fn receipt() -> serde_json::Value {
    json!({
        "position":0, "visibility":"local", "sourceThreadId":THREAD, "sourceItemId":"receipt",
        "item":{"id":"receipt", "type":"dynamic_tool","threadId":THREAD, "ordinal":0,
            "status":"completed","updatedAt":"2026-11-22T15:00:00Z",
            "toolName":"orbit.task-create","input":{}, "output":{"orbitTask":{
                "id":482,"title":"Older task","project":{"slug":"conn"},"subtask_counts":{}}}}
    })
}

pub(crate) fn snapshot(cursor: Option<&str>, include_task: bool) -> serde_json::Value {
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&conn_state_testkit::synthetic_thread_snapshot_json(
            conn_state_testkit::SyntheticThread::sized(1),
        ))
        .expect("thread fixture");
    snapshot["projection"]["thread"]["id"] = json!(THREAD);
    if include_task {
        snapshot["projection"]["visibleTurnItems"]
            .as_array_mut()
            .expect("visible items")
            .insert(0, receipt());
    }
    snapshot["historyCursor"] = json!(cursor);
    snapshot["hasMoreHistory"] = json!(cursor.is_some());
    snapshot
}

#[gpui_kit::test]
async fn reopened_thread_opens_older_task_from_details(cx: &mut TestAppContext) {
    open_older_task(cx, None).await;
}

#[gpui_kit::test]
async fn reopened_thread_opens_older_task_from_details_after_disk_restore(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("database folder");
    open_older_task(cx, Some(&dir.path().join("threads.sqlite3"))).await;
}

fn wait_until(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<ConnMacApp>,
    what: &str,
    mut ready: impl FnMut(&ConnMacApp, &gpui_kit::App) -> bool,
) {
    // Under allow_parking(), cx.condition enforces a 3 s real-time deadline that flakes under
    // parallel SQLite load. Pump the parked scheduler up to 15 s and name the timed-out wait.
    for _ in 0..1500 {
        cx.run_until_parked();
        if cx.read(|cx| ready(app.read(cx), cx)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

async fn open_older_task(cx: &mut TestAppContext, db: Option<&std::path::Path>) {
    cx.executor().allow_parking();
    let older = receipt();
    let addr = RT.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind history fixture");
        let addr = listener.local_addr().expect("fixture address");
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.expect("fixture request");
                let mut buf = [0; 4096];
                let n = tcp.peek(&mut buf).await.expect("request headers");
                let path = String::from_utf8_lossy(&buf[..n]);
                if path.starts_with("GET /ws") {
                    tokio::spawn(async move {
                        if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await {
                            while ws.next().await.is_some() {}
                        }
                    });
                    continue;
                }
                let (items, next) = if path.starts_with("GET /api/orchestration/threads/thread-selected/history?cursor=recent ") {
                    (json!([]), Some("oldest"))
                } else if path.starts_with("GET /api/orchestration/threads/thread-selected/history?cursor=oldest ") {
                    (json!([older]), None)
                } else {
                    continue;
                };
                let body = json!({"snapshotSequence":42, "items":items, "nextCursor":next, "hasMoreHistory":next.is_some()}).to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                tcp.write_all(response.as_bytes()).await.expect("history response");
                if next.is_none() { break; }
            }
        });
        addr
    });
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url: url::Url::parse(&format!("http://{addr}")).expect("fixture URL"),
                credential: Credential::Bearer("test-token".into()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    let snapshot = snapshot(Some("recent"), false);
    let event = |value| ClientEvent::Thread {
        thread_id: THREAD.to_owned(),
        item: from_json(value).expect("thread snapshot"),
        generation: None,
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            if let Some(db) = db {
                app.use_engine_for_test(db, cx);
            }
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread(THREAD, cx);
            app.apply_event_for_test(event(snapshot.clone()), cx);
        })
    });
    if db.is_some() {
        // Let the first open finish before closing it. The next device read runs
        // after the snapshot write, even if the snapshot arrived during restore.
        wait_until(cx, &app, "initial thread snapshot to load", |app, _| {
            app.selected_timeline()
                .is_some_and(|t| !t.entries.is_empty())
        });
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-failed", cx)));
        wait_until(cx, &app, "thread-failed selection to open", |app, _| {
            app.thread("thread-failed").is_some()
        });
        // Commit the first engine's queued writes before the replacement drops it.
        cx.read(|cx| app.read(cx).flush_primary_engine_for_test());
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            if let Some(db) = db {
                // A fresh engine has no warm copy and receives no second snapshot.
                app.use_engine_for_test(db, cx);
                assert!(app.thread(THREAD).is_none(), "discarded the in-memory copy");
                app.select_thread(THREAD, cx);
            } else {
                app.select_thread("thread-failed", cx);
                app.select_thread(THREAD, cx);
                app.apply_event_for_test(event(snapshot), cx);
            }
        })
    });
    // Details can open from the shell while the engine is still buffering stream items.
    click_row(cx, window, "Toggle thread details panel", MouseButton::Left);
    wait_until(
        cx,
        &app,
        "reopened thread to restore from disk with sequence and entries",
        |app, _| {
            app.thread_connected_for_test(THREAD)
                && app.selected_timeline().is_some_and(|t| {
                    t.thread_id == THREAD && t.sequence.is_some() && !t.entries.is_empty()
                })
        },
    );
    let recent = cx.read(|cx| {
        app.read(cx)
            .selected_timeline()
            .expect("thread")
            .entries
            .clone()
    });
    assert!(
        !recent
            .iter()
            .any(|e| matches!(e, TimelineEntry::OrbitTask { .. }))
    );
    let next = |app: &ConnMacApp| {
        app.selected_timeline().and_then(|state| {
            state
                .task_links
                .next_page()
                .map(|(_, cursor)| cursor.to_owned())
        })
    };
    cx.read(|cx| assert_eq!(next(app.read(cx)).as_deref(), Some("recent")));
    click_row(
        cx,
        window,
        "Check older messages for tasks",
        MouseButton::Left,
    );
    wait_until(
        cx,
        &app,
        "older task scan to advance to oldest cursor",
        |app, _| next(app).as_deref() == Some("oldest"),
    );
    click_row(
        cx,
        window,
        "Check older messages for tasks",
        MouseButton::Left,
    );
    wait_until(
        cx,
        &app,
        "older task link #482 to load into details panel",
        |app, _| {
            app.selected_timeline()
                .is_some_and(|state| state.task_links.links.contains_key(&482))
        },
    );
    click_row(cx, window, LINK, MouseButton::Left);
    cx.read(|cx| {
        let app = app.read(cx);
        let thread = app.selected_timeline().expect("thread");
        assert_eq!(thread.entries, recent);
        assert_eq!(thread.history_cursor.as_deref(), Some("recent"));
        assert!(thread.task_links.next_page().is_none());
        assert!(app.layout().right_panel_open);
        assert_eq!(
            app.layout().right_panel_tab,
            conn_state::RightPanelTab::Addon(
                crate::panels::addons::MISSION_CONTROL_ADDON_ID.to_owned()
            )
        );
        assert_eq!(
            app.right_panel_for_test()
                .read(cx)
                .selected_task_for_test(cx),
            Some(482)
        );
    });
}
