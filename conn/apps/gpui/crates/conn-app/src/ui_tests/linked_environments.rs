//! Linked environment tests: listed threads, remote children, switched-off environments and catalogs.

use conn_contract::from_json;
use conn_state::{ProjectShell, ShellState, ThreadState, TimelineEntry};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, MouseButton, TestAppContext};
use serde_json::json;

use super::{
    ThreadSeedSpec, center_by_label, has_label, kitchen_sink_shell, kitchen_sink_thread,
    linked_mini_shell, make_thread_shell, mount_app, open_thread, server_config_of,
};

#[gpui_kit::test]
fn threads_of_a_linked_environment_are_listed_and_name_their_environment_in_the_hover_card(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            let project: ProjectShell = match from_json(json!({
                "id": "proj-mini",
                "title": "orbit",
                "workspaceRoot": "/Users/mini/orbit",
                "defaultModelSelection": null,
                "scripts": [],
                "createdAt": "2026-11-20T09:00:00.000Z",
                "updatedAt": "2026-11-22T15:00:00.000Z",
            })) {
                Ok(project) => project,
                Err(err) => panic!("linked ProjectShell failed: {err}"),
            };
            let thread = make_thread_shell(ThreadSeedSpec {
                id: "thread-mini",
                project_id: "proj-mini",
                title: "Map Stalled Orbit Threads and PRs",
                status: "completed",
                activity_run_status: None,
                pinned_at: None,
                settled_at: None,
                pending_kind: None,
            });
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                ShellState::from_parts(vec![project], vec![thread], Vec::new(), Some(1)),
                cx,
            );
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The merged list shows the other environment's thread beside the primary one's, and
        // its row carries no machine icon: the hover card names the environment.
        let _ = window.find_by_label("Map Stalled Orbit Threads and PRs");
        let _ = window.find_by_label("Failed thread card");
        assert!(
            window.try_find_by_label("Environment mini").is_none(),
            "a row shows no environment icon"
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_hover_for_test("thread-mini", cx)
        });
    });
    for _ in 0..3 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
    assert!(
        cx.update_window(window, |_, w, cx| has_label(w, cx, "Environment mini"))
            .unwrap_or(false),
        "the hover card names the environment"
    );
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.thread_environment_for_test("thread-mini").as_deref(),
            Some("mini")
        );
        assert_eq!(app.thread_environment_for_test("thread-failed"), None);
    });
}

#[gpui_kit::test]
fn remote_child_opens_from_its_parent_card_without_a_sidebar_row(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = kitchen_sink_shell();
            let thread = shell
                .threads
                .iter_mut()
                .find(|t| t.id == "thread-selected")
                .unwrap();
            thread.orbit_project = Some(Some(conn_contract::OrbitProjectRef {
                id: 85,
                slug: "mini".to_owned(),
            }));
            app.set_shell(shell, cx);
            let mut mini = linked_mini_shell("/work/mini", "Mini diagnostics");
            mini.threads[0].delegated_from = Some(
                from_json(json!({
                    "environmentId": "agent", "threadId": "thread-selected", "title": "Parent"
                }))
                .unwrap(),
            );
            app.add_linked_shell_for_test("mini", "mini", mini, cx);
            let mut parent = kitchen_sink_thread();
            parent
                .entries
                .retain(|row| matches!(row, TimelineEntry::Subagent { .. }));
            if let TimelineEntry::Subagent {
                child_thread_id,
                remote_child,
                ..
            } = &mut parent.entries[0]
            {
                *child_thread_id = None;
                *remote_child = Some(
                    from_json(json!({
                        "threadId": "thread-mini", "environmentId": "mini", "label": "Mini"
                    }))
                    .unwrap(),
                );
            }
            app.set_thread_for_test("thread-selected".to_owned(), parent, cx);
            app.select_workspace(Some(conn_state::orbit_filing_key(85)), cx);
        });
    });
    cx.update_window(window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find_by_label("Mini diagnostics").is_none());
        let card = center_by_label(w, cx, "Open Inspect sidebar card hover styles");
        w.pointer_down(card, MouseButton::Left, cx);
        w.pointer_up(card, MouseButton::Left, cx);
        w.render_frame(cx);
        assert!(w.try_find_by_label("Thread mark: thread-mini").is_none());
    })
    .unwrap();
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-mini"));
    assert_eq!(
        cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
        Some(conn_state::orbit_filing_key(85))
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test("thread-mini")),
        Some("mini".to_owned())
    );
}

#[gpui_kit::test]
fn a_saved_environment_lists_its_threads_while_it_is_offline_and_its_switch_takes_them_out_and_back(
    cx: &mut TestAppContext,
) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            // Restored from its last snapshot: no connection, as when it is asleep.
            app.add_linked_shell_for_test(
                "studio",
                "superheroicons / studio",
                linked_mini_shell("/work/studio", "Icon audit"),
                cx,
            );
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(
            app.merged_thread_ids_for_test()
                .contains(&"thread-mini".to_owned())
        );
        let rows = app.linked_settings_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "superheroicons / studio");
        assert!(rows[0].enabled);
        assert_eq!(
            rows[0].state,
            crate::orbit_sync::LinkedEnvironmentState::Offline
        );
        assert_eq!(rows[0].thread_count, 1);
    });

    // Conn's switch: off takes the environment's threads out of the list and keeps it saved.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("studio", false, cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(
            !app.merged_thread_ids_for_test()
                .contains(&"thread-mini".to_owned())
        );
        let rows = app.linked_settings_rows();
        assert_eq!(
            rows.len(),
            1,
            "it stays listed in Settings, to switch back on"
        );
        assert!(!rows[0].enabled);
        assert_eq!(
            rows[0].state,
            crate::orbit_sync::LinkedEnvironmentState::Off
        );
    });
}

/// `linked_mini_shell` with its project and thread renamed to `name`.
fn linked_shell_named(name: &str) -> ShellState {
    let mut shell = linked_mini_shell(&format!("/work/{name}"), name);
    shell.projects[0].id = format!("proj-{name}");
    shell.threads[0].id = format!("thread-{name}");
    shell.threads[0].project_id = format!("proj-{name}");
    shell
}

#[gpui_kit::test]
fn a_switched_off_environment_does_not_claim_a_configured_id_it_shares(cx: &mut TestAppContext) {
    // `a` and `b` report the same configured id (a copied state home). The parent lives on
    // `a`; its task on `c` asks for approval and names the parent's server by that id.
    let mut task = make_thread_shell(ThreadSeedSpec {
        id: "thread-task",
        project_id: "proj-c",
        title: "Task",
        status: "running",
        activity_run_status: Some("running"),
        pinned_at: None,
        settled_at: None,
        pending_kind: Some("command"),
    });
    task.delegated_from = Some(
        from_json(json!({
            "environmentId": "shared", "threadId": "thread-a", "title": "Parent"
        }))
        .unwrap(),
    );
    let mut c = linked_shell_named("c");
    c.threads = vec![task];
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            for (id, shell) in [
                ("a", linked_shell_named("a")),
                ("b", linked_shell_named("b")),
                ("c", c),
            ] {
                app.set_linked_config_for_test(id, server_config_of(&format!("{id}-config")));
                app.add_linked_shell_for_test(id, id, shell, cx);
            }
            app.set_linked_config_for_test("a", server_config_of("shared"));
            app.set_linked_config_for_test("b", server_config_of("shared"));
            app.set_linked_environment_enabled("b", false, cx);
        });
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).merged_subagent_request_for_test("thread-a")),
        Some(conn_state::PendingSubagentRequest::Approval),
        "`b` is off, so the id names `a`"
    );
}

#[gpui_kit::test]
fn a_switched_away_primary_does_not_lend_its_configured_id_to_the_new_one(cx: &mut TestAppContext) {
    // The primary was `a` (config id `a-config`); the app switched to another server, which has
    // not reported its config yet. `a` is now linked and holds the parent; its task on `c`
    // names the parent's server `a-config`.
    let mut task = make_thread_shell(ThreadSeedSpec {
        id: "thread-task",
        project_id: "proj-c",
        title: "Task",
        status: "running",
        activity_run_status: Some("running"),
        pinned_at: None,
        settled_at: None,
        pending_kind: Some("command"),
    });
    task.delegated_from = Some(
        from_json(json!({
            "environmentId": "a-config", "threadId": "thread-a", "title": "Parent"
        }))
        .unwrap(),
    );
    let mut c = linked_shell_named("c");
    c.threads = vec![task];
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("a-config", cx);
            app.switch_server_state_for_test(cx);
            app.set_shell(kitchen_sink_shell(), cx);
            for (id, configured, shell) in [
                ("a", "a-config", linked_shell_named("a")),
                ("c", "c-config", c),
            ] {
                app.set_linked_config_for_test(id, server_config_of(configured));
                app.add_linked_shell_for_test(id, id, shell, cx);
            }
        });
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).merged_subagent_request_for_test("thread-a")),
        Some(conn_state::PendingSubagentRequest::Approval),
        "`a-config` names linked `a`, not the new primary"
    );
}

