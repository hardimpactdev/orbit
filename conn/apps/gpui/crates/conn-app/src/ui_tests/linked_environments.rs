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

/// A subagent receipt is a passive open: an Instance Orbit lists asleep is not woken for it,
/// its saved copy does not open, and the user is told why.
#[gpui_kit::test]
fn a_subagent_on_an_asleep_instance_is_refused_without_waking_it(cx: &mut TestAppContext) {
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
            app.add_linked_shell_for_test(
                "env-dlf",
                "dlf-leden",
                linked_mini_shell("/srv/workspace", "Profile width"),
                cx,
            );
            app.open_remote_child("env-dlf", "thread-mini", cx);
            app.open_remote_child("env-dlf", "thread-child", cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.waking_instance_for_test(), None, "no Instance is woken");
        assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
        assert_eq!(app.pending_child_for_test(), None);
        assert!(!app.linked_demand_for_test().contains("env-dlf"));
        assert!(
            !app.planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-dlf")
        );
    });
    let error = chat_error(cx, &app).unwrap_or_default();
    assert!(error.contains("asleep"), "error: {error}");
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
    let (window, app) = mount_app(cx);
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
            app.open_task_agent("env-task", "thread-mini", None, window, cx)
        });
    })
    .unwrap();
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

#[gpui_kit::test]
fn device_panel_demands_awake_macos_instances_while_open_and_releases_on_close(
    cx: &mut TestAppContext,
) {
    use conn_desktop::orbit::tasks::PowerState;
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    use conn_panel_device::ScreenCandidateKind;
    use conn_state::RightPanelTab;

    let node = |id: &str, name: &str| OrbitServerTarget {
        server_id: id.to_owned(),
        label: name.to_owned(),
        url: format!("http://10.44.0.18:3773/{name}"),
        server_version: None,
        registered_by: Some(name.to_owned()),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: name.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    };
    let inst = |id: &str, instance_id: i64, node_name: &str, power: PowerState| OrbitServerTarget {
        server_id: id.to_owned(),
        label: format!("task-{instance_id}"),
        url: format!("http://10.44.0.18:38{instance_id}"),
        server_version: None,
        registered_by: Some(node_name.to_owned()),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Instance {
            instance_id,
            instance_name: format!("task-{instance_id}"),
            project_id: Some(1),
            project_name: Some("orbit".to_owned()),
            project_slug: Some("orbit".to_owned()),
            node_name: Some(node_name.to_owned()),
            instance_url: None,
            power_state: Some(power),
        },
    };

    let mut fleet = OrbitFleet::from_targets(
        vec![
            node("env-studio", "studio"),
            node("env-beast", "beast"),
            inst("env-mac-awake", 538, "studio", PowerState::Running),
            inst("env-mac-asleep", 539, "studio", PowerState::Stopped),
            inst("env-linux-awake", 540, "beast", PowerState::Running),
            inst("env-ungranted-mac", 541, "other-mac", PowerState::Running),
        ],
        None,
    );
    fleet.registry_nodes = serde_json::from_value(serde_json::json!([
        {"name": "studio", "host": "10.44.0.18", "wireguard_ip": "10.44.0.18", "online": true, "platform": "macos"},
        {"name": "beast", "host": "10.44.0.7", "wireguard_ip": "10.44.0.7", "online": true, "platform": "linux"},
        {"name": "other-mac", "host": "10.44.0.19", "wireguard_ip": "10.44.0.19", "online": true, "platform": "macos"}
    ]))
    .expect("registry nodes");

    let (_, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(fleet);
        });
    });

    // Closed: no Instance is demanded or planned.
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(!app.linked_demand_for_test().contains("env-mac-awake"));
        assert!(
            !app.planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-mac-awake")
        );
    });

    // Open Devices panel: awake Instance on granted macOS node enters demand and the linked plan.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        let demand = app.linked_demand_for_test();
        let planned = app.planned_pairings_for_test();
        assert!(demand.contains("env-mac-awake"), "demand: {demand:?}");
        assert!(
            planned.iter().any(|id| id == "env-mac-awake"),
            "awake macOS instance in plan: {planned:?}"
        );
        for excluded in ["env-mac-asleep", "env-linux-awake", "env-ungranted-mac"] {
            assert!(
                !demand.contains(excluded),
                "{excluded} must not be demanded: {demand:?}"
            );
            assert!(
                !planned.iter().any(|id| id == excluded),
                "{excluded} must not be in plan: {planned:?}"
            );
        }
        assert!(
            app.linked_instance_settings_for_test().is_empty(),
            "discovery never flips Settings opt-in"
        );
        let candidates = app.screen_candidates_for_test();
        let mac_vm = candidates
            .iter()
            .find(|c| c.key == "env-mac-awake")
            .expect("demanded macOS instance appears as connecting candidate");
        assert!(mac_vm.connection.is_none(), "not connected yet");
        assert_eq!(mac_vm.kind, ScreenCandidateKind::Instance);
        assert!(
            !candidates.iter().any(|c| c.key == "env-mac-asleep"),
            "asleep instance never becomes a candidate"
        );
    });

    // Closing the right panel drops discovery demand and removes the Instance from the plan.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(!app.linked_demand_for_test().contains("env-mac-awake"));
        assert!(
            !app.planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-mac-awake")
        );
        assert!(
            !app.screen_candidates_for_test()
                .iter()
                .any(|c| c.key == "env-mac-awake")
        );
    });

    // Reopening the Devices tab restores demand; switching to Files releases it again.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        });
    });
    cx.read(|cx| {
        assert!(
            app.read(cx)
                .planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-mac-awake")
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Files, cx);
        });
    });
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(!app.linked_demand_for_test().contains("env-mac-awake"));
        assert!(
            !app.planned_pairings_for_test()
                .iter()
                .any(|id| id == "env-mac-awake")
        );
    });
}

