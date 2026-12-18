//! Headless GPUI tests for screen-state restore (`selected_thread_id`, right-panel open/tab,
//! user-selection-before-sync protection, disk flush) and the subtle "Update ready" header pill.

use std::path::PathBuf;

use conn_client::ClientEvent;
use conn_contract::from_json;
use conn_state::{PanelSurface, RightPanelTab, ShellState, ShellStreamItem};
use conn_theme::Tokens;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use serde_json::json;

use super::ConnApp;
use crate::session_state::SessionState;
use crate::theme::apply_kit_theme;
use crate::update_check::AvailableUpdate;

fn mount_with_session(
    cx: &mut TestAppContext,
    session: SessionState,
    session_path: Option<PathBuf>,
) -> (AnyWindowHandle, Entity<ConnApp>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = crate::live::default_theme();
        let tokens = Tokens::derive(&theme);
        apply_kit_theme(&tokens, cx);
        crate::app::register_keybindings(cx);
        let bounds = Bounds::new(Point::default(), size(px(1280.0), px(800.0)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        let Ok(opened) = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                ConnApp::new_with_session_state_for_test(
                    theme.id,
                    tokens,
                    session,
                    session_path,
                    None,
                    window,
                    cx,
                )
            })
        }) else {
            panic!("failed to open headless test window");
        };
        opened
    })
}

fn synced_shell_snapshot(threads: &[(&str, &str, &str)]) -> ShellStreamItem {
    let projects_json = json!([
        {
            "id": "proj-1",
            "title": "Orbit",
            "workspaceRoot": "/tmp/orbit",
            "defaultModelSelection": null,
            "scripts": [],
            "createdAt": "2026-12-01T00:00:00Z",
            "updatedAt": "2026-12-01T00:00:00Z"
        }
    ]);
    let threads_json: Vec<serde_json::Value> = threads
        .iter()
        .map(|(id, title, updated_at)| {
            json!({
                "createdBy": "user",
                "creationSource": "web",
                "id": id,
                "projectId": "proj-1",
                "title": title,
                "providerInstanceId": "claude-default",
                "modelSelection": { "provider": "claude", "model": "claude-sonnet-4-6" },
                "runtimeMode": "auto-accept-edits",
                "interactionMode": "default",
                "branch": "main",
                "worktreePath": null,
                "lineage": {
                    "parentThreadId": null,
                    "relationshipToParent": null,
                    "rootThreadId": id
                },
                "forkedFrom": null,
                "activeProviderThreadId": null,
                "latestRunId": "run-1",
                "activeRunId": null,
                "activityRunStatus": null,
                "status": "idle",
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
                "lastVisitedAt": null,
                "createdAt": updated_at,
                "updatedAt": updated_at
            })
        })
        .collect();

    from_json(json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": 1,
            "projects": projects_json,
            "threads": threads_json,
            "archivedThreads": []
        }
    }))
    .expect("valid shell snapshot")
}

fn shell_synchronized() -> ShellStreamItem {
    from_json(json!({
        "kind": "synchronized",
        "sequence": 1
    }))
    .expect("valid synchronized item")
}

fn deliver_synced_shell(
    app: &mut ConnApp,
    threads: &[(&str, &str, &str)],
    cx: &mut gpui_kit::Context<'_, ConnApp>,
) {
    app.apply_batch_for_test(
        vec![
            ClientEvent::Shell(synced_shell_snapshot(threads)),
            ClientEvent::Shell(shell_synchronized()),
        ],
        cx,
    );
}

/// Clears demo fixture selection to simulate a live startup waiting for server sync.
fn reset_for_live_sync(app: &mut ConnApp) {
    app.shell = ShellState::default();
    app.layout.selected_thread_id = None;
    app.layout.selected_project_id = None;
}

#[gpui_kit::test]
fn restores_saved_selected_thread_once_shell_synchronizes(cx: &mut TestAppContext) {
    let saved = SessionState {
        selected_thread_id: Some("thread-second".to_owned()),
        ..SessionState::default()
    };
    let (_window, app) = mount_with_session(cx, saved, None);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            reset_for_live_sync(app);
            deliver_synced_shell(
                app,
                &[
                    ("thread-first", "Newest thread", "2026-12-17T12:05:00Z"),
                    ("thread-second", "Saved thread", "2026-12-17T12:00:00Z"),
                ],
                cx,
            );
        });
    });

    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout.selected_thread_id.as_deref(),
            Some("thread-second"),
            "saved selected_thread_id must be restored instead of jumping to first_thread"
        );
        assert_eq!(
            app.layout.selected_project_id.as_deref(),
            Some("proj-1"),
            "project id of restored thread must also be set"
        );
    });
}

#[gpui_kit::test]
fn falls_back_to_first_thread_when_saved_thread_is_missing(cx: &mut TestAppContext) {
    let saved = SessionState {
        selected_thread_id: Some("thread-deleted".to_owned()),
        ..SessionState::default()
    };
    let (_window, app) = mount_with_session(cx, saved, None);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            reset_for_live_sync(app);
            deliver_synced_shell(
                app,
                &[
                    ("thread-first", "Newest thread", "2026-12-17T12:05:00Z"),
                    ("thread-second", "Older thread", "2026-12-17T12:00:00Z"),
                ],
                cx,
            );
        });
    });

    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout.selected_thread_id.as_deref(),
            Some("thread-first"),
            "when saved thread no longer exists, startup must fall back to first active thread"
        );
    });
}