#[gpui_kit::test]
fn a_linked_scratch_thread_shows_its_title_without_machine_metadata(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/Users/mini/.conn/scratch", "Quick question"),
                cx,
            );
            app.set_linked_scratch_root_for_test("mini", "/Users/mini/.conn/scratch");
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("Quick question").is_some());
        assert!(window.try_find_by_label("Machine mini").is_none());
    });
}

#[gpui_kit::test]
fn the_shelf_counts_older_settled_threads_of_every_environment(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    let item = |before: &str, project: &str, count: i64| {
        from_json(json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 1,
                "snapshotSequence": 5,
                "projects": [{
                    "id": project, "title": project, "workspaceRoot": format!("/w/{project}"),
                    "defaultModelSelection": null, "scripts": [],
                    "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
                }],
                "threads": [],
                "archivedThreads": [],
                "olderSettled": { "before": before, "asOfSequence": 5,
                    "counts": [{ "projectId": project, "count": count }] }
            }
        }))
        .expect("snapshot decodes")
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut primary = ShellState::default();
            primary.apply(item("2026-11-10T00:00:00.000Z", "proj-primary", 3));
            app.set_shell(primary, cx);
            let mut mini = ShellState::default();
            mini.apply(item("2026-11-12T00:00:00.000Z", "proj-mini", 5));
            app.add_linked_shell_for_test("mini", "mini", mini, cx);
        });
    });
    cx.read(|cx| {
        // 3 on this environment and 5 on mini: both count toward "Show more".
        assert_eq!(app.read(cx).unloaded_older_settled_for_test(), 8);
    });
}

#[gpui_kit::test]
fn the_composer_reads_the_catalog_of_the_open_threads_environment(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/Users/mini/work", "Mini thread"),
                cx,
            );
            app.set_linked_config_for_test(
                "mini",
                std::sync::Arc::new(conn_state::providers::ServerConfigState::new()),
            );
            // A thread of this environment: its own catalog.
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
            assert!(app.active_server_config_is_primary_for_test());
            // A thread of mini: mini's catalog.
            app.set_thread_for_test(
                "thread-mini".to_owned(),
                ThreadState::new("thread-mini"),
                cx,
            );
            assert!(!app.active_server_config_is_primary_for_test());
            // And back.
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
            assert!(app.active_server_config_is_primary_for_test());
        });
    });
}

/// The context meter's popover opens when the pointer rests on the meter and closes when it
/// leaves the meter and the popover, with web's 150ms delays; a click pins it open.
#[gpui_kit::test]
fn the_context_meter_popover_closes_when_the_pointer_leaves(cx: &mut TestAppContext) {
    use std::time::Duration;

    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    let open =
        |cx: &mut TestAppContext| cx.update(|cx| composer.read(cx).context_meter_open_for_test());
    let settle = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
    };
    let delay = Duration::from_millis(150);

    cx.update(|cx| {
        composer.update(cx, |composer, cx| {
            composer.set_context_window(Some(Default::default()), cx);
            composer.meter_trigger_hover(true, delay, cx);
        });
    });
    assert!(!open(cx), "hover alone waits out the open delay");
    settle(cx);
    assert!(open(cx), "resting on the meter opens the popover");

    cx.update(|cx| composer.update(cx, |c, cx| c.meter_trigger_hover(false, delay, cx)));
    settle(cx);
    assert!(!open(cx), "leaving the meter closes the popover");

    // A click pins it; the pointer leaving then does not close it.
    cx.update(|cx| {
        composer.update(cx, |c, cx| {
            c.meter_trigger_hover(true, delay, cx);
            c.meter_click(cx);
            c.meter_trigger_hover(false, delay, cx);
        });
    });
    settle(cx);
    assert!(open(cx), "a clicked popover stays open");
}

#[gpui_kit::test]
fn parent_breadcrumb_stays_on_the_delegating_environment_before_its_shell_loads(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut shell = linked_mini_shell("/work/mini", "Mini diagnostics");
            shell.threads[0].delegated_from = Some(conn_contract::OrchestrationV2LinkedSender {
                environment_id: "env-parent".into(),
                thread_id: "unloaded-parent".into(),
                title: "Original request".into(),
            });
            app.set_shell(shell, cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-parent")],
                None,
            ));
            app.select_thread("thread-mini", cx);
        })
    });
    super::render_twice(cx, window);
    super::click_row(
        cx,
        window,
        "Open parent thread: Original request",
        MouseButton::Left,
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).pending_child_for_test()),
        Some(("env-parent".into(), "unloaded-parent".into()))
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("env-parent", silent_config(), cx);
            app.set_linked_status_for_test(
                "env-parent",
                conn_client::ConnectionStatus::Connected,
                cx,
            );
        })
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("unloaded-parent"));
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test("unloaded-parent"))
            .as_deref(),
        Some("env-parent")
    );
    let updated = from_json(json!({
        "kind": "thread.updated", "sequence": 2, "location": "active",
        "thread": kitchen_sink_shell().threads.remove(0)
    }))
    .unwrap();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_event_for_test(conn_client::ClientEvent::Shell(updated), cx);
        });
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("unloaded-parent"));

    let removed: conn_state::ShellStreamItem = from_json(json!({
        "kind": "thread.removed", "sequence": 3, "location": "active", "threadId": "unloaded-parent"
    }))
    .unwrap();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_event_for_test(conn_client::ClientEvent::Shell(removed.clone()), cx);
        })
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("unloaded-parent"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_linked_shell_batch_for_test("env-parent", vec![removed], cx);
        })
    });
    assert_ne!(open_thread(cx, &app).as_deref(), Some("unloaded-parent"));
}

#[gpui_kit::test]
fn disabling_the_owner_of_an_unlisted_parent_selects_the_next_thread(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(linked_mini_shell("/work/mini", "Mini diagnostics"), cx);
            app.connect_linked_for_test("env-parent", silent_config(), cx);
            app.open_remote_child("env-parent", "unloaded-parent", cx);
            app.set_linked_environment_enabled("env-other", false, cx);
            assert_eq!(app.selected_thread_for_test(), Some("unloaded-parent"));

            app.set_linked_environment_enabled("env-parent", false, cx);
            assert_eq!(app.selected_thread_for_test(), Some("thread-mini"));
            app.apply_event_for_test(
                conn_client::ClientEvent::Shell(
                    from_json(json!({"kind": "synchronized"})).unwrap(),
                ),
                cx,
            );
            assert_eq!(app.selected_thread_for_test(), Some("thread-mini"));
            assert_eq!(app.thread_environment_for_test("unloaded-parent"), None);
        });
    });
}

#[gpui_kit::test]
fn an_unlisted_parent_on_the_primary_stays_selected_until_its_stream_refuses_it(
    cx: &mut TestAppContext,
) {
    use conn_client::ClientEvent;

    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            let primary = app.primary_environment_id_for_test();
            app.open_remote_child(&primary, "unlisted-parent", cx);
            app.apply_event_for_test(
                ClientEvent::Shell(from_json(json!({"kind": "synchronized"})).unwrap()),
                cx,
            );
        })
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("unlisted-parent"));
    let missing = || ClientEvent::StreamEnded {
        tag: "orchestration.subscribeThread".into(),
        key: "unlisted-parent".into(),
        error: Some("Thread does not exist.".into()),
        generation: None,
    };
    cx.update(|cx| app.update(cx, |app, cx| app.apply_event_for_test(missing(), cx)));
    assert_ne!(open_thread(cx, &app).as_deref(), Some("unlisted-parent"));

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_remote_child(
                &app.primary_environment_id_for_test(),
                "unlisted-parent",
                cx,
            );
            app.select_thread("thread-selected", cx);
            app.apply_event_for_test(missing(), cx);
        })
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-selected"));
}

/// A Node the Gateway lists, registered.
pub(super) fn node_target(server_id: &str) -> conn_desktop::orbit::OrbitServerTarget {
    use conn_desktop::orbit::OrbitTargetKind;
    conn_desktop::orbit::OrbitServerTarget {
        kind: OrbitTargetKind::Node {
            node_name: server_id.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
        ..unlinked_instance(server_id)
    }
}

/// An Orbit Instance nobody linked, awake, as the Gateway lists it.
pub(super) fn unlinked_instance(server_id: &str) -> conn_desktop::orbit::OrbitServerTarget {
    use conn_desktop::orbit::{OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    OrbitServerTarget {
        server_id: server_id.to_owned(),
        label: server_id.to_owned(),
        url: format!("https://{server_id}.example.test"),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Instance {
            instance_id: 42,
            instance_name: "issue-verification".to_owned(),
            project_id: Some(7),
            project_name: Some("dlf-leden".to_owned()),
            project_slug: Some("dlf-leden".to_owned()),
            node_name: Some("beast".to_owned()),
            instance_url: None,
            power_state: None,
        },
    }
}

/// A linked connection that never answers: the test reports its status itself.
fn silent_config() -> conn_client::ServerConfig {
    conn_client::ServerConfig {
        http_base_url: url::Url::parse("http://127.0.0.1:9").unwrap(),
        credential: conn_client::Credential::Bearer("test-token".to_owned()),
    }
}

/// Mounts the kitchen sink with `thread-selected` open and one unlinked Instance in the fleet,
/// then opens its subagent `thread-child` from the parent.
fn click_unlinked_subagent(cx: &mut TestAppContext) -> gpui_kit::Entity<crate::app::ConnApp> {
    let (_window, app) = mount_app(cx);
    // The linked connection runs on the client's own thread.
    cx.executor().allow_parking();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-dlf")],
                None,
            ));
            app.open_remote_child("env-dlf", "thread-child", cx);
        });
    });
    app
}

