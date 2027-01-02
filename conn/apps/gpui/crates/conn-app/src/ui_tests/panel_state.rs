//! Per-thread right panel state: switches, restarts, linked agents, layout files and annotation scripts.

use std::time::Duration;

use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::json;

use crate::app::ConnMacApp;

use super::{
    linked_mini_shell, mount_two_thread_app, open_thread_browser, panel_request, render_frames,
    type_into_composer,
};

/// An agent on a linked environment reaches its own thread's panel (linked connections now
/// deliver every panel request) through the dispatch every request takes: on the thread the
/// user is looking at it opens there; on another thread it waits there. Neither switches.
#[gpui_kit::test]
fn a_linked_environments_agent_drives_its_own_threads_panel(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/work/mini", "Mini diagnostics"),
                cx,
            );
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let linked_thread = cx.update(|cx| {
        app.read(cx)
            .shell()
            .threads
            .iter()
            .find(|t| t.title == "Mini diagnostics")
            .map(|t| t.id.clone())
            .expect("the linked thread is listed")
    });
    let request = |panel: &str| {
        panel_request(json!({
            "requestId": format!("req-{panel}"),
            "threadId": linked_thread,
            "panel": panel,
            "focusWindow": true,
        }))
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            drop(app.dispatch_agent_panel_request_for_test(request("diff"), Some("mini"), cx))
        })
    });
    render_frames(cx, window);
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout().selected_thread_id.as_deref(),
            Some("thread-selected")
        );
        assert!(
            app.right_panel_tabs().tabs().is_empty(),
            "the shown thread's panel is untouched"
        );
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(linked_thread.clone(), cx)));
    render_frames(cx, window);
    let files = conn_state::PanelSurface::Kind(conn_state::RightPanelTab::Files);
    let diff = conn_state::PanelSurface::Kind(conn_state::RightPanelTab::Diff);
    cx.update(|cx| {
        let app = app.read(cx);
        assert!(app.layout().right_panel_open);
        assert_eq!(
            app.right_panel_tabs().tabs(),
            std::slice::from_ref(&diff),
            "it waited here"
        );
    });
    // On the shown linked thread it opens at once.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            drop(app.dispatch_agent_panel_request_for_test(request("files"), Some("mini"), cx))
        })
    });
    render_frames(cx, window);
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.right_panel_tabs().active(), Some(&files));
        assert_eq!(
            app.layout().selected_thread_id.as_deref(),
            Some(linked_thread.as_str())
        );
    });
}

/// Two environments hold thread id `T` (`a_thread_id_two_environments_hold_belongs_to_the_first`
/// in conn-state's `environments.rs`): the sidebar lists the primary's `T`. A linked agent's
/// request for its own `T`, even `run: true` SQL while the primary `T` shows, never reaches the
/// primary `T`'s panel or its Database editor; the same request from the primary does.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn a_linked_agent_never_drives_the_primary_thread_with_the_same_id(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let mut mini = linked_mini_shell("/work/mini", "Mini's copy");
    mini.threads[0].id = "thread-selected".to_owned();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test("mini", "mini", mini, cx);
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let primary = cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.shell()
                .threads
                .iter()
                .filter(|t| t.id == "thread-selected")
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>(),
            ["Selected kitchen-sink thread"],
            "the primary's T is the one listed"
        );
        app.panel_owner_for_test("thread-selected")
    });
    let linked = conn_state::PanelOwner::new("mini", "thread-selected");
    assert_ne!(primary, linked);
    let ask = |id: &str| {
        panel_request(json!({
            "requestId": id,
            "threadId": "thread-selected",
            "panel": "database",
            "sql": "select secret",
            "run": true,
            "focusWindow": true,
        }))
    };
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(ask("from-mini"), Some("mini"), cx)
        })
    });
    render_frames(cx, window);
    let response = answer.try_recv().expect("the dispatch answered");
    assert!(!response.panel.ok);
    assert!(response.panel.database.is_none(), "nothing ran");
    assert!(
        response
            .panel
            .error
            .as_deref()
            .is_some_and(|e| e.ends_with("The query is in its Database panel.")),
        "{:?}",
        response.panel.error
    );
    cx.update(|cx| {
        let app = app.read(cx);
        assert!(
            app.right_panel_tabs().tabs().is_empty() && !app.layout().right_panel_open,
            "the primary T's panel is untouched"
        );
        let database = app
            .right_panel_for_test()
            .read(cx)
            .database_for_test()
            .expect("database panel mounted by background sql");
        let db = database.read(cx);
        assert_eq!(db.pending_sql_for_test(&primary), None);
        assert_eq!(
            db.pending_sql_for_test(&linked).as_deref(),
            Some("select secret"),
            "it waits in the linked T's own editor"
        );
    });

    // The primary's agent drives its own T at once.
    let request = panel_request(json!({
        "requestId": "from-primary",
        "threadId": "thread-selected",
        "panel": "diff",
        "focusWindow": true,
    }));
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(request, None, cx)
        })
    });
    render_frames(cx, window);
    assert!(answer.try_recv().expect("answered").panel.ok);
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&conn_state::PanelSurface::Kind(
                conn_state::RightPanelTab::Diff
            ))
        );
    });
}

