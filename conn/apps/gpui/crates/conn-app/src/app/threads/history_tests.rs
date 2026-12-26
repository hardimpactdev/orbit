//! Exercise the real SQLite worker with a server that never answers.
use super::tests::{ENV, OTHER, THREAD, entry_ids, launch_on, snapshot};
use super::*;
use crate::chat::{HistoryAction, ReadingPosition};
use conn_client::{Credential, ServerConfig};
use gpui_kit::{Entity, TestAppContext, px};
use serde_json::{Value, json};

fn item(n: usize) -> Value {
    if !n.is_multiple_of(8) {
        return json!({
            "id":format!("item-{n}"), "ordinal":n, "type":"assistant_message",
            "threadId":THREAD, "status":"completed", "updatedAt":"2026-12-01T12:00:00Z",
            "messageId":format!("m-{n}"), "text":format!("Reply {n}"), "streaming":false
        });
    }
    json!({
        "id":format!("item-{n}"), "ordinal":n, "type":"user_message",
        "threadId":THREAD, "status":"completed", "updatedAt":"2026-12-01T12:00:00Z",
        "createdBy":"user", "creationSource":"web", "inputIntent":"turn_start",
        "messageId":format!("m-{n}"), "text":format!("Message {n}"), "attachments":[]
    })
}

fn initial(count: usize) -> ThreadStreamItem {
    let mut stream = snapshot(None, false);
    stream["snapshotSequence"] = json!(count);
    stream["projection"]["messages"] = json!([]);
    stream["projection"]["visibleTurnItems"] = Value::Array(
        (0..count)
            .map(|n| {
                json!({
                    "position":n, "visibility":"local", "sourceThreadId":THREAD,
                    "sourceItemId":format!("item-{n}"), "item":item(n)
                })
            })
            .collect(),
    );
    conn_contract::from_json(stream).expect("snapshot")
}

fn arrival(n: usize) -> ThreadStreamItem {
    conn_contract::from_json(json!({
        "kind":"event", "sequence":n+1,
        "event":{"id":format!("event-{n}"), "threadId":THREAD,
        "type":"turn-item.updated", "occurredAt":"2026-12-01T12:00:00Z", "payload":item(n)}
    }))
    .expect("live user message")
}

fn span(app: &ConnMacApp) -> std::ops::Range<usize> {
    let ids = entry_ids(app, THREAD);
    assert!(!ids.is_empty(), "non-empty window");
    let start = ids[0][5..].parse::<usize>().expect("first ordinal");
    let range = start..start + ids.len();
    assert_eq!(
        ids,
        range
            .clone()
            .map(|n| format!("item-{n}"))
            .collect::<Vec<_>>(),
        "no gaps or duplicates"
    );
    range
}