fn chat_notice(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
) -> Option<String> {
    cx.read(|cx| {
        app.read(cx)
            .chat_for_test()
            .read(cx)
            .notice_for_test()
            .map(str::to_owned)
    })
}

fn chat_error(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
) -> Option<String> {
    cx.read(|cx| app.read(cx).chat_for_test().read(cx).error_for_test())
}

#[gpui_kit::test]
fn a_subagent_on_an_unlinked_instance_links_it_through_orbit_and_opens_once_it_connects(
    cx: &mut TestAppContext,
) {
    let app = click_unlinked_subagent(cx);
    // The click switches the Instance on, as Settings › Connections does, and waits for it.
    cx.read(|cx| {
        let app = app.read(cx);
        // The click connects it for this work only: the user's own links stay as they were.
        assert!(app.linked_instance_settings_for_test().is_empty());
        assert!(app.linked_demand_for_test().contains("env-dlf"));
        assert_eq!(
            app.pending_child_for_test(),
            Some(("env-dlf".to_owned(), "thread-child".to_owned()))
        );
        assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
    });
    let notice = chat_notice(cx, &app).unwrap_or_default();
    assert!(notice.starts_with("Connecting to "), "notice: {notice}");
    assert_eq!(chat_error(cx, &app), None);

    // Orbit paired it: once it connects, the subagent opens on it.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("env-dlf", silent_config(), cx);
            app.set_linked_status_for_test("env-dlf", conn_client::ConnectionStatus::Connected, cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected_thread_for_test(), Some("thread-child"));
        assert_eq!(
            app.thread_environment_for_test("thread-child").as_deref(),
            Some("env-dlf")
        );
        assert_eq!(app.pending_child_for_test(), None);
    });
    assert_eq!(chat_notice(cx, &app), None);
    assert_eq!(chat_error(cx, &app), None);
}

/// A subagent click is a passive open: on an Instance the fleet reports asleep it says so and
/// never wakes it, holds it or pairs it, saved copy or not.
#[gpui_kit::test]
fn linked_environments_a_subagent_on_a_sleeping_instance_never_wakes_it(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    let mut asleep = unlinked_instance("env-dlf");
    if let conn_desktop::orbit::OrbitTargetKind::Instance { power_state, .. } = &mut asleep.kind {
        *power_state = Some(conn_desktop::orbit::tasks::PowerState::Stopped);
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![asleep],
                None,
            ));
            app.open_remote_child("env-dlf", "thread-child", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.waking_instance_for_test(), None, "nothing is woken");
        assert_eq!(app.pending_child_for_test(), None);
        assert!(!app.linked_demand_for_test().contains("env-dlf"));
        assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
    });
    let error = chat_error(cx, &app).unwrap_or_default();
    assert!(error.contains("is asleep"), "error: {error}");

    // Its saved copy opens, as a device cache read, and says it is asleep: still no wake.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.open_remote_child("env-dlf", "thread-mini", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.waking_instance_for_test(), None, "nothing is woken");
        assert_eq!(app.selected_thread_for_test(), Some("thread-mini"));
        assert!(
            !app.planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-dlf")
        );
    });
}

#[gpui_kit::test]
fn a_waiting_subagent_does_not_open_after_the_user_moved_to_another_thread(
    cx: &mut TestAppContext,
) {
    let app = click_unlinked_subagent(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-pinned", cx);
            app.connect_linked_for_test("env-dlf", silent_config(), cx);
            app.set_linked_status_for_test("env-dlf", conn_client::ConnectionStatus::Connected, cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected_thread_for_test(), Some("thread-pinned"));
        assert_eq!(app.pending_child_for_test(), None);
    });
    assert_eq!(chat_notice(cx, &app), None);
}

#[gpui_kit::test]
fn a_subagent_on_a_machine_orbit_does_not_list_says_so(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.open_remote_child("env-gone", "thread-child", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.pending_child_for_test(), None);
        assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
        assert!(app.linked_instance_settings_for_test().is_empty());
    });
    let error = chat_error(cx, &app).unwrap_or_default();
    assert!(
        error.contains("Orbit doesn’t list env-gone"),
        "error: {error}"
    );
    assert_eq!(chat_notice(cx, &app), None);
}

#[gpui_kit::test]
fn leaving_the_parent_while_a_subagent_connects_clears_its_notice_at_once(cx: &mut TestAppContext) {
    let app = click_unlinked_subagent(cx);
    assert!(chat_notice(cx, &app).is_some());
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-pinned", cx)));
    cx.read(|cx| assert_eq!(app.read(cx).pending_child_for_test(), None));
    assert_eq!(chat_notice(cx, &app), None);
    assert_eq!(chat_error(cx, &app), None);
}

#[gpui_kit::test]
fn a_saved_subagent_of_an_unconnected_instance_opens_and_links_that_instance(
    cx: &mut TestAppContext,
) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-dlf")],
                None,
            ));
            // Its saved copy lists the child; nothing connects it.
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.open_remote_child("env-dlf", "thread-mini", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected_thread_for_test(), Some("thread-mini"));
        // The click connects it for this work only: the user's own links stay as they were.
        assert!(app.linked_instance_settings_for_test().is_empty());
        assert!(app.linked_demand_for_test().contains("env-dlf"));
        assert_eq!(app.pending_child_for_test(), None);
    });
}

/// After a restart nothing connected the asleep Instance yet: a receipt that names it by the id
/// its own server reports still finds it through its saved copy.
#[gpui_kit::test]
fn a_saved_subagent_named_by_its_servers_own_id_opens_before_that_server_connects(
    cx: &mut TestAppContext,
) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-dlf")],
                None,
            ));
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.set_saved_server_id_for_test("env-dlf", "desc-dlf");
            app.open_remote_child("desc-dlf", "thread-mini", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.selected_thread_for_test(), Some("thread-mini"));
        // The click connects it for this work only: the user's own links stay as they were.
        assert!(app.linked_instance_settings_for_test().is_empty());
        assert!(app.linked_demand_for_test().contains("env-dlf"));
    });
    assert_eq!(chat_error(cx, &app), None);
}

#[gpui_kit::test]
fn a_new_thread_started_while_a_subagent_connects_shows_no_connecting_notice(
    cx: &mut TestAppContext,
) {
    let app = click_unlinked_subagent(cx);
    assert!(chat_notice(cx, &app).is_some());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-parity".to_owned(), None, cx);
        });
    });
    assert!(cx.read(|cx| app.read(cx).open_draft_for_test().is_some()));
    assert_eq!(chat_notice(cx, &app), None);
}

fn remote_work(parent: &str, environment: &str, thread: &str) -> conn_cache::RemoteChildWork {
    conn_cache::RemoteChildWork {
        parent_thread_id: parent.to_owned(),
        environment_id: environment.to_owned(),
        thread_id: thread.to_owned(),
    }
}

/// Mounts the kitchen sink with two unlinked Instances in the fleet and nothing open.
fn mount_with_instances(cx: &mut TestAppContext) -> gpui_kit::Entity<crate::app::ConnApp> {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-dlf"), unlinked_instance("env-other")],
                None,
            ));
        });
    });
    app
}

#[gpui_kit::test]
fn two_children_on_one_machine_need_one_connection_released_when_the_last_finishes(
    cx: &mut TestAppContext,
) {
    let app = mount_with_instances(cx);
    let demand = |cx: &mut TestAppContext| {
        let mut ids: Vec<String> =
            cx.read(|cx| app.read(cx).work_demand_for_test().into_iter().collect());
        ids.sort();
        ids
    };
    // Two unsettled parents, each with a child running on env-dlf.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_work_demand_for_test(
                &[
                    remote_work("thread-selected", "env-dlf", "child-1"),
                    remote_work("thread-pinned", "env-dlf", "child-2"),
                ],
                cx,
            );
        });
    });
    assert_eq!(demand(cx), vec!["env-dlf".to_owned()]);
    cx.read(|cx| assert!(app.read(cx).linked_instance_settings_for_test().is_empty()));

    // One finishes: the other still needs the machine.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_work_demand_for_test(
                &[remote_work("thread-pinned", "env-dlf", "child-2")],
                cx,
            );
        });
    });
    assert_eq!(demand(cx), vec!["env-dlf".to_owned()]);

    // The last one finishes: no reason is left.
    cx.update(|cx| app.update(cx, |app, cx| app.apply_work_demand_for_test(&[], cx)));
    assert!(demand(cx).is_empty());
}