/// Past the cap of waiting queries, a new thread's query is refused with a reason; the queries
/// already accepted all stay.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn the_thirty_third_waiting_query_is_refused_and_the_first_kept(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx)
        })
    });
    render_frames(cx, window);
    let ask = |thread: String| {
        panel_request(json!({
            "requestId": format!("req-{thread}"),
            "threadId": thread,
            "panel": "database",
            "sql": format!("select '{thread}'"),
            "focusWindow": false,
        }))
    };
    let mut answers = Vec::new();
    for index in 0..33 {
        let rx = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(ask(format!("t{index}")), None, cx)
            })
        });
        render_frames(cx, window);
        answers.push(rx);
    }
    let outcomes: Vec<_> = answers
        .iter_mut()
        .map(|rx| rx.try_recv().expect("answered").panel)
        .collect();
    assert!(outcomes[..32].iter().all(|panel| panel.ok));
    let refused = &outcomes[32];
    assert!(!refused.ok);
    assert_eq!(
        refused.error.as_deref(),
        Some(crate::panels::TOO_MANY_PENDING_QUERIES)
    );
    let (first, last) = cx.update(|cx| {
        let app = app.read(cx);
        (
            app.panel_owner_for_test("t0"),
            app.panel_owner_for_test("t32"),
        )
    });
    cx.update(|cx| {
        let database = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .database_for_test()
            .expect("database panel mounted");
        let db = database.read(cx);
        assert_eq!(
            db.pending_sql_for_test(&first).as_deref(),
            Some("select 't0'")
        );
        assert_eq!(db.pending_sql_for_test(&last), None);
    });
}