fn wait_until(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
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

async fn navigate(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, action: HistoryAction) {
    cx.update(|cx| app.update(cx, |app, cx| app.navigate_history(THREAD, &action, cx)));
    wait_until(cx, app, "history navigation to settle", |app, _| {
        app.selected_timeline()
            .is_some_and(|t| !t.loading_earlier && !t.loading_newer)
    });
}

/// Waits, bounded, for an older page requested since `reads_before`; returns whether one was. A
/// step that requested nothing returns at once.
fn settle_requested_page(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    reads_before: usize,
) -> bool {
    let requested = cx.read(|cx| app.read(cx).threads.history.older_reads > reads_before);
    if requested {
        wait_until(cx, app, "the requested history page", |app, _| {
            app.selected_timeline()
                .is_some_and(|t| !t.loading_earlier && !t.loading_newer)
        });
    }
    requested
}

#[gpui_kit::test]
async fn offline_pages_return_after_eviction_and_new_events(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().expect("db");
    let db = dir.path().join("threads.sqlite3");
    let app = launch_on(cx, &db);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_thread_item(Some(ENV), THREAD, None, initial(640));
            app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
            app.select_thread(THREAD, cx);
        })
    });
    wait_until(cx, &app, "initial thread entries to load", |app, _| {
        !entry_ids(app, THREAD).is_empty()
    });
    cx.read(|cx| {
        let first = span(app.read(cx));
        assert_eq!(first.end, 640);
        assert!(first.len() <= 75, "one latest page on cold open");
    });

    // A previous visit's pending seek cannot replace a more recent jump.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.navigate_history(THREAD, &HistoryAction::Prompt("item-16".into()), cx);
            app.select_thread(OTHER, cx);
            app.select_thread(THREAD, cx);
            app.navigate_history(THREAD, &HistoryAction::Prompt("item-320".into()), cx);
        })
    });
    wait_until(cx, &app, "prompt jump to item-320", |app, _| {
        entry_ids(app, THREAD).iter().any(|id| id == "item-320")
    });
    let saved = ReadingPosition {
        item: "item-320".into(),
        offset: px(11.),
    };
    let flush = cx.update(|cx| {
        app.update(cx, |app, cx| {
            let t = app.selected_timeline().expect("jumped");
            assert!(
                t.has_more_history && t.has_newer_history,
                "both edges after prompt jump"
            );
            assert!(app.chat.read(cx).restore_position(&saved), "visible item");
            app.select_thread(OTHER, cx);
            for n in 640..920 {
                app.apply_thread_item(Some(ENV), THREAD, None, arrival(n));
            }
            app.threads.engines[ENV].engine.flush()
        })
    });
    flush.await;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let config = ServerConfig {
                http_base_url: url::Url::parse(ENV).expect("URL"),
                credential: Credential::Bearer("test".into()),
            };
            let (connection, _events) = Connection::start(config, crate::live::RT.handle());
            app.start_engine_now_for_test(ENV, connection, cx);
            app.select_thread(THREAD, cx);
        })
    });
    wait_until(cx, &app, "saved reading position to restore", |app, cx| {
        app.chat.read(cx).reading_position().as_ref() == Some(&saved)
    });
    let mut current = cx.read(|cx| span(app.read(cx)));
    assert!(
        current.contains(&320) && current.end < 640,
        "no live rows across a gap"
    );
    for action in [HistoryAction::Older, HistoryAction::Newer] {
        for _ in 0..40 {
            let older = action == HistoryAction::Older;
            if (older && current.start == 0) || (!older && current.end == 920) {
                break;
            }
            let n = if older {
                current.start + 1
            } else {
                current.end - 20
            };
            let at = ReadingPosition {
                item: format!("item-{n}"),
                offset: px(7.),
            };
            cx.read(|cx| {
                assert!(
                    app.read(cx).chat.read(cx).restore_position(&at),
                    "edge item"
                )
            });
            navigate(cx, &app, action.clone()).await;
            let next = cx.read(|cx| {
                let app = app.read(cx);
                assert_eq!(
                    app.chat.read(cx).reading_position(),
                    Some(at),
                    "stable viewport"
                );
                span(app)
            });
            assert!(
                if older {
                    next.start < current.start
                } else {
                    next.end > current.end
                },
                "one page of progress"
            );
            current = next;
        }
        if action == HistoryAction::Older {
            assert_eq!(current.start, 0);
        } else {
            assert_eq!(current.end, 920);
        }
    }

    navigate(cx, &app, HistoryAction::Prompt("item-48".into())).await;
    cx.read(|cx| {
        assert!(
            span(app.read(cx)).contains(&48),
            "evicted pages stay cached"
        )
    });
    navigate(cx, &app, HistoryAction::Latest).await;
    cx.read(|cx| {
        assert_eq!(span(app.read(cx)).end, 920);
        assert_eq!(app.read(cx).chat.read(cx).reading_position(), None);
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread(OTHER, cx);
            app.apply_thread_item(Some(ENV), THREAD, None, arrival(920));
            app.select_thread(THREAD, cx);
            assert_eq!(
                span(app).end,
                921,
                "following readers return to the newest arrival"
            );
            assert_eq!(app.chat.read(cx).reading_position(), None);
        })
    });
}