#[gpui_kit::test]
fn user_click_before_sync_is_not_clobbered_by_saved_thread(cx: &mut TestAppContext) {
    let saved = SessionState {
        selected_thread_id: Some("thread-saved".to_owned()),
        ..SessionState::default()
    };
    let (_window, app) = mount_with_session(cx, saved, None);

    let snapshot = synced_shell_snapshot(&[
        ("thread-first", "Newest thread", "2026-12-17T12:05:00Z"),
        ("thread-saved", "Saved thread", "2026-12-17T12:02:00Z"),
        ("thread-clicked", "User clicked", "2026-12-17T12:01:00Z"),
    ]);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            reset_for_live_sync(app);
            // Snapshot arrives first (not synchronized yet); user explicitly clicks a thread
            // before `synchronized` arrives.
            app.apply_event_for_test(ClientEvent::Shell(snapshot), cx);
            app.select_thread("thread-clicked", cx);
            app.apply_event_for_test(ClientEvent::Shell(shell_synchronized()), cx);
        });
    });

    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout.selected_thread_id.as_deref(),
            Some("thread-clicked"),
            "explicit user selection made before sync must never be overridden"
        );
    });
}

#[gpui_kit::test]
fn restores_right_panel_open_state_and_active_tab_across_sync(cx: &mut TestAppContext) {
    let saved = SessionState {
        selected_thread_id: Some("thread-a".to_owned()),
        sidebar_open: Some(false),
        right_panel_open: true,
        right_panel_tab: Some(RightPanelTab::Diff),
        ..SessionState::default()
    };
    let (_window, app) = mount_with_session(cx, saved, None);

    // Immediately on launch (before sync), layout already reflects saved sidebar & right panel.
    cx.read(|cx| {
        let app = app.read(cx);
        assert!(
            !app.layout.sidebar_open,
            "saved sidebar_open=false must apply immediately on launch"
        );
        assert!(
            app.layout.right_panel_open,
            "saved right_panel_open=true must apply immediately on launch"
        );
        assert_eq!(
            app.layout.right_panel_tab,
            RightPanelTab::Diff,
            "saved right_panel_tab must apply immediately on launch"
        );
    });

    // After server sync arrives and switches panel ownership to `thread-a`, right-panel state
    // stays restored even without a `thread-panels.json` entry.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            reset_for_live_sync(app);
            deliver_synced_shell(app, &[("thread-a", "Thread A", "2026-12-17T12:05:00Z")], cx);
        });
    });

    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout.selected_thread_id.as_deref(),
            Some("thread-a"),
            "saved thread restored"
        );
        assert!(
            app.layout.right_panel_open,
            "right panel remains open after sync"
        );
        assert_eq!(
            app.right_panel_tabs.active(),
            Some(&PanelSurface::Kind(RightPanelTab::Diff)),
            "saved Diff tab stays active after sync"
        );
    });
}

#[gpui_kit::test]
fn flushes_updated_session_state_atomically_to_disk(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");

    let (window, app) = mount_with_session(cx, SessionState::default(), Some(path.clone()));

    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            reset_for_live_sync(app);
            deliver_synced_shell(
                app,
                &[
                    ("thread-1", "One", "2026-12-17T12:05:00Z"),
                    ("thread-2", "Two", "2026-12-17T12:00:00Z"),
                ],
                cx,
            );
            app.select_thread("thread-2", cx);
            app.select_right_panel_tab(RightPanelTab::PullRequests, cx);
            app.toggle_sidebar(cx);
            app.flush_session_state_now(Some(window), cx);
        });
    })
    .expect("update window");

    let loaded = SessionState::load_from(&path);
    assert_eq!(
        loaded.selected_thread_id.as_deref(),
        Some("thread-2"),
        "persisted selected_thread_id must match"
    );
    assert_eq!(
        loaded.sidebar_open,
        Some(false),
        "persisted sidebar_open must match"
    );
    assert!(
        loaded.right_panel_open,
        "persisted right_panel_open must be true"
    );
    assert_eq!(
        loaded.right_panel_tab,
        Some(RightPanelTab::PullRequests),
        "persisted right_panel_tab must match"
    );
    assert!(
        loaded.window.is_some(),
        "persisted window bounds must be captured"
    );
}

fn has_element_id(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .iter()
            .any(|e| e.path().last().is_some_and(|last| last.to_string() == id))
    })
    .expect("render frame and inspect element tree")
}

#[gpui_kit::test]
fn update_ready_pill_renders_in_header_only_when_update_is_available(cx: &mut TestAppContext) {
    let (window, app) = mount_with_session(cx, SessionState::default(), None);

    // By default (no available update), the pill must not render.
    assert!(
        !has_element_id(cx, window, "header-update-ready"),
        "header-update-ready pill must be absent when no update is available"
    );

    // When an update is detected, the subtle pill renders in the header bar.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(
                Some(AvailableUpdate {
                    install_path: PathBuf::from("/Applications/Conn GPUI.app"),
                    new_commit: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                    new_short_version: Some("0.2.1".to_owned()),
                    new_bundle_version: Some("43".to_owned()),
                }),
                cx,
            );
        });
    });

    assert!(
        has_element_id(cx, window, "header-update-ready"),
        "header-update-ready pill must render once an update is available"
    );

    // Clearing the update (e.g. rollback) removes the pill cleanly.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(None, cx);
        });
    });
    assert!(
        !has_element_id(cx, window, "header-update-ready"),
        "header-update-ready pill must disappear when available_update becomes None"
    );
}