/// A browser tab's address is saved when its page navigates, not only on panel actions, so a
/// restart reopens the page the tab was on. Saves wait for a pause and write off the UI
/// thread: a burst of navigations is one write.
#[gpui_kit::test]
fn a_browser_tab_reopens_on_the_page_it_navigated_to(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "conn-thread-panels-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://first.example/".into(), false, cx);
        })
    });
    render_frames(cx, window);
    let settle = |cx: &mut TestAppContext, ms: u64| {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(ms));
        cx.run_until_parked();
    };
    settle(cx, 1_000);
    let writes =
        |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).thread_panel_writes_for_test());
    let before = writes(cx);
    assert!(before >= 1, "opening the tab was saved");
    let id = cx.update(|cx| {
        app.read(cx)
            .right_panel_tabs()
            .last_browser()
            .expect("a browser tab")
    });
    let page = cx
        .update(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .and_then(|page| page.upgrade())
        .expect("the tab's page");
    // Links and redirects commit pages in quick succession; no panel action follows.
    for step in 1..=5 {
        cx.update(|cx| {
            page.update(cx, |page, cx| {
                page.commit_url_for_test(&format!("https://second.example/{step}"), cx)
            })
        });
        settle(cx, 100);
    }
    assert_eq!(writes(cx), before, "nothing is written during the burst");
    settle(cx, 600);
    assert_eq!(writes(cx), before + 1, "one write after it");
    let saved = std::fs::read_to_string(&path).expect("the layout was saved");
    assert!(saved.contains("https://second.example/5"), "{saved}");

    let (restart_window, restarted) = mount_two_thread_app(cx);
    cx.update(|cx| {
        restarted.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, restart_window);
    let target = cx.update(|cx| {
        let app = restarted.read(cx);
        let id = app.right_panel_tabs().last_browser().expect("restored tab");
        app.browser_target_for_test(id, cx)
    });
    assert_eq!(target.as_deref(), Some("https://second.example/5"));
    let _ = std::fs::remove_dir_all(dir);
}

/// The primary's panels are keyed by the environment id it reported last, saved with the
/// layout. At launch that id keys them at once; the same id confirmed changes nothing, another
/// id is another server that starts fresh while the old one's panels stay saved.
#[gpui_kit::test]
fn the_primary_keeps_its_panels_by_its_last_environment_id(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "conn-thread-panels-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");
    let diff = conn_state::PanelSurface::Kind(conn_state::RightPanelTab::Diff);
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Diff, cx);
            app.save_thread_panels_for_test(cx);
        })
    });
    cx.run_until_parked();

    // A relaunch: the panels show from the saved id before any snapshot.
    let relaunch = |cx: &mut TestAppContext| {
        let (window, app) = mount_two_thread_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_panels_path_for_test(path.clone(), cx);
                app.select_thread("thread-selected", cx);
            })
        });
        render_frames(cx, window);
        app
    };
    let tabs = |cx: &mut TestAppContext, app: &Entity<ConnMacApp>| {
        cx.update(|cx| app.read(cx).right_panel_tabs().tabs().to_vec())
    };
    let same = relaunch(cx);
    assert_eq!(
        tabs(cx, &same),
        std::slice::from_ref(&diff),
        "from the saved id"
    );
    cx.update(|cx| {
        same.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx)
        })
    });
    assert_eq!(
        tabs(cx, &same),
        std::slice::from_ref(&diff),
        "confirming it changes nothing"
    );

    let other = relaunch(cx);
    cx.update(|cx| {
        other.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-b", cx);
            app.save_thread_panels_for_test(cx);
        })
    });
    cx.run_until_parked();
    assert!(tabs(cx, &other).is_empty(), "another server starts fresh");
    let saved = std::fs::read_to_string(&path).expect("saved");
    assert!(
        saved.contains("\"primaryEnvironment\":\"env-b\""),
        "{saved}"
    );
    assert!(
        saved.contains("\"environment\":\"env-a\""),
        "the old server's panels stay saved under its id: {saved}"
    );
    let _ = window;
    let _ = std::fs::remove_dir_all(dir);
}

/// An agent's request for the primary is refused, with a reason to retry, until the server
/// confirmed its environment id on this connection: before the first snapshot, and again after
/// a reconnect until the next one. It is never filed under the id from before.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn the_primarys_agent_requests_wait_for_the_server_to_say_who_it_is(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    let ask = |id: &str| {
        panel_request(json!({
            "requestId": id,
            "threadId": "thread-other",
            "panel": "database",
            "sql": "select 1",
            "focusWindow": false,
        }))
    };
    let send = |cx: &mut TestAppContext, id: &str| {
        let mut rx = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(ask(id), None, cx)
            })
        });
        render_frames(cx, window);
        rx.try_recv().expect("answered").panel
    };
    let waiting = |cx: &mut TestAppContext, environment: &str| {
        cx.update(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .database_for_test()
                .and_then(|database| {
                    database
                        .read(cx)
                        .pending_sql_for_test(&conn_state::PanelOwner::new(
                            environment,
                            "thread-other",
                        ))
                })
        })
    };

    let early = send(cx, "before-snapshot");
    assert!(!early.ok);
    assert_eq!(early.error.as_deref(), Some(crate::app::PRIMARY_NOT_READY));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx)
        })
    });
    assert!(send(cx, "confirmed").ok);
    assert_eq!(waiting(cx, "env-a").as_deref(), Some("select 1"));

    // A reconnect reaches server B; until B's snapshot, nothing is filed under A.
    cx.update(|cx| app.update(cx, |app, cx| app.primary_disconnected_for_test(cx)));
    let after = send(cx, "after-reconnect");
    assert_eq!(after.error.as_deref(), Some(crate::app::PRIMARY_NOT_READY));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-b", cx)
        })
    });
    let filed = send(cx, "on-b");
    assert!(filed.ok);
    assert_eq!(waiting(cx, "env-b").as_deref(), Some("select 1"));
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).panel_owner_for_test("thread-other"),
            conn_state::PanelOwner::new("env-b", "thread-other")
        );
    });
}