#[gpui_kit::test]
async fn contiguous_turn_idx_pagination_via_turns_sqlite_in_gpui_history(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().expect("db");
    let db = dir.path().join("threads.sqlite3");
    let app = launch_on(cx, &db);

    let turns: Vec<conn_proto::Turn> = (0..45u64)
        .map(|idx| conn_proto::Turn {
            turn_idx: idx,
            turn_id: format!("turn-{idx:03}"),
            thread_id: THREAD.to_owned(),
            status: if idx == 19 {
                conn_proto::TurnStatus::Interrupted
            } else {
                conn_proto::TurnStatus::Completed
            },
            created_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
            completed_at_ms: Some(1_700_000_000_500 + (idx as i64) * 1000),
            items: vec![
                conn_proto::TurnItem {
                    id: format!("u-{idx:03}"),
                    turn_id: Some(format!("turn-{idx:03}")),
                    run_id: Some(format!("turn-{idx:03}")),
                    ordinal: Some((idx as i64) * 2),
                    kind: conn_proto::TurnItemKind::UserMessage,
                    status: conn_proto::TurnItemStatus::Completed,
                    text: format!("GPUI user turn {idx:03}"),
                    created_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                    updated_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
                    metadata_json: None,
                },
                conn_proto::TurnItem {
                    id: format!("a-{idx:03}"),
                    turn_id: Some(format!("turn-{idx:03}")),
                    run_id: Some(format!("turn-{idx:03}")),
                    ordinal: Some((idx as i64) * 2 + 1),
                    kind: conn_proto::TurnItemKind::AssistantMessage,
                    status: if idx == 19 {
                        conn_proto::TurnItemStatus::Cancelled
                    } else {
                        conn_proto::TurnItemStatus::Completed
                    },
                    text: format!("GPUI assistant turn {idx:03}"),
                    created_at_ms: 1_700_000_000_100 + (idx as i64) * 1000,
                    updated_at_ms: 1_700_000_000_500 + (idx as i64) * 1000,
                    metadata_json: None,
                },
            ],
        })
        .collect();

    let cache = cx.read(|cx| {
        app.read(cx).threads.engines[ENV]
            .engine
            .turn_cache()
            .clone()
    });
    crate::live::RT
        .block_on(cache.put_settled_turns(ENV, THREAD, &turns, Some(false)))
        .expect("seed 45 turns into turns.sqlite");
    cache.reset_write_count();

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
            app.select_thread(THREAD, cx);
            let slot = app.threads.engines.get_mut(ENV).expect("engine slot");
            let opened = crate::live::RT
                .block_on(slot.engine.open_thread_turns_cold(THREAD, 20))
                .expect("cold open")
                .expect("cold page");
            assert_eq!(
                opened.lowest_turn_idx,
                Some(25),
                "cold open starts at turn 25"
            );
            app.sync_chat(cx);
        });
    });

    navigate(cx, &app, HistoryAction::Older).await;
    cx.read(|cx| {
        let state = app.read(cx).selected_timeline().expect("timeline");
        assert!(state.has_more_history, "turns 0..5 still remain");
        assert_eq!(
            state.turn_idx_window().and_then(|w| w.lowest_turn_idx),
            Some(5),
            "first upward page lands at turn_idx 5"
        );
    });

    navigate(cx, &app, HistoryAction::Older).await;
    cx.read(|cx| {
        let state = app.read(cx).selected_timeline().expect("timeline");
        assert!(!state.has_more_history, "reached turn_idx 0");
        assert_eq!(
            state.turn_idx_window().map(|w| w.loaded_indices.clone()),
            Some((0..45u64).collect()),
            "GPUI history holds all 45 contiguous turns 0..45 with zero duplicates or holes"
        );
        assert_eq!(state.entries.len(), 90, "45 turns = 90 entries");
    });
    assert_eq!(
        cache.write_count(),
        0,
        "GPUI cold open + upward pagination must perform 0 writes to turns.sqlite"
    );
}

