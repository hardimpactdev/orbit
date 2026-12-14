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

fn span(app: &ConnApp) -> std::ops::Range<usize> {
    let ids = entry_ids(app, THREAD);
    assert!(
        !ids.is_empty() && ids.len() <= 3 * 75,
        "at most three device pages"
    );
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

async fn navigate(cx: &mut TestAppContext, app: &Entity<ConnApp>, action: HistoryAction) {
    cx.update(|cx| app.update(cx, |app, cx| app.navigate_history(THREAD, &action, cx)));
    cx.condition(app, |app, _| {
        app.selected_timeline()
            .is_some_and(|t| !t.loading_earlier && !t.loading_newer)
    })
    .await;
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
    cx.condition(&app, |app, _| !entry_ids(app, THREAD).is_empty())
        .await;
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
    cx.condition(&app, |app, _| {
        entry_ids(app, THREAD).iter().any(|id| id == "item-320")
    })
    .await;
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
            app.start_engine(ENV, connection, cx);
            app.select_thread(THREAD, cx);
        })
    });
    cx.condition(&app, |app, cx| {
        app.chat.read(cx).reading_position().as_ref() == Some(&saved)
    })
    .await;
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