/// A `thread-panels.json` of another format (an earlier build's) is set aside once as `.bak`,
/// and the panels start empty.
#[gpui_kit::test]
fn an_old_layout_file_is_set_aside_and_panels_start_empty(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "conn-thread-panels-{}",
        crate::commands::new_thread_id()
    ));
    std::fs::create_dir_all(&dir).expect("a temp folder");
    let path = dir.join("thread-panels.json");
    let old = r#"{"threads":[{"owner":"thread-selected","open":true,"tabs":[{"kind":"panel","tab":"files"}],"active":0}]}"#;
    std::fs::write(&path, old).expect("the old file");
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    assert!(cx.update(|cx| app.read(cx).right_panel_tabs().tabs().is_empty()));
    assert!(!path.exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("thread-panels.json.bak"))
            .as_deref()
            .ok(),
        Some(old)
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Quitting while a write is in flight loses nothing: the write finishes, and the layout
/// changed since is written after it.
#[gpui_kit::test]
fn quitting_during_a_write_leaves_the_final_layout_on_disk(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "conn-thread-panels-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Diff, cx);
            app.save_thread_panels_for_test(cx);
            assert!(app.thread_panel_write_in_flight_for_test());
            // A change lands while that write runs.
            app.add_right_panel_tab(conn_state::RightPanelTab::Files, cx);
        })
    });
    let _ = window;
    cx.quit();
    let saved = std::fs::read_to_string(&path).expect("written before quitting");
    let saved = conn_state::SavedThreadPanels::from_json(&saved).expect("this format");
    let tabs: Vec<_> = saved.threads[0].tabs.clone();
    assert_eq!(
        tabs,
        [
            conn_state::SavedSurface::Panel {
                tab: conn_state::RightPanelTab::Diff
            },
            conn_state::SavedSurface::Panel {
                tab: conn_state::RightPanelTab::Files
            },
        ],
        "the final layout"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A linked thread's project is on another machine. When this Mac has a checkout with a
/// `.env` at the same path, that is not the thread's database: the panel offers no `.env`
/// connection for it, and an agent's SQL with no connection chosen for that environment is
/// refused, never run against the local database.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn a_linked_threads_sql_never_uses_this_macs_env(cx: &mut TestAppContext) {
    let root = std::env::temp_dir().join(format!(
        "conn-linked-env-{}",
        crate::commands::new_thread_id()
    ));
    std::fs::create_dir_all(&root).expect("a temp checkout");
    std::fs::write(
        root.join(".env"),
        "DB_CONNECTION=sqlite\nDB_DATABASE=/nonexistent/local-only.sqlite\n",
    )
    .expect("a local .env");
    let root_text = root.to_string_lossy().into_owned();
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell(&root_text, "Mini database work"),
                cx,
            );
            app.select_thread("thread-mini", cx);
        })
    });
    render_frames(cx, window);
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "linked-sql",
                    "threadId": "thread-mini",
                    "panel": "database",
                    "sql": "select * from users",
                    "run": true,
                    "focusWindow": false,
                })),
                Some("mini"),
                cx,
            )
        })
    });
    render_frames(cx, window);
    let response = answer.try_recv().expect("answered").panel;
    let database = cx.update(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .database_for_test()
            .expect("database panel mounted by agent query")
    });
    assert!(
        !cx.update(|cx| database.read(cx).offers_env_connection_for_test(cx)),
        "no connection from this Mac's .env"
    );
    assert!(!response.ok);
    assert!(response.database.is_none(), "nothing ran");
    assert_eq!(
        response.error.as_deref(),
        Some(crate::panels::NO_LINKED_CONNECTION)
    );
    assert_eq!(
        cx.update(|cx| database.read(cx).sql_for_test(cx)),
        None,
        "no connection is chosen"
    );

    cx.update(|cx| {
        database.update(cx, |db, _| {
            db.set_linked_environment(None);
            assert!(db.local_env_connection().is_some(), "valid local .env");
        })
    });
    let _ = std::fs::remove_dir_all(root);
}