/// Regression test for upward scrolling across multi-page threads where a page boundary splits a
/// `WorkGroup` (e.g., consecutive `dynamic_tool` items separated by `MAX_BYTES` / `MAX_ROWS`).
/// Verifies that continuous upward scrolling across merged WorkGroup page boundaries retains
/// all loaded messages (no tail eviction, `has_newer_history == false`) and scrolling back down
/// glides smoothly to the tail with zero `HistoryAction::Newer` refetches or evictions.
/// Mounts the app on a 320-item thread whose dense `dynamic_tool` runs make `MAX_ROWS` (75) split
/// a `WorkGroup` on several page boundaries, and draws its first page.
fn mount_workgroup_thread(
    cx: &mut TestAppContext,
) -> (
    gpui_kit::AnyWindowHandle,
    Entity<ConnMacApp>,
    tempfile::TempDir,
) {
    use gpui_kit::{AppContext as _, test::TestWindowExt as _};
    let dir = tempfile::tempdir().expect("db");
    let db = dir.path().join("threads.sqlite3");
    let (window, app) = crate::ui_tests::mount_app(cx);
    let config = ServerConfig {
        http_base_url: url::Url::parse(ENV).expect("server URL"),
        credential: Credential::Bearer("test".into()),
    };
    let (connection, _events) = Connection::start(config, crate::live::RT.handle());

    // Build 320 items across 4 turns with dense `dynamic_tool` runs so `MAX_ROWS` (75) splits
    // right in the middle of a WorkGroup on multiple page boundaries.
    let mut stream = snapshot(None, false);
    stream["snapshotSequence"] = json!(320);
    stream["projection"]["messages"] = json!([]);
    let mut visible = Vec::with_capacity(320);
    for n in 0..320usize {
        let entry = if n % 80 == 0 {
            json!({
                "id": format!("item-{n}"), "ordinal": n, "type": "user_message",
                "threadId": THREAD, "status": "completed", "updatedAt": "2026-12-01T12:00:00Z",
                "createdBy": "user", "creationSource": "web", "inputIntent": "turn_start",
                "messageId": format!("m-{n}"),
                "text": format!("User prompt {n}\n\nLine 2\nLine 3\nLine 4"),
                "attachments": []
            })
        } else if n % 20 == 19 {
            json!({
                "id": format!("item-{n}"), "ordinal": n, "type": "assistant_message",
                "threadId": THREAD, "status": "completed", "updatedAt": "2026-12-01T12:00:00Z",
                "messageId": format!("m-{n}"),
                "text": format!("Assistant reply {n}\n\nParagraph 1.\n\nParagraph 2.\n\nParagraph 3.\n\nParagraph 4."),
                "streaming": false
            })
        } else {
            json!({
                "id": format!("item-{n}"), "ordinal": n, "type": "dynamic_tool",
                "threadId": THREAD, "status": "completed", "updatedAt": "2026-12-01T12:00:00Z",
                "tool": "read_file", "title": format!("Read file {n}"),
                "input": { "path": format!("src/file_{n}.rs") },
                "output": "ok"
            })
        };
        visible.push(json!({
            "position": n, "visibility": "local", "sourceThreadId": THREAD,
            "sourceItemId": format!("item-{n}"), "item": entry
        }));
    }
    stream["projection"]["visibleTurnItems"] = Value::Array(visible);
    let init_stream: ThreadStreamItem = conn_contract::from_json(stream).expect("snapshot");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.threads = Threads {
                db: Some(db.clone()),
                ..Threads::default()
            };
            app.server_url = Some(ENV.to_owned());
            app.shell = conn_state::ShellState::default();
            app.start_engine_now_for_test(ENV, connection, cx);
            app.apply_thread_item(Some(ENV), THREAD, None, init_stream);
            app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
            app.select_thread(THREAD, cx);
        });
    });
    wait_until(cx, &app, "initial thread entries to load", |app, _| {
        app.selected_timeline()
            .is_some_and(|t| !t.entries.is_empty())
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .expect("initial render");
    cx.run_until_parked();
    (window, app, dir)
}

#[gpui_kit::test]
async fn upward_scroll_across_merged_workgroup_page_boundaries_never_thrashes(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{AppContext as _, ScrollDelta, point, test::TestWindowExt as _};
    cx.executor().allow_parking();
    let (window, app, _dir) = mount_workgroup_thread(cx);

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let newer_requests = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let newer_requests_sub = newer_requests.clone();
    let _chat_sub = cx.update(|cx| {
        cx.subscribe(&chat, move |_, event: &crate::chat::ChatEvent, _| {
            if matches!(
                event,
                crate::chat::ChatEvent::History {
                    action: HistoryAction::Newer,
                    ..
                }
            ) {
                newer_requests_sub.set(newer_requests_sub.get() + 1);
            }
        })
    });
    let mut prev_min_ord = cx.read(|cx| span(app.read(cx)).start);
    let mut reached_top = false;

    for step in 0..80 {
        let reads_before = cx.read(|cx| app.read(cx).threads.history.older_reads);
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "chat-timeline-scroll",
                ScrollDelta::Pixels(point(px(0.0), px(120.0))),
                cx,
            );
            window.render_frame(cx);
        })
        .expect("scroll up");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
        })
        .expect("render after async");
        cx.run_until_parked();
        // A requested page arrives from the device thread: wait for it, so the steps cannot
        // outrun paging. A step that requested nothing goes on at once.
        let fetched = settle_requested_page(cx, &app, reads_before);
        if fetched {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
            })
            .expect("render after the page");
            cx.run_until_parked();
        }

        let (has_more, has_newer, min_ord, max_ord, pos) = cx.read(|cx| {
            let a = app.read(cx);
            let t = a.selected_timeline().expect("timeline");
            let first_ord = t
                .entries
                .first()
                .and_then(|e| e.id().strip_prefix("item-"))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(usize::MAX);
            let last_ord = t
                .entries
                .last()
                .and_then(|e| e.id().strip_prefix("item-"))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            (
                t.has_more_history,
                t.has_newer_history,
                first_ord,
                last_ord,
                chat.read(cx).reading_position(),
            )
        });
        assert!(
            pos.is_some(),
            "step {step}: must remain unpinned while scrolling upward"
        );
        assert!(
            !has_newer,
            "step {step}: upward scroll must never evict loaded newer pages"
        );
        assert_eq!(
            max_ord, 319,
            "step {step}: tail item-319 must stay loaded in memory"
        );
        assert!(
            min_ord <= prev_min_ord,
            "step {step}: upward scroll must monotonically load older items (min_ord jumped {prev_min_ord} -> {min_ord})"
        );
        assert!(
            !fetched || min_ord < prev_min_ord,
            "step {step}: a settled page moves the older edge ({prev_min_ord} -> {min_ord})"
        );
        assert_eq!(
            cx.read(|cx| span(app.read(cx))),
            min_ord..320,
            "step {step}: loaded items stay in order without gaps"
        );
        prev_min_ord = prev_min_ord.min(min_ord);
        if !has_more {
            reached_top = true;
            break;
        }
    }
    assert!(
        reached_top,
        "continuous upward scrolling must smoothly paginate all the way to the beginning (item-0)"
    );
    let loaded_at_top = cx.read(|cx| {
        app.read(cx)
            .selected_timeline()
            .expect("timeline")
            .entries
            .len()
    });
    assert_eq!(
        loaded_at_top, 320,
        "all 320 items must be loaded at the top"
    );
    assert_eq!(
        cx.read(|cx| span(app.read(cx))),
        0..320,
        "item-0 to item-319 in order at the top"
    );

    // Scrolling back down must keep every loaded message in memory with zero Newer refetches
    // and clear `reading_position()` (hiding the "Latest" pill) once back at the bottom.
    for step in 0..200 {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "chat-timeline-scroll",
                ScrollDelta::Pixels(point(px(0.0), px(-320.0))),
                cx,
            );
            window.render_frame(cx);
        })
        .expect("scroll down");
        cx.run_until_parked();

        let (count, has_more, has_newer) = cx.read(|cx| {
            let t = app.read(cx).selected_timeline().expect("timeline");
            (t.entries.len(), t.has_more_history, t.has_newer_history)
        });
        assert_eq!(
            count, 320,
            "down step {step}: scrolling down must never evict already-loaded messages"
        );
        assert_eq!(
            cx.read(|cx| span(app.read(cx))),
            0..320,
            "down step {step}: item-0 to item-319 stay in order"
        );
        assert!(!has_more && !has_newer);
        if cx.read(|cx| chat.read(cx).reading_position().is_none()) {
            break;
        }
    }
    assert_eq!(
        newer_requests.get(),
        0,
        "scrolling back down through loaded messages must issue zero Newer refetches"
    );
    assert!(
        cx.read(|cx| chat.read(cx).reading_position().is_none()),
        "scrolling back to the bottom must re-engage tail-follow and hide the Latest pill"
    );
}