#[gpui_kit::test]
fn device_discovery_pending_reasons_and_recovery_to_connected_probe(cx: &mut TestAppContext) {
    use conn_client::{ConnectionStatus, Credential, ServerConfig};
    use conn_desktop::orbit::tasks::PowerState;
    use conn_desktop::orbit::{OrbitFleet, OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    use conn_state::RightPanelTab;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    cx.executor().allow_parking();
    let mut fleet = OrbitFleet::from_targets(
        vec![
            OrbitServerTarget {
                server_id: "env-studio".to_owned(),
                label: "studio".to_owned(),
                url: "http://10.44.0.18:3773".to_owned(),
                server_version: None,
                registered_by: Some("studio".to_owned()),
                status: OrbitTargetStatus::Registered,
                cleanup_pending: false,
                kind: OrbitTargetKind::Node {
                    node_name: "studio".to_owned(),
                    roles: Vec::new(),
                    is_primary_agent: false,
                },
            },
            OrbitServerTarget {
                server_id: "env-mac-581".to_owned(),
                label: "task-581".to_owned(),
                url: "http://10.44.0.18:3800".to_owned(),
                server_version: None,
                registered_by: Some("studio".to_owned()),
                status: OrbitTargetStatus::Registered,
                cleanup_pending: false,
                kind: OrbitTargetKind::Instance {
                    instance_id: 581,
                    instance_name: "task-581".to_owned(),
                    project_id: Some(1),
                    project_name: Some("orbit".to_owned()),
                    project_slug: Some("orbit".to_owned()),
                    node_name: Some("studio".to_owned()),
                    instance_url: None,
                    power_state: Some(PowerState::Running),
                },
            },
        ],
        None,
    );
    fleet.registry_nodes = serde_json::from_value(serde_json::json!([
        {"name": "studio", "host": "10.44.0.18", "wireguard_ip": "10.44.0.18", "online": true, "platform": "macos"}
    ]))
    .expect("registry nodes");

    let (_, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(fleet);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        });
    });

    let pending_reason = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            app.read(cx)
                .screen_candidates_for_test()
                .into_iter()
                .find(|c| c.key == "env-mac-581")
                .map(|c| (c.connection.is_some(), c.pending))
        })
    };

    // Initial discovery row: Connecting… (no connection, no pending error).
    assert_eq!(pending_reason(cx), Some((false, None)));

    // 1. Pairing failure surfaces its error immediately.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.pairing_failed_for_test("env-mac-581", "Orbit refused session", cx);
        });
    });
    assert_eq!(
        pending_reason(cx),
        Some((false, Some("Orbit refused session".to_owned())))
    );

    // 2. Repeated reconnect (attempts 1..2 stay Connecting, attempt >= 3 reports "Can't connect").
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            // Clear the earlier pairing failure by simulating a Connected then Reconnecting edge.
            app.set_linked_status_for_test("env-mac-581", ConnectionStatus::Connected, cx);
            app.set_linked_status_for_test(
                "env-mac-581",
                ConnectionStatus::Reconnecting { attempt: 2 },
                cx,
            );
        });
    });
    assert_eq!(
        pending_reason(cx),
        Some((false, None)),
        "attempt 2 stays Connecting…"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_status_for_test(
                "env-mac-581",
                ConnectionStatus::Reconnecting { attempt: 3 },
                cx,
            );
        });
    });
    assert_eq!(
        pending_reason(cx),
        Some((false, Some("Can't connect".to_owned())))
    );

    // 3. A held connection whose QUIC pin fails surfaces "Certificate mismatch".
    let trust_reject_url = crate::live::RT.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = serde_json::json!({
            "environmentId": "env-mac-581",
            "binaryProtocolVersion": 3,
            "quic": {
                "port": addr.port(),
                "certSha256": "invalid-pin-must-reject",
                "alpn": "conn-v3"
            }
        })
        .to_string();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        url::Url::parse(&format!("http://{addr}")).expect("url")
    });

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test(
                "env-mac-581",
                ServerConfig {
                    http_base_url: trust_reject_url,
                    credential: Credential::Bearer("tok".to_owned()),
                },
                cx,
            );
        });
    });

    let quic_disabled = std::env::var("CONN_QUIC").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    });
    if !quic_disabled {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if pending_reason(cx) == Some((false, Some("Certificate mismatch".to_owned()))) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "held connection with QUIC trust_rejected must surface Certificate mismatch, got {:?}",
                pending_reason(cx)
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    // 4. A later Connected edge moves the candidate to a live connection with pending: None.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_status_for_test("env-mac-581", ConnectionStatus::Connected, cx);
        });
    });
    assert_eq!(
        pending_reason(cx),
        Some((true, None)),
        "Connected moves candidate onto its live connection for normal probing"
    );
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
    fn open_task_agent_body(environment: &str, task_id: i64) -> Value {
        json!({
            "action": "openTaskAgent",
            "environmentId": environment,
            "threadId": SHARED_ID,
            "taskId": task_id,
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
                app.select_right_panel_tab(
                    conn_state::RightPanelTab::Addon(
                        crate::panels::addons::MISSION_CONTROL_ADDON_ID.to_owned(),
                    ),
                    cx,
                );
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

        // Hub confirms the agent live on the task's copy.
        const TASK_ID: i64 = 9425;
        let hub = super::agent_link_hub::ScriptedHub::live(TASK_ID, TASK_ENV, SHARED_ID);
        let _hub = super::agent_link_hub::Installed::new(TASK_ID, &hub);
        // The copy's thread stream answers late.
        task.set_thread_gate(false);
        post_host_action(cx, &app, open_task_agent_body(TASK_ENV, TASK_ID));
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
        // The conversation draws inline over Mission Control's place, with no error.
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.read(|cx| {
            assert_eq!(
                right_panel.read(cx).task_agent_presentation().map(|shown| (
                    shown.refusal().map(str::to_owned),
                    shown.shows_conversation()
                )),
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

        // Hub confirms the agent live; the machine's own session is then refused.
        const TASK_ID: i64 = 9426;
        let hub = super::agent_link_hub::ScriptedHub::live(TASK_ID, TASK_ENV, SHARED_ID);
        let _hub = super::agent_link_hub::Installed::new(TASK_ID, &hub);
        post_host_action(cx, &app, open_task_agent_body(TASK_ENV, TASK_ID));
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

        // Work draws the refusal in place of the conversation.
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.read(|cx| {
            assert_eq!(
                right_panel.read(cx).task_agent_presentation().map(|shown| (
                    shown.refusal().map(str::to_owned),
                    shown.shows_conversation()
                )),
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
            orbit_route: None,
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

// --- 4D-2: Hub-first task-agent links ----------------------------------------------------------
//
// An agent row that names its task asks Hub (`conn_orbit::agent_links`) before the page reads a
// cached thread, wakes an Instance or contacts a Station. The Gateway is scripted per task; the
// resolver runs inside the GPUI task in test builds, so no `conn-client` Tokio thread is involved.

/// A scripted Orbit Gateway for one task's link reads, recording every request.
pub(super) mod agent_link_hub {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
    use conn_desktop::orbit::{GatewayError, GatewayRequest, GatewayResponse, GatewayTransport};
    use serde_json::{Value, json};

    use crate::orbit_sync::agent_link_gateway;

    /// The agent the scripted task records.
    pub(crate) const AGENT_ID: i64 = 5;

    #[derive(Default)]
    pub(crate) struct ScriptedHub {
        routes: Mutex<HashMap<String, (u16, Value)>>,
        /// Every read fails as if the Gateway did not answer.
        down: bool,
        /// Every read waits forever; [`Self::dropped`] counts the reads dropped unanswered.
        hang: bool,
        dropped: Arc<AtomicUsize>,
        seen: Mutex<Vec<(GatewayMethod, String)>>,
    }

    impl ScriptedHub {
        fn route(self, path: impl Into<String>, status: u16, body: Value) -> Self {
            self.routes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(path.into(), (status, body));
            self
        }

        /// Task `task_id` whose Hub block says `power`/`setup`/`station`, bound to Instance 81 on
        /// `environment`, with agent [`AGENT_ID`] on `thread` and one kept attempt of it.
        pub(crate) fn task(
            task_id: i64,
            environment: &str,
            thread: &str,
            (power, setup, station): (&str, &str, &str),
            instance: Option<(&str, &str)>,
            history: (&str, bool),
        ) -> Self {
            let conn = json!({
                "environment_id": environment,
                "thread_id": thread,
                "link": format!("orbit://thread/{environment}/{thread}"),
            });
            let inventory = match instance {
                Some((status, power)) => json!({ "data": [{
                    "id": 81, "project_id": 7, "name": format!("task-{task_id}"),
                    "status": status, "power": power, "node": "beast",
                    "conn": { "environment_id": environment }
                }], "meta": {} }),
                None => json!({ "data": [], "meta": {} }),
            };
            let (status, archived) = history;
            Self::default()
                .route(
                    format!("/tasks/{task_id}"),
                    200,
                    json!({ "data": {
                        "id": task_id,
                        "project": { "id": 7, "slug": "shop", "name": "shop" },
                        "instance_id": instance.map(|_| 81),
                        "title": "Fix task-agent routing",
                        "brief": "",
                        "status": if instance.is_some() { "running" } else { "completed" },
                        "subtasks": [],
                        "hub": {
                            "power": power, "setup": setup, "station": station,
                            "available_actions": []
                        }
                    }}),
                )
                .route("/instances", 200, inventory)
                .route(
                    format!("/tasks/{task_id}/agents"),
                    200,
                    json!({ "data": [{
                        "id": AGENT_ID, "role": "implementer", "conn": conn,
                        "conversations": [{ "conn": conn }]
                    }]}),
                )
                .route(
                    format!("/tasks/{task_id}/history"),
                    200,
                    json!({
                        "data": {
                            "task_id": task_id,
                            "archived_at": if archived { json!("2026-12-18T10:00:00Z") } else { Value::Null },
                            "attempts": [{
                                "id": 12, "agent_id": AGENT_ID, "role": "implementer",
                                "subtask_id": null, "conn": conn,
                                "history": {
                                    "status": status,
                                    "reason": if status == "incomplete" { json!("timeout") } else { Value::Null }
                                },
                                "children": []
                            }]
                        },
                        "meta": { "next_cursor": null }
                    }),
                )
        }

        /// Hub confirms the agent's conversation live: awake, ready, usable, on `environment`.
        pub(crate) fn live(task_id: i64, environment: &str, thread: &str) -> Arc<Self> {
            Arc::new(Self::task(
                task_id,
                environment,
                thread,
                ("awake", "ready", "usable"),
                Some(("active", "awake")),
                ("complete", false),
            ))
        }

        /// [`Self::live`], with Hub reporting the agent in `state` (`asking_for_input`, …).
        pub(crate) fn live_in(
            task_id: i64,
            environment: &str,
            thread: &str,
            state: &str,
        ) -> Arc<Self> {
            let conn = json!({
                "environment_id": environment,
                "thread_id": thread,
                "link": format!("orbit://thread/{environment}/{thread}"),
            });
            Arc::new(
                Self::task(
                    task_id,
                    environment,
                    thread,
                    ("awake", "ready", "usable"),
                    Some(("active", "awake")),
                    ("complete", false),
                )
                .route(
                    format!("/tasks/{task_id}/agents"),
                    200,
                    json!({ "data": [{
                        "id": AGENT_ID, "role": "implementer", "state": state, "conn": conn,
                        "conversations": [{ "conn": conn }]
                    }]}),
                ),
            )
        }

        /// The task's Instance is asleep; Hub kept an incomplete capture.
        pub(crate) fn asleep(task_id: i64, environment: &str, thread: &str) -> Arc<Self> {
            Arc::new(Self::task(
                task_id,
                environment,
                thread,
                ("asleep", "ready", "unavailable"),
                Some(("active", "asleep")),
                ("incomplete", false),
            ))
        }

        /// The task is done and its Instance deleted; `task:archive` removed its history.
        pub(crate) fn deleted_archived(task_id: i64, environment: &str, thread: &str) -> Arc<Self> {
            Arc::new(Self::task(
                task_id,
                environment,
                thread,
                ("unknown", "not_ready", "unavailable"),
                None,
                ("archived", true),
            ))
        }

        /// Hub refuses this device the task (`403 node_access.required`).
        pub(crate) fn revoked(task_id: i64) -> Arc<Self> {
            Arc::new(Self::default().route(
                format!("/tasks/{task_id}"),
                403,
                json!({ "error": { "code": "node_access.required", "message": "Access revoked." } }),
            ))
        }

        /// The Gateway does not answer.
        pub(crate) fn down() -> Arc<Self> {
            Arc::new(Self {
                down: true,
                ..Self::default()
            })
        }

        /// The Gateway never answers; a dropped read is counted.
        pub(crate) fn hanging() -> Arc<Self> {
            Arc::new(Self {
                hang: true,
                ..Self::default()
            })
        }

        pub(crate) fn seen(&self) -> Vec<(GatewayMethod, String)> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        pub(crate) fn dropped(&self) -> usize {
            self.dropped.load(Ordering::SeqCst)
        }

        /// Every request was a passive read: no wake, no Station session, no write.
        pub(crate) fn assert_passive(&self) {
            for (method, path) in self.seen() {
                assert_eq!(method, GatewayMethod::Get, "{path}");
                assert!(!path.contains("/wake"), "{path}");
                assert!(!path.contains("/session"), "{path}");
                assert!(!path.starts_with("/environments"), "{path}");
            }
        }
    }

    /// Counts a read dropped before it answered.
    struct OnDrop(Arc<AtomicUsize>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl GatewayTransport for ScriptedHub {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((request.method, request.path.clone()));
            if self.hang {
                let guard = OnDrop(Arc::clone(&self.dropped));
                return Box::pin(async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                    Err(GatewayError::Network("unreachable".to_owned()))
                });
            }
            let answer = if self.down {
                Err(GatewayError::Network("ECONNREFUSED".to_owned()))
            } else {
                let (status, body) = self
                    .routes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&request.path)
                    .cloned()
                    .unwrap_or((
                        500,
                        json!({ "error": { "code": "unrouted", "message": "No route." } }),
                    ));
                Ok(GatewayResponse {
                    status,
                    body: body.to_string(),
                })
            };
            Box::pin(async move { answer })
        }
    }

    /// Routes task `task_id`'s link reads to a script until dropped.
    pub(crate) struct Installed(i64);

    impl Installed {
        pub(crate) fn new(task_id: i64, hub: &Arc<ScriptedHub>) -> Self {
            agent_link_gateway::install(task_id, Arc::clone(hub) as Arc<dyn GatewayTransport>);
            Self(task_id)
        }
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            agent_link_gateway::clear(self.0);
        }
    }
}

mod task_agent_hub_first {
    use conn_desktop::orbit::OrbitFleet;
    use conn_desktop::orbit::tasks::PowerState;
    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    use super::agent_link_hub::{Installed, ScriptedHub};
    use super::{kitchen_sink_shell, linked_mini_shell, mount_app, unlinked_instance};
    use crate::app::ConnApp;

    const THREAD: &str = "thread-mini";

    /// `unlinked_instance` with Orbit's power state.
    fn instance(
        environment: &str,
        power: Option<PowerState>,
    ) -> conn_desktop::orbit::OrbitServerTarget {
        let mut target = unlinked_instance(environment);
        if let conn_desktop::orbit::OrbitTargetKind::Instance { power_state, .. } = &mut target.kind
        {
            *power_state = power;
        }
        target
    }

    /// The kitchen sink with `thread-selected` open, the Tasks tab beside it, and the task's
    /// Instance (`environment`, with its saved copy listing the agent thread) in the fleet.
    fn mount(
        cx: &mut TestAppContext,
        environment: &str,
        power: Option<PowerState>,
    ) -> (gpui_kit::AnyWindowHandle, Entity<ConnApp>) {
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.select_thread("thread-selected", cx);
                app.set_fleet_for_test(OrbitFleet::from_targets(
                    vec![instance(environment, power)],
                    None,
                ));
                // A saved copy of the agent's thread: a Hub-first open never reads it before Hub
                // answers, and never when Hub says the link is not live.
                app.add_linked_shell_for_test(
                    environment,
                    "conn / task",
                    linked_mini_shell("/srv/workspace", "Orbit task agent"),
                    cx,
                );
                app.select_right_panel_tab(
                    conn_state::RightPanelTab::Addon(
                        crate::panels::addons::MISSION_CONTROL_ADDON_ID.to_owned(),
                    ),
                    cx,
                );
            });
        });
        (window, app)
    }

    /// Opens the agent page as Mission Control's host action does and lets the lookup finish.
    fn open(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        app: &Entity<ConnApp>,
        environment: &str,
        task_id: Option<i64>,
    ) {
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.open_task_agent(environment, THREAD, task_id, window, cx);
            });
        })
        .unwrap_or_else(|e| panic!("window: {e}"));
        cx.run_until_parked();
    }

    fn page(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> crate::app::TaskAgentSnapshot {
        cx.read(|cx| {
            app.read(cx)
                .task_agent_snapshot(cx)
                .unwrap_or_else(|| panic!("the agent page is open"))
        })
    }

    /// Nothing was woken, held, paired or connected for `environment`, and the page shows no
    /// row of its thread.
    fn assert_untouched(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.waking_instance_for_test(), None, "no Instance is woken");
            assert!(!app.linked_demand_for_test().contains(environment));
            assert!(
                !app.planned_pairings_for_test()
                    .iter()
                    .any(|id| id == environment),
                "no Station session is asked for"
            );
            assert!(!app.pairing_for_test(environment));
            assert!(!app.linked_connected_for_test(environment));
            assert!(!app.has_engine_for_test(environment));
            assert!(!app.thread_open_in_env_for_test(environment, THREAD));
            assert!(
                app.orbit_session_ids_for_test().is_empty(),
                "no session kept"
            );
            // The main chat stays where it was.
            assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
        });
        let page = page(cx, app);
        assert!(
            page.message_ids.is_empty(),
            "no row of the thread: {page:?}"
        );
        assert_eq!(page.shown_thread, None);
        assert!(!page.shows_conversation);
        assert!(!page.resolving);
    }

    /// Opens the agent as the Tasks page does (so Work draws its phase inline), then the page.
    fn open_from_panel(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        app: &Entity<ConnApp>,
        environment: &str,
        task_id: i64,
    ) {
        let action = conn_panel_browser::web_host_bridge::HostPanelAction::OpenTaskAgent {
            environment_id: environment.to_owned(),
            thread_id: THREAD.to_owned(),
            task_id: Some(task_id),
            agent_label: Some("Fix task-agent routing".to_owned()),
            agent_role: Some("implementer".to_owned()),
        };
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.update(|cx| {
            right_panel.update(cx, |panel, cx| {
                panel.dispatch_host_action_for_test(&action, cx)
            });
        });
        cx.run_until_parked();
        crate::ui_tests::render_twice(cx, window);
    }

    #[gpui_kit::test]
    fn task_agent_hub_live_opens_the_conversation_after_hub_confirms(cx: &mut TestAppContext) {
        const ENV: &str = "env-4d2-live";
        const TASK: i64 = 94201;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::live(TASK, ENV, THREAD);
        let _hub = Installed::new(TASK, &hub);

        // Before Hub answers the page holds nothing: no machine, no thread.
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.open_task_agent(ENV, THREAD, Some(TASK), window, cx)
            });
        })
        .unwrap_or_else(|e| panic!("window: {e}"));
        let held_before = cx.read(|cx| app.read(cx).linked_demand_for_test().contains(ENV));
        let resolving = page(cx, &app).resolving;
        assert!(
            resolving
                || hub
                    .seen()
                    .iter()
                    .any(|(_, p)| p == &format!("/tasks/{TASK}")),
            "Hub is asked first"
        );
        if resolving {
            assert!(!held_before, "nothing is held before Hub answers");
        }
        cx.run_until_parked();

        let page = page(cx, &app);
        assert!(!page.resolving);
        assert_eq!(page.error, None);
        assert_eq!(page.history, None);
        assert_eq!(page.task_id, Some(TASK));
        assert_eq!(
            (page.environment.as_str(), page.thread.as_str()),
            (ENV, THREAD)
        );
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(
                app.linked_demand_for_test().contains(ENV),
                "the page holds its machine"
            );
            assert_eq!(app.waking_instance_for_test(), None, "nothing is woken");
        });
        hub.assert_passive();
        assert!(
            hub.seen()
                .iter()
                .any(|(_, p)| p == &format!("/tasks/{TASK}/agents"))
        );

        cx.update(|cx| app.update(cx, |app, cx| app.close_task_agent(cx)));
        cx.read(|cx| assert!(!app.read(cx).linked_demand_for_test().contains(ENV)));
    }

    #[gpui_kit::test]
    fn task_agent_hub_sleeping_opens_history_with_zero_wake_and_zero_station(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-asleep";
        const TASK: i64 = 94202;
        let (window, app) = mount(cx, ENV, Some(PowerState::Stopped));
        let hub = ScriptedHub::asleep(TASK, ENV, THREAD);
        let _hub = Installed::new(TASK, &hub);

        open_from_panel(cx, window, &app, ENV, TASK);

        let page = page(cx, &app);
        let history = page
            .history
            .clone()
            .unwrap_or_else(|| panic!("history: {page:?}"));
        assert!(history.contains("asleep"), "{history}");
        assert!(history.contains("incomplete (timeout)"), "{history}");
        assert!(history.contains(&format!("#{TASK}")), "{history}");
        assert_eq!(page.error, None, "history is no error");
        assert_untouched(cx, &app, ENV);
        hub.assert_passive();

        // Work draws the history notice in place of the conversation.
        let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
        cx.read(|cx| {
            let panel = right_panel.read(cx);
            assert_eq!(
                panel
                    .task_agent_presentation()
                    .and_then(crate::panels::TaskAgentPresentation::history),
                Some(history.as_str())
            );
            assert_eq!(
                panel
                    .task_agent_presentation()
                    .map(|shown| (shown.refusal(), shown.shows_conversation())),
                Some((None, false))
            );
        });
        assert!(crate::ui_tests::labelled(cx, window, &history));
        assert!(!crate::ui_tests::labelled(cx, window, "Agent conversation"));
    }

    #[gpui_kit::test]
    fn task_agent_hub_deleted_opens_archived_history_without_contacting_the_station(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-deleted";
        const TASK: i64 = 94203;
        // Orbit's cached fleet still lists the Instance awake: Hub's answer wins.
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::deleted_archived(TASK, ENV, THREAD);
        let _hub = Installed::new(TASK, &hub);

        open(cx, window, &app, ENV, Some(TASK));

        let page = page(cx, &app);
        let history = page
            .history
            .clone()
            .unwrap_or_else(|| panic!("history: {page:?}"));
        assert!(history.contains("gone"), "{history}");
        assert!(history.contains("archived"), "{history}");
        assert_untouched(cx, &app, ENV);
        hub.assert_passive();
    }

    #[gpui_kit::test]
    fn task_agent_hub_revoked_fails_closed(cx: &mut TestAppContext) {
        const ENV: &str = "env-4d2-revoked";
        const TASK: i64 = 94204;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::revoked(TASK);
        let _hub = Installed::new(TASK, &hub);

        open_from_panel(cx, window, &app, ENV, TASK);

        let page = page(cx, &app);
        let error = page
            .error
            .clone()
            .unwrap_or_else(|| panic!("error: {page:?}"));
        assert!(error.contains("no longer have access"), "{error}");
        assert!(
            !error.contains("Access revoked."),
            "Hub's words stay out: {error}"
        );
        assert_eq!(page.history, None);
        assert_eq!(page.overlay_error.as_deref(), Some(error.as_str()));
        assert_untouched(cx, &app, ENV);
        // Nothing follows the refusal.
        assert_eq!(hub.seen().len(), 1, "{:?}", hub.seen());
        hub.assert_passive();
    }

    #[gpui_kit::test]
    fn task_agent_hub_transport_failure_fails_closed_without_implying_revocation(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-down";
        const TASK: i64 = 94205;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::down();
        let _hub = Installed::new(TASK, &hub);

        open(cx, window, &app, ENV, Some(TASK));

        let page = page(cx, &app);
        let error = page
            .error
            .clone()
            .unwrap_or_else(|| panic!("error: {page:?}"));
        assert!(error.contains("Couldn’t reach Orbit"), "{error}");
        assert!(!error.contains("access"), "not a revocation: {error}");
        assert!(
            !error.contains("ECONNREFUSED"),
            "no transport detail: {error}"
        );
        assert_untouched(cx, &app, ENV);
        hub.assert_passive();
    }

    /// Closing the page, or opening another agent, while Hub has not answered drops the lookup
    /// at once: its read is cancelled and a late answer could change nothing.
    #[gpui_kit::test]
    fn task_agent_hub_lookup_is_cancelled_when_the_page_closes_or_is_replaced(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-hang";
        const TASK: i64 = 94206;
        const OTHER: i64 = 94207;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::hanging();
        let _hub = Installed::new(TASK, &hub);
        let other = ScriptedHub::hanging();
        let _other = Installed::new(OTHER, &other);

        open(cx, window, &app, ENV, Some(TASK));
        assert!(page(cx, &app).resolving);
        assert_eq!(hub.seen().len(), 1);
        assert_eq!(hub.dropped(), 0);
        cx.read(|cx| assert!(!app.read(cx).linked_demand_for_test().contains(ENV)));

        // Another agent replaces the page: the first lookup is dropped.
        open(cx, window, &app, ENV, Some(OTHER));
        assert_eq!(hub.dropped(), 1, "the replaced page's read is cancelled");
        assert!(page(cx, &app).resolving);

        // Closing the page drops the second one.
        cx.update(|cx| app.update(cx, |app, cx| app.close_task_agent(cx)));
        cx.run_until_parked();
        assert_eq!(other.dropped(), 1, "the closed page's read is cancelled");
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.task_agent_for_test(), None);
            assert_eq!(app.waking_instance_for_test(), None);
            assert!(!app.linked_demand_for_test().contains(ENV));
        });
        hub.assert_passive();
        other.assert_passive();
    }

    /// Hub reports the agent asking, awaiting approval or failed: the read-only page closes and
    /// the thread opens in the editable Commander chat on the task's machine, which is held and
    /// paired without a wake. Only passive Hub reads ran.
    #[gpui_kit::test]
    fn task_agent_hub_live_active_agent_opens_editable_commander_chat(cx: &mut TestAppContext) {
        for (index, state) in ["asking_for_input", "awaiting_approval", "failed"]
            .into_iter()
            .enumerate()
        {
            let environment = format!("env-5c5-active-{index}");
            let task = 95_501 + i64::try_from(index).unwrap_or_default();
            let (window, app) = mount(cx, &environment, Some(PowerState::Running));
            let hub = ScriptedHub::live_in(task, &environment, THREAD, state);
            let _hub = Installed::new(task, &hub);

            open_from_panel(cx, window, &app, &environment, task);

            let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
            cx.read(|cx| {
                let app = app.read(cx);
                assert_eq!(app.task_agent_for_test(), None, "{state}: the page closed");
                assert!(
                    !right_panel.read(cx).task_agent_open_for_test(),
                    "{state}: Work shows no read-only agent"
                );
                assert_eq!(app.selected_thread_for_test(), Some(THREAD), "{state}");
                assert_eq!(
                    app.linked_environment_of_thread(THREAD),
                    Some(environment.as_str()),
                    "{state}: the thread opens on the task's machine"
                );
                assert!(
                    !app.chat_for_test().read(cx).is_read_only(),
                    "{state}: the Commander chat is editable"
                );
                assert!(
                    app.linked_demand_for_test().contains(&environment),
                    "{state}: the open thread holds its machine"
                );
                assert_eq!(app.waking_instance_for_test(), None, "{state}: no wake");
            });
            hub.assert_passive();
        }
    }

    /// A working agent is live but not waiting on anyone: it stays on the read-only page.
    #[gpui_kit::test]
    fn task_agent_hub_live_working_agent_stays_read_only(cx: &mut TestAppContext) {
        const ENV: &str = "env-5c5-working";
        const TASK: i64 = 95_511;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::live_in(TASK, ENV, THREAD, "working");
        let _hub = Installed::new(TASK, &hub);

        open_from_panel(cx, window, &app, ENV, TASK);

        let page = page(cx, &app);
        assert!(page.read_only);
        assert_eq!(page.error, None);
        assert_eq!(
            (page.environment.as_str(), page.thread.as_str()),
            (ENV, THREAD)
        );
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
            assert!(app.linked_demand_for_test().contains(ENV));
            assert_eq!(app.waking_instance_for_test(), None);
        });
        hub.assert_passive();
    }

    /// A refusal of the machine ends a live read-only conversation: Work replaces the agent's
    /// conversation with the error alone, no row and no composer, and lets the machine go.
    #[gpui_kit::test]
    fn task_agent_refusal_replaces_a_live_read_only_conversation(cx: &mut TestAppContext) {
        const ENV: &str = "env-7d10-refused";
        const TASK: i64 = 97_101;
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::live_in(TASK, ENV, THREAD, "working");
        let _hub = Installed::new(TASK, &hub);

        open_from_panel(cx, window, &app, ENV, TASK);
        let live = page(cx, &app);
        assert!(live.shows_conversation, "{live:?}");
        assert_eq!(live.overlay_error, None);
        assert!(crate::ui_tests::labelled(cx, window, "Agent conversation"));

        let refused = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.refuse_task_agent_session_for_test(ENV, 403, cx)
            })
        });
        assert!(refused, "the page's own machine was refused");
        crate::ui_tests::render_twice(cx, window);

        let page = page(cx, &app);
        let error = page
            .overlay_error
            .clone()
            .unwrap_or_else(|| panic!("refused: {page:?}"));
        assert!(error.contains("don’t have access"), "{error}");
        assert_eq!(page.error.as_deref(), Some(error.as_str()));
        assert!(!page.shows_conversation);
        assert!(page.message_ids.is_empty(), "no row: {page:?}");
        assert!(crate::ui_tests::labelled(cx, window, &error));
        assert!(
            !crate::ui_tests::labelled(cx, window, "Agent conversation"),
            "the refusal replaces the conversation"
        );
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(
                !app.linked_demand_for_test().contains(ENV),
                "the machine is let go"
            );
            assert_eq!(app.waking_instance_for_test(), None);
        });
        hub.assert_passive();
    }

    /// An active agent whose thread id is also a thread of the primary environment never takes
    /// the main chat (it goes by thread id alone): it stays on the read-only page, keyed by
    /// `(environment, thread)`, and the primary's thread stays where it was.
    #[gpui_kit::test]
    fn task_agent_hub_live_active_agent_with_a_shared_thread_id_stays_isolated(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-5c5-shared";
        const TASK: i64 = 95_521;
        const SHARED: &str = "thread-selected";
        let (window, app) = mount(cx, ENV, Some(PowerState::Running));
        let hub = ScriptedHub::live_in(TASK, ENV, SHARED, "awaiting_approval");
        let _hub = Installed::new(TASK, &hub);

        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.open_task_agent(ENV, SHARED, Some(TASK), window, cx);
            });
        })
        .unwrap_or_else(|e| panic!("window: {e}"));
        cx.run_until_parked();

        let page = page(cx, &app);
        assert!(page.read_only);
        assert_eq!(page.error, None);
        assert_eq!(
            (page.environment.as_str(), page.thread.as_str()),
            (ENV, SHARED)
        );
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.selected_thread_for_test(), Some(SHARED));
            assert_eq!(
                app.linked_environment_of_thread(SHARED),
                None,
                "the main chat keeps the primary's thread"
            );
            assert_eq!(app.waking_instance_for_test(), None);
        });
        hub.assert_passive();
    }

    /// An active agent on a machine Orbit's cached fleet lists asleep (Hub just said live) never
    /// wakes it through the Commander chat: it stays on the read-only page, which re-reads the
    /// fleet passively.
    #[gpui_kit::test]
    fn task_agent_hub_live_active_agent_on_a_cached_asleep_machine_never_wakes_it(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-5c5-stale";
        const TASK: i64 = 95_531;
        let (window, app) = mount(cx, ENV, Some(PowerState::Stopped));
        let hub = ScriptedHub::live_in(TASK, ENV, THREAD, "asking_for_input");
        let _hub = Installed::new(TASK, &hub);

        open(cx, window, &app, ENV, Some(TASK));

        let page = page(cx, &app);
        assert!(page.read_only);
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.selected_thread_for_test(), Some("thread-selected"));
            assert_eq!(app.waking_instance_for_test(), None, "no wake");
            assert_eq!(
                app.fleet_refreshes_for_test(),
                1,
                "one passive fleet re-read"
            );
        });
        hub.assert_passive();
    }

    /// An agent row without a task never guesses one: an asleep machine is refused without a
    /// wake, and an awake one opens as before.
    #[gpui_kit::test]
    fn task_agent_without_task_id_refuses_an_asleep_machine_without_waking_it(
        cx: &mut TestAppContext,
    ) {
        const ENV: &str = "env-4d2-bare";
        let (window, app) = mount(cx, ENV, Some(PowerState::Stopped));

        open(cx, window, &app, ENV, None);

        let page = page(cx, &app);
        let error = page
            .error
            .clone()
            .unwrap_or_else(|| panic!("error: {page:?}"));
        assert!(error.contains("asleep"), "{error}");
        assert_eq!(page.task_id, None);
        assert_untouched(cx, &app, ENV);
    }
}