/// Switching to a thread whose panel is closed, with its browser tab selected, syncs no
/// annotations into that browser while its panel stays closed.
#[gpui_kit::test]
fn a_closed_panels_browser_gets_no_annotation_sync(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let (_, page_b) = open_thread_browser(cx, window, &app, "thread-other");
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    let (_, _page_a) = open_thread_browser(cx, window, &app, "thread-selected");
    let revision = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            page_b
                .upgrade()
                .map(|p| p.read(cx).chrome_snapshot().annotations_revision)
        })
        .expect("B's page is alive")
    };
    let before = revision(cx);
    // The project becomes ready while A shows.
    cx.update(|cx| {
        let panel = app.read(cx).right_panel_for_test().clone();
        panel.update(cx, |p, cx| {
            p.set_annotations(Vec::new(), Default::default(), true, Default::default(), cx)
        });
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    assert!(!cx.update(|cx| app.read(cx).layout().right_panel_open));
    assert_eq!(
        revision(cx),
        before,
        "a closed panel's browser receives no annotation sync"
    );
    cx.update(|cx| {
        let panel = app.read(cx).right_panel_for_test().clone();
        panel.update(cx, |p, cx| {
            p.set_annotations(
                Vec::new(),
                Default::default(),
                false,
                Default::default(),
                cx,
            )
        });
    });
    assert_eq!(revision(cx), before, "nor while its panel stays closed");

    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    render_frames(cx, window);
    let visible = cx.update(|cx| page_b.upgrade().map(|p| p.read(cx).visible_for_test()));
    assert_eq!(visible, Some(true), "opening the panel shows B's page");
}

/// Annotation and project syncs reach only the browser on screen, and only when they changed.
/// A hidden thread's page keeps its own project and catches up when it shows.
#[gpui_kit::test]
fn hidden_browsers_get_no_bridge_or_annotation_sync(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let (_, parity) = open_thread_browser(cx, window, &app, "thread-selected");
    let (_, other) = open_thread_browser(cx, window, &app, "thread-other");
    let revision = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            page.upgrade()
                .map(|p: Entity<crate::panels::BrowserPanelHandle>| {
                    p.read(cx).chrome_snapshot().annotations_revision
                })
        })
        .expect("the page is alive")
    };
    let project = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            page.upgrade()
                .map(|p: Entity<crate::panels::BrowserPanelHandle>| {
                    p.read(cx).project_for_test().map(str::to_owned)
                })
        })
        .expect("the page is alive")
    };
    let push = |cx: &mut TestAppContext, project_ready: bool| {
        cx.update(|cx| {
            let panel = app.read(cx).right_panel_for_test().clone();
            panel.update(cx, |p, cx| {
                p.set_annotations(
                    Vec::new(),
                    Default::default(),
                    project_ready,
                    Default::default(),
                    cx,
                )
            });
        });
    };
    assert_eq!(project(cx, &parity).as_deref(), Some("proj-parity"));
    assert_eq!(project(cx, &other).as_deref(), Some("proj-other"));
    let (hidden_before, shown_before) = (revision(cx, &parity), revision(cx, &other));

    push(cx, true);
    assert_eq!(
        revision(cx, &parity),
        hidden_before,
        "a hidden page receives no annotation sync"
    );
    assert_eq!(
        revision(cx, &other),
        shown_before + 1,
        "the shown page hears the change"
    );
    push(cx, true);
    assert_eq!(
        revision(cx, &other),
        shown_before + 1,
        "an unchanged queue does not bump the revision"
    );
    assert_eq!(
        project(cx, &parity).as_deref(),
        Some("proj-parity"),
        "nor does it move projects"
    );

    // A page that finishes loading while hidden gets no bridge until it shows.
    let bridge_injections = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            page.upgrade()
                .map(|p: Entity<crate::panels::BrowserPanelHandle>| {
                    p.read(cx).bridge_injections_for_test()
                })
        })
        .expect("the page is alive")
    };
    let load_end = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            if let Some(p) = page.upgrade() {
                let p: Entity<crate::panels::BrowserPanelHandle> = p;
                p.update(cx, |p, cx| p.load_end_for_test(cx));
            }
        });
    };
    // The same holds for the debug bar's host script on load start.
    let host_scripts = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            page.upgrade()
                .map(|p: Entity<crate::panels::BrowserPanelHandle>| {
                    p.read(cx).host_scripts_for_test()
                })
        })
        .expect("the page is alive")
    };
    let load_start = |cx: &mut TestAppContext, page: &gpui_kit::WeakEntity<_>| {
        cx.update(|cx| {
            if let Some(p) = page.upgrade() {
                let p: Entity<crate::panels::BrowserPanelHandle> = p;
                p.update(cx, |p, cx| p.load_start_for_test(cx));
            }
        });
    };
    let hidden_hosts = host_scripts(cx, &parity);
    load_start(cx, &parity);
    assert_eq!(
        host_scripts(cx, &parity),
        hidden_hosts,
        "a hidden page that starts loading runs no host script"
    );
    let shown_hosts = host_scripts(cx, &other);
    load_start(cx, &other);
    assert_eq!(
        host_scripts(cx, &other),
        shown_hosts + 1,
        "a shown page gets its host script on load start"
    );

    let bridge_before = bridge_injections(cx, &parity);
    load_end(cx, &parity);
    assert_eq!(
        bridge_injections(cx, &parity),
        bridge_before,
        "a hidden page that loads runs no bridge"
    );
    let shown_injections = bridge_injections(cx, &other);
    load_end(cx, &other);
    assert_eq!(
        bridge_injections(cx, &other),
        shown_injections + 1,
        "a shown page gets its bridge on load"
    );

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    assert_eq!(
        bridge_injections(cx, &parity),
        bridge_before + 1,
        "the hidden page takes its bridge once it shows"
    );
    assert_eq!(
        host_scripts(cx, &parity),
        hidden_hosts + 1,
        "and its host script, once"
    );
    assert_eq!(project(cx, &parity).as_deref(), Some("proj-parity"));
    assert!(
        revision(cx, &parity) > hidden_before,
        "the page catches up on the queue once it shows"
    );
    assert_eq!(project(cx, &other).as_deref(), Some("proj-other"));
}