#[gpui_kit::test]
fn a_child_of_a_settled_parent_is_no_reason_to_connect(cx: &mut TestAppContext) {
    let app = mount_with_instances(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            // `thread-settled-1` is settled in the kitchen sink; an unknown parent is not the user's.
            app.apply_work_demand_for_test(
                &[
                    remote_work("thread-settled-1", "env-dlf", "child-1"),
                    remote_work("thread-unknown", "env-other", "child-2"),
                ],
                cx,
            );
        });
    });
    cx.read(|cx| assert!(app.read(cx).work_demand_for_test().is_empty()));
}

#[gpui_kit::test]
fn a_subagent_on_a_switched_off_machine_says_so_and_changes_no_setting(cx: &mut TestAppContext) {
    let app = mount_with_instances(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_linked_environment_enabled("env-dlf", false, cx);
            app.open_remote_child("env-dlf", "thread-child", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.pending_child_for_test(), None);
        assert!(!app.linked_demand_for_test().contains("env-dlf"));
        assert!(app.linked_instance_settings_for_test().is_empty());
    });
    let error = chat_error(cx, &app).unwrap_or_default();
    assert!(error.contains("switched off"), "error: {error}");
}

#[gpui_kit::test]
fn the_thread_in_view_holds_its_machine_until_the_user_leaves_it(cx: &mut TestAppContext) {
    let app = mount_with_instances(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.select_thread("thread-mini", cx);
        });
    });
    cx.read(|cx| assert!(app.read(cx).linked_demand_for_test().contains("env-dlf")));
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    cx.read(|cx| assert!(!app.read(cx).linked_demand_for_test().contains("env-dlf")));
}

#[gpui_kit::test]
fn a_linked_machine_holding_an_unsettled_thread_of_the_users_stays_needed(cx: &mut TestAppContext) {
    let app = mount_with_instances(cx);
    let demand = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).work_demand_for_test());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            // Its saved copy holds an unsettled thread; nothing runs there.
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.apply_work_demand_for_test(&[], cx);
        });
    });
    // Not linked by the user: its threads are not the user's list, so no reason to connect.
    assert!(!demand(cx).contains("env-dlf"), "{:?}", demand(cx));

    // Linked in Settings: its threads list, and an unsettled one keeps it needed.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_instance("env-dlf", true, cx);
            app.apply_work_demand_for_test(&[], cx);
        });
    });
    assert!(demand(cx).contains("env-dlf"), "{:?}", demand(cx));
    assert!(!demand(cx).contains("env-other"), "{:?}", demand(cx));
}

/// A task's agent opens as a page of the Tasks panel: its machine is held for the page (never
/// linked in Settings), its threads list no rows, and closing the page lets it go.
#[gpui_kit::test]
fn a_task_agent_page_holds_its_machine_without_listing_it_and_lets_go_on_close(
    cx: &mut TestAppContext,
) {
    use crate::orbit_sync::agent_link_gateway::{AgentHub, AgentHubGuard, HubAnswer};

    let (window, app) = mount_app(cx);
    let hub = AgentHub::install(6684, "env-task", "thread-mini", HubAnswer::Live);
    let _hub_guard = AgentHubGuard("env-task".to_owned());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unlinked_instance("env-task")],
                None,
            ));
            // The task copy's threads, as its connection would list them.
            app.add_linked_shell_for_test(
                "env-task",
                "conn / task-6684",
                linked_mini_shell("/srv/workspace", "Orbit task 6684 thread 3608"),
                cx,
            );
        });
    });
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_task_agent("env-task", "thread-mini", Some(6684), window, cx)
        });
    })
    .unwrap();
    // Until Hub answers the page holds nothing.
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(!app.linked_demand_for_test().contains("env-task"));
        assert_eq!(
            app.task_agent_snapshot(cx).map(|page| page.phase),
            Some("resolving")
        );
    });
    wait_for_task_agent_phase(cx, &app, "live");
    hub.assert_passive();
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.task_agent_for_test(),
            Some(("env-task".to_owned(), "thread-mini".to_owned()))
        );
        assert!(app.linked_demand_for_test().contains("env-task"));
        assert!(app.linked_instance_settings_for_test().is_empty());
        // The main chat and the sidebar stay where they were; the task copy lists no rows.
        assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
        assert!(
            !app.listed_thread_ids_for_test()
                .iter()
                .any(|id| id == "thread-mini"),
            "a task copy's threads are no rows"
        );
    });
    cx.update(|cx| app.update(cx, |app, cx| app.close_task_agent(cx)));
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.task_agent_for_test(), None);
        assert!(!app.linked_demand_for_test().contains("env-task"));
    });
}