/// A held older page is requested once however often the reader keeps scrolling, and the older
/// edge moves once it is released.
#[gpui_kit::test]
async fn a_held_older_page_is_requested_once_while_scrolling_continues(cx: &mut TestAppContext) {
    use gpui_kit::{AppContext as _, ScrollDelta, point, test::TestWindowExt as _};
    cx.executor().allow_parking();
    let (window, app, _dir) = mount_workgroup_thread(cx);
    let (release, held) = futures::channel::oneshot::channel();
    let first = cx.update(|cx| {
        app.update(cx, |app, _| {
            app.threads.history.hold_next_read = Some(held);
            app.threads.history.older_reads
        })
    });
    let start = cx.read(|cx| span(app.read(cx)).start);
    let mut requested_at = None;
    for step in 0..20 {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "chat-timeline-scroll",
                ScrollDelta::Pixels(point(px(0.0), px(120.0))),
                cx,
            );
            window.render_frame(cx);
        })
        .expect("scroll up");
        cx.run_until_parked();
        let (requests, held_taken, loading, has_newer, edge, last) = cx.read(|cx| {
            let app = app.read(cx);
            let t = app.selected_timeline().expect("timeline");
            let range = span(app);
            (
                app.threads.history.older_reads - first,
                app.threads.history.hold_next_read.is_none(),
                t.loading_earlier,
                t.has_newer_history,
                range.start,
                range.end,
            )
        });
        assert!(
            requests <= 1,
            "step {step}: {requests} older pages in flight"
        );
        assert_eq!(
            held_taken,
            requests == 1,
            "step {step}: the older page is the held read"
        );
        assert!(!has_newer, "step {step}: no newer page is evicted");
        assert_eq!(last, 320, "step {step}: the tail stays loaded");
        if requests == 1 {
            requested_at.get_or_insert(step);
            assert!(loading, "step {step}: the held page is still loading");
            assert_eq!(
                edge, start,
                "step {step}: no progress while the page is held"
            );
        }
    }
    let requested_at = requested_at.expect("scrolling requested an older page");
    assert!(requested_at < 19, "scrolling continued after the request");
    release.send(()).expect("release the held page");
    wait_until(cx, &app, "the released page", |app, _| {
        app.selected_timeline()
            .is_some_and(|t| !t.loading_earlier && !t.loading_newer)
    });
    let (requests, range) = cx.read(|cx| {
        let app = app.read(cx);
        (app.threads.history.older_reads - first, span(app))
    });
    assert_eq!(requests, 1, "one older page for the whole held stretch");
    assert!(
        range.start < start,
        "the released page moves the older edge ({start} -> {})",
        range.start
    );
    assert_eq!(range.end, 320, "the tail stays loaded");

    // Unheld, the rest loads page by page, within the same 80-step bound.
    let mut edge = range.start;
    for step in requested_at + 1..80 {
        if cx.read(|cx| {
            !app.read(cx)
                .selected_timeline()
                .expect("timeline")
                .has_more_history
        }) {
            break;
        }
        let reads_before = cx.read(|cx| app.read(cx).threads.history.older_reads);
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "chat-timeline-scroll",
                ScrollDelta::Pixels(point(px(0.0), px(120.0))),
                cx,
            );
            window.render_frame(cx);
        })
        .expect("scroll up");
        cx.run_until_parked();
        let fetched = settle_requested_page(cx, &app, reads_before);
        let range = cx.read(|cx| span(app.read(cx)));
        assert!(
            !fetched || range.start < edge,
            "step {step}: a page moves the older edge"
        );
        assert_eq!(range.end, 320, "step {step}: the tail stays loaded");
        edge = range.start;
    }
    assert_eq!(
        cx.read(|cx| span(app.read(cx))),
        0..320,
        "item-0 to item-319 in order once fully loaded"
    );
}