/// A thread with no tabs shows the launcher, never another thread's browser.
#[gpui_kit::test]
fn an_empty_thread_never_shows_another_threads_browser(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let (_, page_a) = open_thread_browser(cx, window, &app, "thread-selected");
    // B opens and closes a browser tab, so Browser is its last tab kind with none left.
    let (b_tab, _) = open_thread_browser(cx, window, &app, "thread-other");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(&conn_state::PanelSurface::Browser(b_tab), cx);
            app.toggle_right_panel(cx);
            // The next chat sync (any batch from the server) pushes the panel's surface.
            app.select_thread("thread-other", cx);
        })
    });
    render_frames(cx, window);
    assert!(cx.update(|cx| app.read(cx).right_panel_shows_launcher_for_test()));
    let visible = cx.update(|cx| page_a.upgrade().map(|p| p.read(cx).visible_for_test()));
    assert_eq!(
        visible,
        Some(false),
        "A's page stays hidden behind B's launcher"
    );
}

/// A discarded draft's browser stays while `Undo` can bring the draft back, and goes when the
/// notice expires.
#[gpui_kit::test]
fn a_discarded_drafts_browser_goes_when_undo_expires(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
    });
    type_into_composer(cx, window, &app, "draft with a page");
    let draft = cx
        .update(|cx| app.read(cx).open_draft_id_for_test())
        .expect("the draft is open");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx)
        })
    });
    render_frames(cx, window);
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("the draft has a browser tab");
    let page = cx
        .update(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser");

    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.discard_draft_row(&draft, window, cx));
    });
    render_frames(cx, window);
    assert!(
        page.upgrade().is_some(),
        "Undo can still bring the draft and its page back"
    );

    cx.executor()
        .advance_clock(Duration::from_secs(conn_state::DISCARD_UNDO_SECS + 1));
    render_frames(cx, window);
    assert!(
        page.upgrade().is_none(),
        "an expired discard releases the draft's browser"
    );
}