/// Runs the app until the agent page reaches `phase`: Hub's answer comes from the live runtime.
pub(super) fn wait_for_task_agent_phase(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
    phase: &str,
) {
    cx.executor().allow_parking();
    let mut last = None;
    for _ in 0..500 {
        cx.run_until_parked();
        last = cx.read(|cx| app.read(cx).task_agent_snapshot(cx).map(|page| page.phase));
        if last == Some(phase) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the agent page never reached {phase}: {last:?}");
}

// --- 2B-3: the Tasks panel's agent page on an empty device cache -----------------------------
//
// These run the real app on a fresh `threads.sqlite3` in an isolated config directory (never
// demo mode, which keeps no database), against loopback Conn Servers that speak the real
// WebSocket protocol, with Orbit held sessions read through a scripted Gateway. The page is
// opened and closed with the exact JSON the Tasks panel posts to `/conn/host-action`.

mod task_agent_empty_cache {
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
    use conn_desktop::orbit::{
        GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitServerTarget,
        OrbitTargetKind, OrbitTargetStatus,
    };
    use conn_panel_browser::web_host_bridge::{HostPanelAction, validate_host_action};
    use conn_state::TimelineEntry;
    use conn_ws::FromServer;
    use gpui_kit::{App, Entity, TestAppContext};
    use serde_json::{Value, json};

    use crate::app::ConnApp;
    use crate::app::late_connect_cache_tests::{
        GatedFakeServer, GatewayGuard, Seen, assistant_messages, flush_and_shutdown, orbit_fetch,
        orbit_node_target, shell_snapshot_json, single_message_snapshot_json, thread_shell_json,
    };
    use crate::orbit_sync::agent_link_gateway::{AgentHub, AgentHubGuard, HubAnswer};
    use crate::orbit_sync::held_session_gateway;
    use crate::ui_tests::mount_app_with_device_db;

    /// The thread id both machines use: the primary's decoy and the task copy's agent.
    const SHARED_ID: &str = "thread-2b3-shared";
    const DECOY_TEXT: &str = "PRIMARY-DECOY-ONLY";
    const AGENT_TEXT: &str = "TASK-AGENT-REQUESTED-REPLY";
    const AGENT_ITEM: &str = "item-2b3-agent";
    const DECOY_ITEM: &str = "item-2b3-decoy";

    /// A fresh config directory and the device database a launch with
    /// `CONN_GPUI_CONFIG_DIR=<it>` uses, checked to be a real, not-yet-created SQLite file.
    fn isolated_empty_cache() -> (tempfile::TempDir, std::path::PathBuf) {
        let config_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("config dir: {e}"));
        assert!(
            !crate::live::demo_mode_enabled(),
            "demo mode keeps no device database; these tests need the real one"
        );
        let db = ConnApp::device_db_in_config_dir_for_test(config_dir.path())
            .unwrap_or_else(|| panic!("a non-demo launch keeps a device database"));
        assert_eq!(db, config_dir.path().join("threads.sqlite3"));
        assert!(
            !db.exists(),
            "the device cache starts empty: {}",
            db.display()
        );
        (config_dir, db)
    }

    /// The task's copy: an Orbit Instance served by `url`, which the user never linked.
    fn task_instance(server_id: &str, url: &url::Url) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: server_id.to_owned(),
            label: server_id.to_owned(),
            url: url.to_string(),
            server_version: None,
            registered_by: None,
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Instance {
                instance_id: 425,
                instance_name: "task-425".to_owned(),
                project_id: Some(7),
                project_name: Some("orbit".to_owned()),
                project_slug: Some("orbit".to_owned()),
                node_name: Some("nick".to_owned()),
                instance_url: None,
                power_state: None,
            },
        }
    }

    /// A Conn Server whose shell lists `SHARED_ID` and whose thread stream answers with one
    /// assistant message `text` (item `item`). `gated` holds its thread replies until opened.
    fn server(project: &'static str, item: &'static str, text: &'static str) -> GatedFakeServer {
        GatedFakeServer::spawn(Some(SHARED_ID), move |request, _| {
            let chunk = |values: Vec<Value>| FromServer::Chunk {
                request_id: request.id.clone(),
                values,
            };
            match request.tag.as_str() {
                "orchestration.subscribeShell" => Some(chunk(vec![
                    shell_snapshot_json(
                        project,
                        vec![thread_shell_json(
                            project,
                            SHARED_ID,
                            "Same id, other machine",
                            "2026-12-18T10:00:00.000Z",
                        )],
                    ),
                    json!({ "kind": "synchronized" }),
                ])),
                "orchestration.subscribeThread" => Some(chunk(vec![
                    single_message_snapshot_json(SHARED_ID, 12, item, 1, text),
                    json!({ "kind": "synchronized" }),
                ])),
                _ => None,
            }
        })
    }

    /// A Gateway that refuses every held-session read of `environment` with `403
    /// node_access.required`, recording each request.
    struct DenyingGateway {
        environment: String,
        seen: Mutex<Vec<(GatewayMethod, String)>>,
    }

    impl GatewayTransport for DenyingGateway {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((request.method, request.path));
            let body = json!({
                "error": {
                    "code": "node_access.required",
                    "message": format!("This node may not read {}.", self.environment),
                }
            });
            Box::pin(async move {
                Ok(GatewayResponse {
                    status: 403,
                    body: body.to_string(),
                })
            })
        }
    }

    struct DenyingGuard(String);

    impl Drop for DenyingGuard {
        fn drop(&mut self) {
            held_session_gateway::clear(&self.0);
        }
    }

    /// Runs the app until `done`, draining each server's requests into its own list
    /// (`seen[i]` for `servers[i]`).
    fn pump(
        cx: &mut TestAppContext,
        app: &Entity<ConnApp>,
        what: &str,
        servers: &[&GatedFakeServer],
        seen: &mut [Vec<Seen>],
        mut done: impl FnMut(&ConnApp, &App, &[Vec<Seen>]) -> bool,
    ) {
        for _ in 0..1000 {
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            for (server, seen) in servers.iter().zip(seen.iter_mut()) {
                seen.extend(server.seen.try_iter());
            }
            if cx.read(|cx| done(app.read(cx), cx, seen)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting until {what}; requests seen: {seen:#?}");
    }

    /// Posts `body` as the Tasks panel does (`dispatchHostAction` → `POST /conn/host-action`):
    /// decoded and checked by the bridge, then handled by the right panel.
    fn post_host_action(cx: &mut TestAppContext, app: &Entity<ConnApp>, body: Value) {
        let action: HostPanelAction = serde_json::from_value(body)
            .unwrap_or_else(|e| panic!("the bridge decodes the panel's host action: {e}"));
        let capabilities = ["api.send", "conn.host.actions"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        validate_host_action(&capabilities, &action)
            .unwrap_or_else(|e| panic!("the bridge accepts the panel's host action: {e:?}"));
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.update(|cx| {
            right_panel.update(cx, |panel, cx| {
                panel.dispatch_host_action_for_test(&action, cx)
            });
        });
        cx.run_until_parked();
    }

    /// `App.tsx`'s `openAgent` payload for the task's agent row.
    fn open_task_agent_body(environment: &str) -> Value {
        json!({
            "action": "openTaskAgent",
            "environmentId": environment,
            "threadId": SHARED_ID,
            "taskId": 425,
            "agentLabel": "Fix task-agent routing",
            "agentRole": "coder",
        })
    }

    fn message_ids(thread: Option<&conn_state::ThreadState>) -> Vec<String> {
        thread
            .map(|thread| {
                thread
                    .entries
                    .iter()
                    .filter(|entry| {
                        matches!(
                            entry,
                            TimelineEntry::User { .. } | TimelineEntry::Assistant { .. }
                        )
                    })
                    .map(|entry| entry.id().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn assistant_texts(thread: Option<&conn_state::ThreadState>) -> Vec<String> {
        thread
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

    fn mutating(seen: &[Seen]) -> Vec<&Seen> {
        seen.iter()
            .filter(|item| item.tag == "orchestration.dispatchCommand")
            .collect()
    }

    fn mentions_shared_thread(seen: &[Seen]) -> Vec<&Seen> {
        seen.iter()
            .filter(|item| item.payload.to_string().contains(SHARED_ID))
            .collect()
    }

    /// Launches on the empty cache, connects the primary through Orbit and opens the primary's
    /// decoy `SHARED_ID` in the main chat with the Tasks panel beside it.
    fn launch_with_decoy_open(
        cx: &mut TestAppContext,
        db: &std::path::Path,
        primary_env: &str,
        primary: &GatedFakeServer,
        task_target: OrbitServerTarget,
        primary_seen: &mut Vec<Seen>,
    ) -> (gpui_kit::AnyWindowHandle, Entity<ConnApp>) {
        let (window, app) = mount_app_with_device_db(cx, None, Some(db.to_owned()));
        let primary_key = primary.url.to_string();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.apply_orbit_profile_fetch_for_test(
                    orbit_fetch(
                        vec![orbit_node_target(primary_env, &primary.url), task_target],
                        primary_env,
                    ),
                    cx,
                );
            });
        });
        pump(
            cx,
            &app,
            "the primary connects on the empty cache and lists the decoy",
            &[primary],
            std::slice::from_mut(primary_seen),
            |app, _, _| {
                app.has_engine_for_test(&primary_key)
                    && app
                        .listed_thread_ids_for_test()
                        .iter()
                        .any(|id| id == SHARED_ID)
            },
        );
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_thread(SHARED_ID, cx);
                app.select_right_panel_tab(conn_state::RightPanelTab::Tasks, cx);
            });
        });
        pump(
            cx,
            &app,
            "the main chat shows the primary's decoy",
            &[primary],
            std::slice::from_mut(primary_seen),
            |app, _, _| assistant_messages(app, SHARED_ID) == vec![DECOY_TEXT.to_owned()],
        );
        (window, app)
    }

    /// An agent thread on the task's copy, never cached on this device, whose id is also a
    /// thread of the primary environment: the page shows the copy's thread once its delayed
    /// stream answers, the decoy stays in the main chat and never reaches the page, the page has
    /// no composer, and closing it lets the copy go.
    #[gpui_kit::test]
    fn task_agent_empty_cache_decoy_isolated(cx: &mut TestAppContext) {
        const PRIMARY_ENV: &str = "env-2b3-decoy-primary";
        const TASK_ENV: &str = "env-2b3-decoy-task";
        cx.executor().allow_parking();
        let (_config_dir, db) = isolated_empty_cache();

        let primary = server("proj-2b3-primary", DECOY_ITEM, DECOY_TEXT);
        let task = server("proj-2b3-task", AGENT_ITEM, AGENT_TEXT);
        let _primary_gw = GatewayGuard::install(PRIMARY_ENV, &primary.url);
        let _task_gw = GatewayGuard::install(TASK_ENV, &task.url);
        let primary_key = primary.url.to_string();
        // `seen[0]`: the primary's requests, `seen[1]`: the task copy's.
        let mut seen = [Vec::new(), Vec::new()];
        let servers = [&primary, &task];

        let (window, app) = launch_with_decoy_open(
            cx,
            &db,
            PRIMARY_ENV,
            &primary,
            task_instance(TASK_ENV, &task.url),
            &mut seen[0],
        );

        let primary_before = seen[0].len();
        let decoy_ids = cx.read(|cx| message_ids(app.read(cx).thread(SHARED_ID)));
        assert!(!decoy_ids.is_empty(), "the decoy has messages to leak");

        let hub = AgentHub::install(425, TASK_ENV, SHARED_ID, HubAnswer::Live);
        let _hub_guard = AgentHubGuard(TASK_ENV.to_owned());

        // The copy's thread stream answers late.
        task.set_thread_gate(false);
        post_host_action(cx, &app, open_task_agent_body(TASK_ENV));
        pump(
            cx,
            &app,
            "Hub confirms the agent's conversation live",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| page.phase == "live")
            },
        );
        hub.assert_passive();
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(
                app.task_agent_for_test(),
                Some((TASK_ENV.to_owned(), SHARED_ID.to_owned()))
            );
            assert!(app.linked_demand_for_test().contains(TASK_ENV));
            assert!(app.linked_instance_settings_for_test().is_empty());
            let page = app
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the page is open"));
            assert!(page.read_only, "the page has no composer");
            assert!(
                page.message_ids.is_empty(),
                "the decoy's rows never reach the page: {page:?}"
            );
        });
        let paired =
            cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(TASK_ENV, cx)));
        assert!(
            paired,
            "the planner pairs the task's copy for the open page"
        );

        pump(
            cx,
            &app,
            "the copy connects and its server is asked for the agent thread (reply held)",
            &servers,
            &mut seen,
            |app, _, seen| {
                app.has_engine_for_test(TASK_ENV)
                    && app.thread_open_in_env_for_test(TASK_ENV, SHARED_ID)
                    && seen[1].iter().any(|item| {
                        item.tag == "orchestration.subscribeThread"
                            && item.payload["threadId"] == SHARED_ID
                    })
            },
        );
        // While the copy's reply is held, the page shows nothing: no decoy rows, no stale rows.
        cx.read(|cx| {
            let app = app.read(cx);
            let page = app
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the page is open"));
            assert!(
                page.message_ids.is_empty(),
                "nothing shows before the copy answers: {page:?}"
            );
            assert_eq!(task.thread_replies_sent(SHARED_ID), 0);
        });

        task.set_thread_gate(true);
        pump(
            cx,
            &app,
            "the page shows the copy's agent thread",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| !page.message_ids.is_empty())
            },
        );
        cx.read(|cx| {
            let app = app.read(cx);
            let page = app
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the page is open"));
            let agent = app.thread_in_for_test(TASK_ENV, SHARED_ID);
            assert_eq!(assistant_texts(agent), vec![AGENT_TEXT.to_owned()]);
            assert_eq!(page.environment, TASK_ENV);
            assert_eq!(page.thread, SHARED_ID);
            assert_eq!(page.shown_thread.as_deref(), Some(SHARED_ID));
            assert_eq!(
                page.message_ids,
                message_ids(agent),
                "the page draws the copy's rows"
            );
            assert!(
                page.message_ids.iter().all(|id| !decoy_ids.contains(id)),
                "no decoy row on the page: {page:?} vs {decoy_ids:?}"
            );
            assert!(page.read_only, "the page has no composer");
            assert!(page.shows_conversation);
            assert_eq!(page.error, None);
            assert_eq!(page.overlay_error, None);

            // The main chat and the sidebar stay on the primary's decoy.
            assert_eq!(app.selected_thread_for_test(), Some(SHARED_ID));
            assert_eq!(
                assistant_messages(app, SHARED_ID),
                vec![DECOY_TEXT.to_owned()],
                "the page never takes over the main chat"
            );
            assert_eq!(
                app.thread_environment_for_test(SHARED_ID).as_deref(),
                None,
                "the main chat's thread stays on the primary environment"
            );
            assert!(app.engine_stored_for_test(TASK_ENV, SHARED_ID));
            assert!(app.engine_stored_for_test(&primary_key, SHARED_ID));
        });
        // The page asked the primary for nothing, and asked the copy for nothing that writes.
        assert!(
            mentions_shared_thread(&seen[0][primary_before..]).is_empty(),
            "the primary is never asked for the page's thread: {:#?}",
            &seen[0][primary_before..]
        );
        assert!(mutating(&seen[1]).is_empty(), "{:#?}", seen[1]);
        assert!(
            crate::panels::external_opens::take().is_empty(),
            "nothing opens in the system browser"
        );
        // The Tasks panel's overlay draws the conversation, with no error.
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.read(|cx| {
            assert_eq!(
                right_panel.read(cx).task_agent_overlay_state(),
                Some((None, true))
            );
        });
        crate::ui_tests::render_twice(cx, window);
        assert!(
            crate::ui_tests::labelled(cx, window, "Agent conversation"),
            "the app window draws the agent's conversation"
        );

        // `closeTaskAgent`, as the panel posts it, closes the page and lets the copy go.
        post_host_action(cx, &app, json!({ "action": "closeTaskAgent" }));
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.task_agent_for_test(), None);
            assert!(!app.linked_demand_for_test().contains(TASK_ENV));
            assert!(!app.thread_open_in_env_for_test(TASK_ENV, SHARED_ID));
            assert_eq!(app.selected_thread_for_test(), Some(SHARED_ID));
            assert_eq!(
                assistant_messages(app, SHARED_ID),
                vec![DECOY_TEXT.to_owned()]
            );
        });
        assert!(
            db.exists(),
            "the run kept its threads in the isolated threads.sqlite3"
        );
        flush_and_shutdown(cx, &app, &[TASK_ENV]);
    }

    /// The Gateway refuses this device the task's copy: the page ends with that error, shows no
    /// row (not the primary's same-id thread either), has no composer, asks no other machine for
    /// the thread, sends nothing that writes and stops asking for the copy.
    #[gpui_kit::test]
    fn task_agent_empty_cache_denial_shows_error(cx: &mut TestAppContext) {
        const PRIMARY_ENV: &str = "env-2b3-denied-primary";
        const TASK_ENV: &str = "env-2b3-denied-task";
        cx.executor().allow_parking();
        let (_config_dir, db) = isolated_empty_cache();

        let primary = server("proj-2b3-primary", DECOY_ITEM, DECOY_TEXT);
        // The copy's server: the app must never reach it.
        let task = server("proj-2b3-task", AGENT_ITEM, AGENT_TEXT);
        let _primary_gw = GatewayGuard::install(PRIMARY_ENV, &primary.url);
        let denying = Arc::new(DenyingGateway {
            environment: TASK_ENV.to_owned(),
            seen: Mutex::new(Vec::new()),
        });
        held_session_gateway::install(TASK_ENV, Arc::clone(&denying) as Arc<dyn GatewayTransport>);
        let _denying_guard = DenyingGuard(TASK_ENV.to_owned());
        let mut seen = [Vec::new(), Vec::new()];
        let servers = [&primary, &task];

        let (window, app) = launch_with_decoy_open(
            cx,
            &db,
            PRIMARY_ENV,
            &primary,
            task_instance(TASK_ENV, &task.url),
            &mut seen[0],
        );
        let primary_before = seen[0].len();
        let hub = AgentHub::install(425, TASK_ENV, SHARED_ID, HubAnswer::Live);
        let _hub_guard = AgentHubGuard(TASK_ENV.to_owned());

        post_host_action(cx, &app, open_task_agent_body(TASK_ENV));
        pump(
            cx,
            &app,
            "Hub confirms the agent's conversation live",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| page.phase == "live")
            },
        );
        hub.assert_passive();
        let paired =
            cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(TASK_ENV, cx)));
        assert!(
            paired,
            "the planner pairs the task's copy for the open page"
        );
        pump(
            cx,
            &app,
            "the page ends with the refusal",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| page.error.is_some())
            },
        );
        // Settle any retry the refusal could have scheduled.
        pump(cx, &app, "the app settles", &servers, &mut seen, {
            let mut rounds = 0;
            move |_, _, _| {
                rounds += 1;
                rounds > 25
            }
        });

        let error = cx.read(|cx| {
            let app = app.read(cx);
            let page = app
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the page stays open with its error"));
            let error = page
                .error
                .clone()
                .unwrap_or_else(|| panic!("the page shows the refusal"));
            assert!(error.contains("node_access.required"), "{error}");
            assert_eq!(page.overlay_error.as_deref(), Some(error.as_str()));
            assert!(!page.shows_conversation, "no conversation under the error");
            assert!(page.message_ids.is_empty(), "no row leaks: {page:?}");
            assert_eq!(page.shown_thread, None);
            assert!(page.read_only, "no composer");

            // No fallback: the copy is not held, connected or asked again, and its thread is
            // read from nowhere else.
            assert!(!app.linked_demand_for_test().contains(TASK_ENV));
            assert!(
                !app.planned_pairings_for_test()
                    .iter()
                    .any(|id| id == TASK_ENV)
            );
            assert!(!app.linked_connected_for_test(TASK_ENV));
            assert!(!app.has_engine_for_test(TASK_ENV));
            assert!(app.thread_in_for_test(TASK_ENV, SHARED_ID).is_none());
            assert!(!app.thread_open_in_env_for_test(TASK_ENV, SHARED_ID));

            // The main chat keeps the primary's thread, untouched.
            assert_eq!(app.selected_thread_for_test(), Some(SHARED_ID));
            assert_eq!(
                assistant_messages(app, SHARED_ID),
                vec![DECOY_TEXT.to_owned()]
            );
            error
        });
        // Only the refused session read went to the Gateway: no wake, no other route.
        let gateway_seen = denying
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(!gateway_seen.is_empty(), "the session was read");
        assert!(
            gateway_seen
                .iter()
                .all(|(method, path)| *method == GatewayMethod::Get
                    && path == &format!("/environments/{TASK_ENV}/session")),
            "{gateway_seen:?}"
        );
        assert!(
            seen[1].is_empty(),
            "the copy's server is never reached: {:#?}",
            seen[1]
        );
        assert!(
            mentions_shared_thread(&seen[0][primary_before..]).is_empty(),
            "the primary is never asked for the page's thread: {:#?}",
            &seen[0][primary_before..]
        );
        assert!(
            mutating(&seen[0][primary_before..]).is_empty(),
            "{:#?}",
            seen[0]
        );
        assert!(crate::panels::external_opens::take().is_empty());

        // The overlay draws the error in place of the conversation.
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.read(|cx| {
            assert_eq!(
                right_panel.read(cx).task_agent_overlay_state(),
                Some((Some(error.clone()), false))
            );
        });
        crate::ui_tests::render_twice(cx, window);
        assert!(
            crate::ui_tests::labelled(cx, window, &error),
            "the app window draws the refusal"
        );
        assert!(
            !crate::ui_tests::labelled(cx, window, "Agent conversation"),
            "and no conversation under it"
        );
        flush_and_shutdown(cx, &app, &[]);
    }

    /// What one not-live answer must leave behind: the page shows history or an error, never a
    /// row of the thread, and nothing woke, held, paired or reached the task's machine.
    fn assert_page_closed_to_the_station(
        cx: &mut TestAppContext,
        app: &Entity<ConnApp>,
        environment: &str,
    ) {
        cx.read(|cx| {
            let app = app.read(cx);
            let page = app
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the page stays open"));
            assert!(page.message_ids.is_empty(), "no row: {page:?}");
            assert_eq!(page.shown_thread, None, "{page:?}");
            assert!(!page.shows_conversation, "{page:?}");
            assert!(page.read_only);
            assert_eq!(app.waking_instance_for_test(), None, "nothing is woken");
            assert!(!app.linked_demand_for_test().contains(environment));
            assert!(
                !app.planned_pairings_for_test()
                    .iter()
                    .any(|id| id == environment),
                "the task's machine is never paired"
            );
            assert!(!app.linked_connected_for_test(environment));
            assert!(!app.has_engine_for_test(environment));
            assert!(!app.thread_open_in_env_for_test(environment, SHARED_ID));
            assert!(app.linked_instance_settings_for_test().is_empty());
            // The main chat keeps the primary's thread.
            assert_eq!(app.selected_thread_for_test(), Some(SHARED_ID));
            assert_eq!(
                assistant_messages(app, SHARED_ID),
                vec![DECOY_TEXT.to_owned()]
            );
        });
    }

    const TASK_ENV_NOT_LIVE: &str = "env-4d2-not-live-task";

    /// Sleeping, removed, archived, stale, deleted, revoked and unanswered task-agent links,
    /// opened with the Tasks panel's exact payload while the fleet cache still reports the
    /// Instance awake: Hub decides, the page shows its history (with Hub's kept state) or fails
    /// closed with words, and nothing wakes the Instance or reaches its Station.
    #[gpui_kit::test]
    fn task_agent_not_live_links_never_wake_or_reach_the_station(cx: &mut TestAppContext) {
        const PRIMARY_ENV: &str = "env-4d2-not-live-primary";
        cx.executor().allow_parking();
        let (_config_dir, db) = isolated_empty_cache();

        let primary = server("proj-4d2-primary", DECOY_ITEM, DECOY_TEXT);
        // The task's Station: the app must never reach it, though a held session would.
        let task = server("proj-4d2-task", AGENT_ITEM, AGENT_TEXT);
        let _primary_gw = GatewayGuard::install(PRIMARY_ENV, &primary.url);
        let _task_gw = GatewayGuard::install(TASK_ENV_NOT_LIVE, &task.url);
        let _hub_guard = AgentHubGuard(TASK_ENV_NOT_LIVE.to_owned());
        let mut seen = [Vec::new(), Vec::new()];
        let servers = [&primary, &task];

        let (window, app) = launch_with_decoy_open(
            cx,
            &db,
            PRIMARY_ENV,
            &primary,
            task_instance(TASK_ENV_NOT_LIVE, &task.url),
            &mut seen[0],
        );
        let primary_before = seen[0].len();
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());

        // (Hub's answer, the thread Hub's agent ran, phase, kept state, words of the error)
        let cases: [(HubAnswer, &str, &str, Option<&str>, Option<&str>); 8] = [
            (
                HubAnswer::Asleep { status: "complete" },
                SHARED_ID,
                "history",
                Some("available"),
                None,
            ),
            (
                HubAnswer::Asleep {
                    status: "incomplete",
                },
                SHARED_ID,
                "history",
                Some("incomplete"),
                None,
            ),
            (
                HubAnswer::Gone {
                    status: "unavailable",
                },
                SHARED_ID,
                "history",
                Some("unavailable"),
                None,
            ),
            (
                HubAnswer::Archived,
                SHARED_ID,
                "history",
                Some("archived"),
                None,
            ),
            // Stale: Hub's agent runs another thread now, so this link is history.
            (
                HubAnswer::Live,
                "thread-4d2-newer-round",
                "history",
                Some("unavailable"),
                None,
            ),
            (
                HubAnswer::Deleted,
                SHARED_ID,
                "ended",
                None,
                Some("no longer in Orbit"),
            ),
            (
                HubAnswer::Refused,
                SHARED_ID,
                "ended",
                None,
                Some("no longer have access"),
            ),
            (
                HubAnswer::Unreachable,
                SHARED_ID,
                "ended",
                None,
                Some("Couldn’t reach Orbit"),
            ),
        ];
        for (answer, hub_thread, phase, state, error) in cases {
            let label = format!("{answer:?}");
            let hub = AgentHub::install(425, TASK_ENV_NOT_LIVE, hub_thread, answer);
            post_host_action(cx, &app, open_task_agent_body(TASK_ENV_NOT_LIVE));
            pump(
                cx,
                &app,
                &format!("Hub answers {label}"),
                &servers,
                &mut seen,
                |app, cx, _| {
                    app.task_agent_snapshot(cx)
                        .is_some_and(|page| page.phase == phase)
                },
            );
            // Settle anything the answer could have scheduled.
            pump(cx, &app, "the app settles", &servers, &mut seen, {
                let mut rounds = 0;
                move |_, _, _| {
                    rounds += 1;
                    rounds > 25
                }
            });
            hub.assert_passive();
            assert_page_closed_to_the_station(cx, &app, TASK_ENV_NOT_LIVE);
            let page = cx
                .read(|cx| app.read(cx).task_agent_snapshot(cx))
                .unwrap_or_else(|| panic!("the page is open"));
            assert_eq!(page.task_id, Some(425), "{label}");
            assert_eq!(page.phase, phase, "{label}");
            assert_eq!(page.history_state, state, "{label}");
            match error {
                Some(words) => {
                    let shown = page.error.clone().unwrap_or_default();
                    assert!(shown.contains(words), "{label}: {shown}");
                    assert_eq!(page.overlay_error.as_deref(), Some(shown.as_str()));
                    assert!(!shown.contains("This Node has no access edge"), "{shown}");
                }
                None => {
                    assert_eq!(page.error, None, "{label}");
                    assert_eq!(page.overlay_error, None, "{label}");
                    let notice = cx
                        .read(|cx| right_panel.read(cx).task_agent_overlay_history().cloned())
                        .unwrap_or_else(|| panic!("{label}: the overlay shows the history"));
                    assert_eq!(notice.task_id, 425);
                }
            }
            if phase == "history" {
                crate::ui_tests::render_twice(cx, window);
                assert!(
                    crate::ui_tests::labelled(cx, window, "Open task history"),
                    "{label}: the page offers the task's history"
                );
                assert!(!crate::ui_tests::labelled(cx, window, "Agent conversation"));
            }
            post_host_action(cx, &app, json!({ "action": "closeTaskAgent" }));
        }

        assert!(
            seen[1].is_empty(),
            "the task's Station is never reached: {:#?}",
            seen[1]
        );
        assert!(
            mentions_shared_thread(&seen[0][primary_before..]).is_empty(),
            "the primary is never asked for the page's thread: {:#?}",
            &seen[0][primary_before..]
        );
        assert!(mutating(&seen[0][primary_before..]).is_empty());
        assert!(crate::panels::external_opens::take().is_empty());
        flush_and_shutdown(cx, &app, &[]);
    }

    /// An `openTaskAgent` without `taskId`: the task comes only from Hub's fleet and task
    /// records (never the thread id). A sleeping one shows that task's history; one Hub ties to
    /// no task opens only if its machine is up, and an asleep one fails closed. Nothing wakes.
    #[gpui_kit::test]
    fn task_agent_bare_open_takes_its_task_from_hub_and_never_wakes(cx: &mut TestAppContext) {
        const PRIMARY_ENV: &str = "env-4d2-bare-primary";
        // Its own task environment: the scripted Hub and Gateway are keyed by environment, and
        // the not-live test runs in parallel on `TASK_ENV_NOT_LIVE`.
        const TASK_ENV: &str = "env-4d2-bare-task";
        cx.executor().allow_parking();
        let (_config_dir, db) = isolated_empty_cache();
        let primary = server("proj-4d2-primary", DECOY_ITEM, DECOY_TEXT);
        let task = server("proj-4d2-task", AGENT_ITEM, AGENT_TEXT);
        let _primary_gw = GatewayGuard::install(PRIMARY_ENV, &primary.url);
        let _task_gw = GatewayGuard::install(TASK_ENV, &task.url);
        let _hub_guard = AgentHubGuard(TASK_ENV.to_owned());
        let mut seen = [Vec::new(), Vec::new()];
        let servers = [&primary, &task];
        let mut asleep = task_instance(TASK_ENV, &task.url);
        if let OrbitTargetKind::Instance { power_state, .. } = &mut asleep.kind {
            *power_state = Some(conn_desktop::orbit::tasks::PowerState::Stopped);
        }
        let (_window, app) =
            launch_with_decoy_open(cx, &db, PRIMARY_ENV, &primary, asleep, &mut seen[0]);
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        let bare = || {
            json!({
                "action": "openTaskAgent",
                "environmentId": TASK_ENV,
                "threadId": SHARED_ID,
                "agentLabel": "Fix task-agent routing",
            })
        };

        let hub = AgentHub::install(
            425,
            TASK_ENV,
            SHARED_ID,
            HubAnswer::Asleep { status: "complete" },
        );
        post_host_action(cx, &app, bare());
        pump(
            cx,
            &app,
            "Hub names the task",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| page.phase == "history")
            },
        );
        hub.assert_passive();
        let paths: Vec<String> = hub.seen().into_iter().map(|(_, path)| path).collect();
        assert!(paths.iter().any(|p| p == "/instances"), "{paths:?}");
        assert!(paths.iter().any(|p| p == "/tasks"), "{paths:?}");
        assert_page_closed_to_the_station(cx, &app, TASK_ENV);
        let page = cx
            .read(|cx| app.read(cx).task_agent_snapshot(cx))
            .unwrap_or_else(|| panic!());
        assert_eq!(page.task_id, None, "the open named no task");
        assert_eq!(
            cx.read(|cx| right_panel
                .read(cx)
                .task_agent_overlay_history()
                .map(|h| h.task_id)),
            Some(425),
            "Hub's records name the task"
        );
        post_host_action(cx, &app, json!({ "action": "closeTaskAgent" }));

        // Hub ties the machine to no task, and the fleet reports it asleep: no wake.
        let hub = AgentHub::install(425, TASK_ENV, SHARED_ID, HubAnswer::NoTask);
        post_host_action(cx, &app, bare());
        pump(
            cx,
            &app,
            "the bare open fails closed",
            &servers,
            &mut seen,
            |app, cx, _| {
                app.task_agent_snapshot(cx)
                    .is_some_and(|page| page.phase == "ended")
            },
        );
        hub.assert_passive();
        let paths: Vec<String> = hub.seen().into_iter().map(|(_, path)| path).collect();
        assert!(
            !paths.iter().any(|p| p.starts_with("/tasks/")),
            "a thread id alone never names a task: {paths:?}"
        );
        assert_page_closed_to_the_station(cx, &app, TASK_ENV);
        let error = cx
            .read(|cx| app.read(cx).task_agent_snapshot(cx))
            .and_then(|page| page.error)
            .unwrap_or_default();
        assert!(error.contains("is asleep"), "{error}");
        post_host_action(cx, &app, json!({ "action": "closeTaskAgent" }));
        assert!(seen[1].is_empty(), "{:#?}", seen[1]);
        flush_and_shutdown(cx, &app, &[]);
    }
}

pub(crate) fn pull_request_addon(root: &std::path::Path) -> crate::panels::addons::PanelAddon {
    std::fs::create_dir_all(root.join("dist")).expect("dist dir");
    std::fs::write(root.join("dist/index.html"), "<!doctype html>").expect("entry");
    crate::panels::addons::PanelAddon {
        manifest: crate::panels::addons::PanelAddonManifest {
            id: crate::panels::addons::PULL_REQUEST_ADDON_ID.to_owned(),
            name: "Pull requests".to_owned(),
            icon: Some("pull-request".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            profile_origins: None,
            settings: None,
            order: None,
            capabilities: vec!["api.send".to_owned(), "conn.host.actions".to_owned()],
            webmcp: true,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(root).expect("canonical pr root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: true,
        placeholder: None,
    }
}

/// The Tasks panel's `openPullRequest` for a task's PR: the bridge decodes the panel's exact
/// payload, the Pull requests tab opens on that host, repository and number, its queued command
/// is consumed once the panel mounts, and nothing falls back to the system browser.
#[gpui_kit::test]
fn pull_request_tab_routing_from_the_tasks_panel_payload(cx: &mut TestAppContext) {
    use conn_panel_browser::web_host_bridge::{HostPanelAction, validate_host_action};

    let (window, app) = mount_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_panel_addons_for_test(vec![pull_request_addon(pr_dir.path())], cx);
            app.select_thread("thread-selected", cx);
        });
    });
    let _ = crate::panels::external_opens::take();

    // `App.tsx` `openPullRequest` for https://github.com/hardimpactdev/orbit/pull/536.
    let body = json!({
        "action": "openPullRequest",
        "projectId": null,
        "host": "github.com",
        "repository": "hardimpactdev/orbit",
        "number": 536,
        "url": "https://github.com/hardimpactdev/orbit/pull/536",
    });
    let action: HostPanelAction = serde_json::from_value(body).expect("the bridge decodes it");
    let capabilities = ["api.send".to_owned()].into_iter().collect();
    validate_host_action(&capabilities, &action).expect("the bridge accepts it");
    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            assert!(
                !panel.addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
                "the Pull requests panel starts cold"
            );
            panel.dispatch_host_action_for_test(&action, cx);
            // Cold: the exact pull request waits for the panel.
            let (tool, args) = panel
                .pending_pr_command_args_for_test()
                .expect("a cold Pull requests tab queues the command");
            assert_eq!(tool, "open_pull_request");
            assert_eq!(args["host"], "github.com");
            assert_eq!(args["repository"], "hardimpactdev/orbit");
            assert_eq!(args["number"], 536);
            assert_eq!(
                args["url"],
                "https://github.com/hardimpactdev/orbit/pull/536"
            );
            assert_eq!(panel.tab(), conn_state::RightPanelTab::PullRequests);
        });
    });
    assert!(
        crate::panels::external_opens::take().is_empty(),
        "a pull request never falls back to the system browser"
    );

    // The app shows the tab, which mounts the panel and consumes the queued command.
    crate::ui_tests::render_twice(cx, window);
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequests
        );
        let panel = right_panel.read(cx);
        assert!(panel.addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID));
        assert_eq!(
            panel.pending_pr_command_args_for_test(),
            None,
            "consumed on mount"
        );
        assert_eq!(panel.tab(), conn_state::RightPanelTab::PullRequests);
    });
    assert!(crate::panels::external_opens::take().is_empty());

    // A malformed target is refused at the bridge, before any tab or browser.
    let bad: HostPanelAction = serde_json::from_value(json!({
        "action": "openPullRequest",
        "host": "github.com",
        "repository": "hardimpactdev/orbit",
        "number": 0,
        "url": "https://github.com/hardimpactdev/orbit/pull/0",
    }))
    .expect("decodes");
    assert_eq!(
        validate_host_action(&capabilities, &bad),
        Err((400, "Invalid pull request target"))
    );
}