/// Recovered panel sessions whose owner thread arrives after `PanelSessions::on_recovered` fires
/// (for example during a handover before linked shells sync) are retried as shells update instead
/// of being dropped and expiring after `UNCLAIMED_GRACE`.
#[gpui_kit::test]
fn a_recovered_panel_waits_for_its_linked_thread_and_mounts_once_the_shell_syncs(
    cx: &mut TestAppContext,
) {
    use conn_panel_browser::addons::{PanelAddon, PanelAddonManifest};
    use conn_panel_browser::panel_service::{
        BridgeSessionId, HostCompatInputs, SessionConfig, SessionLedger, SessionSnapshot,
    };
    use conn_panel_browser::panel_session::{
        AutoService, PanelSessions, ServiceTransport as _, UNCLAIMED_GRACE,
    };
    use conn_panel_browser::web_panel::WebPanelConfig;

    let (window, app) = mount_two_thread_app(cx);
    let mini_shell = linked_mini_shell("/work/mini", "Mini Mission Control");
    let linked_thread = mini_shell
        .threads
        .iter()
        .find(|t| t.title == "Mini Mission Control")
        .map(|t| t.id.clone())
        .expect("linked thread");
    let owner_key = format!("mini:{linked_thread}\u{1f}orbit");
    let orphan_key = "mini:missing-thread\u{1f}orbit".to_owned();

    let addon = PanelAddon {
        manifest: PanelAddonManifest {
            id: "orbit".to_owned(),
            name: "Mission Control".to_owned(),
            icon: Some("orbit".to_owned()),
            entry: None,
            url: Some("https://mission-control.test".to_owned()),
            dev_url: None,
            preview_url: None,
            profile_origins: Some(std::collections::BTreeSet::from([
                "https://mission-control.test".to_owned(),
            ])),
            orbit_project: Some("orbit-panel".to_owned()),
            orbit_route: None,
            needs_project: false,
            capabilities: vec!["api.send".to_owned()],
            tools: Vec::new(),
            webmcp: false,
            order: None,
            settings: None,
        },
        root_dir: None,
        entry_rel_path: None,
        bundled: false,
        synced: true,
        placeholder: None,
    };
    let panel_cfg = WebPanelConfig::for_addon(&addon);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_panel_addons_for_test(vec![addon], cx);
        });
    });

    let service = AutoService::new();
    let recovered_id = BridgeSessionId(42);
    let orphan_id = BridgeSessionId(43);
    let snapshot_for = |id: BridgeSessionId, key: &str| {
        let port = 49_000 + id.0 as u16;
        let base_url = format!("http://127.0.0.1:{port}");
        let fingerprint = HostCompatInputs::for_config(&panel_cfg, Some(&base_url)).fingerprint();
        let config: SessionConfig = serde_json::from_value(json!({
            "panel_id": "orbit",
            "registration_id": "orbit",
            "is_remote": true,
            "mounted_origin": "https://mission-control.test",
            "capabilities": { "api_send": true },
            "owner_panel_key": key,
            "host_compat_fingerprint": fingerprint,
        }))
        .expect("valid session config");
        SessionSnapshot {
            session_id: id,
            port,
            bearer_token: format!("tok-{}", id.0),
            config,
        }
    };
    service.leave_running(vec![
        snapshot_for(recovered_id, &owner_key),
        snapshot_for(orphan_id, &orphan_key),
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let ledger_path = dir.path().join("panel-sessions.json");
    let mut ledger = SessionLedger {
        service: Some(service.identity()),
        sessions: std::collections::BTreeMap::new(),
        ..SessionLedger::default()
    };
    ledger.sessions.insert(owner_key, recovered_id);
    ledger.sessions.insert(orphan_key.clone(), orphan_id);
    ledger.save(&ledger_path).expect("save ledger");

    cx.update(|cx| {
        PanelSessions::install(service.clone(), Some(ledger_path), cx);
        let weak = app.downgrade();
        PanelSessions::on_recovered(cx, move |owners, cx| {
            let owners = owners.clone();
            let weak = weak.clone();
            let _ = window.update(cx, move |_, window, cx| {
                let _ = weak.update(cx, |app, cx| {
                    app.mount_recovered_panels(&owners, window, cx);
                });
            });
        });
    });

    // Trigger recovery before `"mini"` has synced: both owners wait in pending_recovered_panel_owners.
    service.recover();
    render_frames(cx, window);
    assert_eq!(
        cx.update(|cx| app.read(cx).pending_recovered_panel_owners_for_test().len()),
        2,
        "unready recovered owners are retained instead of dropped"
    );

    // Once `"mini"` syncs, its recovered panel mounts automatically while the missing thread waits.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test("mini", "mini", mini_shell, cx);
        });
    });
    render_frames(cx, window);
    assert_eq!(
        cx.update(|cx| app.read(cx).pending_recovered_panel_owners_for_test()),
        std::collections::BTreeSet::from([orphan_key]),
        "the linked thread's panel mounted as soon as its shell arrived"
    );
    assert!(
        service.session(recovered_id).is_some(),
        "the recovered session was claimed before expiry"
    );

    // Once UNCLAIMED_GRACE elapses, the orphan is closed and pruned on the next retry.
    cx.executor().advance_clock(UNCLAIMED_GRACE);
    render_frames(cx, window);
    assert!(
        service.session(orphan_id).is_none(),
        "the unclaimed orphan expired"
    );
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.retry_pending_recovered_panels(window, cx));
    });
    assert!(
        cx.update(|cx| app
            .read(cx)
            .pending_recovered_panel_owners_for_test()
            .is_empty()),
        "expired recovered keys are pruned"
    );
}