/// The Hub files threads per environment: the same thread id on two environments resolves by
/// the environment its row came from, and a replaced primary shell (a reconnect) keeps the last
/// snapshot.
#[gpui_kit::test]
fn orbit_filing_hub_resolves_each_environments_threads_and_survives_a_reconnect(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                linked_mini_shell("/work/mini", "Mini diagnostics"),
                cx,
            );
        });
    });
    let primary = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    let filing = |env: &str, thread: &str, project: i64| json!({"environment_id": env, "thread_id": thread, "project_id": project, "updated_at": "x"});
    hub.push_json(&json!({"data": {
        "environments": [primary, "mini"],
        "projects": [
            {"id": 85, "slug": "mini", "name": "Mac mini", "icon": null, "icon_revision": 0},
            {"id": 86, "slug": "nick", "name": "Nick", "icon": null, "icon_revision": 0},
        ],
        "filings": [
            filing("mini", "thread-mini", 85),
            // The same thread id on the primary environment, filed elsewhere.
            filing(&primary, "thread-mini", 86),
            filing(&primary, "thread-failed", 86),
        ],
        "limits": {"projects": 500, "filings": 5000},
    }}));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.install_project_sync_for_test(hub);
            app.run_project_sync_for_test(cx);
        });
    });
    let key = |cx: &mut TestAppContext, id: &str| {
        cx.read(|cx| {
            let shell = app.read(cx).shell();
            shell
                .project_key(shell.find_thread(id).expect("thread"))
                .into_owned()
        })
    };
    assert_eq!(key(cx, "thread-mini"), "orbit-project:85");
    assert_eq!(key(cx, "thread-failed"), "orbit-project:86");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_workspace(Some(conn_state::orbit_filing_key(85)), cx);
        });
    });
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(has_label(w, cx, "Mini diagnostics"));
        assert!(!has_label(w, cx, "Failed thread card"));
    })
    .unwrap();

    // The primary shell is replaced, as a reconnect to its server does: filings stay.
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    assert_eq!(key(cx, "thread-failed"), "orbit-project:86");
}
