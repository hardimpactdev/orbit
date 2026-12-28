//! Headless GPUI tests for screen-state restore (`selected_thread_id`, right-panel open/tab,
//! user-selection-before-sync protection, disk flush) and the sidebar update button.

use std::path::PathBuf;

use conn_client::ClientEvent;
use conn_contract::from_json;
use conn_state::{PanelSurface, RightPanelTab, ShellState, ShellStreamItem};
use conn_theme::Tokens;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, ScrollDelta, TestAppContext,
    WindowBounds, WindowOptions, px, size,
};
use serde_json::json;

use super::ConnMacApp;
use crate::chat::ReadingPosition;
use crate::session_state::{FocusedSurface, SavedReadingPosition, SavedSelection, SessionState};
use crate::theme::apply_kit_theme;
use crate::update_check::AvailableUpdate;

pub(crate) fn mount_with_session(
    cx: &mut TestAppContext,
    session: SessionState,
    session_path: Option<PathBuf>,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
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
                ConnMacApp::new_with_session_state_for_test(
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

pub(crate) fn deliver_synced_shell(
    app: &mut ConnMacApp,
    threads: &[(&str, &str, &str)],
    cx: &mut gpui_kit::Context<'_, ConnMacApp>,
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
fn reset_for_live_sync(app: &mut ConnMacApp) {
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
fn update_button_renders_in_sidebar_only_when_update_is_available(cx: &mut TestAppContext) {
    let (window, app) = mount_with_session(cx, SessionState::default(), None);

    // By default (no available update), the button must not render.
    assert!(
        !has_element_id(cx, window, "sidebar-update-btn"),
        "sidebar-update-btn must be absent when no update is available"
    );

    // When an update is detected, the download button renders next to Settings in the sidebar.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(
                Some(AvailableUpdate {
                    install_path: PathBuf::from("/Applications/Conn.app"),
                    new_commit: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                    new_short_version: Some("0.2.1".to_owned()),
                    new_bundle_version: Some("43".to_owned()),
                }),
                cx,
            );
        });
    });

    assert!(
        has_element_id(cx, window, "sidebar-update-btn"),
        "sidebar-update-btn must render once an update is available"
    );
    assert!(
        !has_element_id(cx, window, "header-update-ready"),
        "the old thread-header update pill must be gone"
    );

    // Clearing the update (e.g. rollback) removes the button cleanly.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(None, cx);
        });
    });
    assert!(
        !has_element_id(cx, window, "sidebar-update-btn"),
        "sidebar-update-btn must disappear when available_update becomes None"
    );
}

/// A synced shell long enough for the sidebar to scroll: `thread-00` (newest) to `thread-39`.
fn deliver_many_threads(app: &mut ConnMacApp, cx: &mut gpui_kit::Context<'_, ConnMacApp>) {
    let ids: Vec<String> = (0..40).map(|n| format!("thread-{n:02}")).collect();
    let stamps: Vec<String> = (0..40)
        .map(|n| format!("2026-12-17T11:{:02}:00Z", 59 - n))
        .collect();
    let threads: Vec<(&str, &str, &str)> = ids
        .iter()
        .zip(&stamps)
        .map(|(id, at)| (id.as_str(), id.as_str(), at.as_str()))
        .collect();
    reset_for_live_sync(app);
    deliver_synced_shell(app, &threads, cx);
}

/// A timeline tall enough to scroll away from the bottom.
fn long_thread(id: &str) -> conn_state::ThreadState {
    use conn_state::{ItemStatus, TimelineEntry};
    let mut thread = conn_state::ThreadState::new(id.to_owned());
    thread.synchronized = true;
    for i in 0..12 {
        thread.entries.push(TimelineEntry::User {
            id: format!("u-{i}"),
            text: format!("Question {i}\n\nwith multiple\nlines of\ncontent to fill viewport"),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: None,
        });
        thread.entries.push(TimelineEntry::Assistant {
            id: format!("a-{i}"),
            markdown: format!("Answer {i}\n\nParagraph 1.\n\nParagraph 2.\n\nParagraph 3."),
            streaming: false,
            created_at: None,
            run_id: None,
            status: ItemStatus::Completed,
        });
    }
    thread
}

/// Opens a fresh app on `session` and shows `thread`. A restart (`session` saved `thread`)
/// selects it as the shell syncs; otherwise the user opens it.
fn restart_on(
    cx: &mut TestAppContext,
    session: SessionState,
    path: PathBuf,
    thread: &str,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let restored = session.selected_thread_id.as_deref() == Some(thread);
    let (window, app) = mount_with_session(cx, session, Some(path));
    let thread = thread.to_owned();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            deliver_many_threads(app, cx);
            if !restored {
                app.select_thread(thread.clone(), cx);
            }
            app.set_thread_for_test(thread.clone(), long_thread(&thread), cx);
        });
    });
    render(cx, window);
    (window, app)
}

fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .expect("render frames");
}

fn reading_position(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<ReadingPosition> {
    cx.read(|cx| app.read(cx).chat.read(cx).reading_position())
}

fn flush(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.flush_session_state_now(Some(window), cx));
    })
    .expect("flush session state");
}

#[gpui_kit::test]
fn restart_returns_to_the_reading_position_and_bottom_clears_it(cx: &mut TestAppContext) {
    use gpui_kit::point;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");

    // The reader scrolls the active thread up and never switches threads.
    let (window, app) = restart_on(cx, SessionState::default(), path.clone(), "thread-05");
    cx.update_window(window, |_, window, cx| {
        window.scroll(
            "chat-timeline-scroll",
            ScrollDelta::Pixels(point(px(0.0), px(400.0))),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("scroll up");
    cx.run_until_parked();
    let scrolled = reading_position(cx, &app).expect("scrolled away from the bottom");
    flush(cx, window, &app);

    let mut saved = SessionState::load_from(&path);
    assert_eq!(saved.selected_thread_id.as_deref(), Some("thread-05"));
    assert_eq!(
        saved.reading_positions,
        vec![SavedReadingPosition {
            environment: String::new(),
            thread_id: "thread-05".to_owned(),
            item: scrolled.item.clone(),
            offset_px: f32::from(scrolled.offset),
        }],
        "the active thread's live position is saved without a thread switch"
    );
    // A thread read on an earlier visit is parked; it must outlive the restart too.
    let parked = SavedReadingPosition {
        environment: String::new(),
        thread_id: "thread-09".to_owned(),
        item: "u-3".to_owned(),
        offset_px: 6.0,
    };
    saved.reading_positions.push(parked.clone());

    let (window, app) = restart_on(cx, saved, path.clone(), "thread-05");
    assert_eq!(
        reading_position(cx, &app),
        Some(scrolled),
        "the restored thread opens at the saved entry and offset, not the bottom"
    );

    // Back at the bottom: the saved entry goes, so the next start follows the tail.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.chat.update(cx, |chat, cx| chat.follow_latest(cx));
        });
    });
    render(cx, window);
    assert_eq!(reading_position(cx, &app), None, "at the bottom");
    flush(cx, window, &app);
    let saved = SessionState::load_from(&path);
    assert_eq!(
        saved.reading_positions,
        vec![parked],
        "the bottom clears the active thread's entry and keeps the parked one"
    );

    let (_window, app) = restart_on(cx, saved, path, "thread-05");
    assert_eq!(reading_position(cx, &app), None, "restores to the bottom");
}

/// "é" and "😀" make byte offsets differ from character offsets.
const DRAFT: &str = "héllo 😀 wörld";

/// The newest thread's draft, which a misapplied selection would land on.
const FALLBACK_DRAFT: &str = "fallback draft text";

/// Writes a session whose active thread `thread-05` has [`DRAFT`] with `selection` selected,
/// the composer focused and the sidebar scrolled; `thread-00` holds [`FALLBACK_DRAFT`]. Returns
/// the saved state and sidebar offset.
fn save_composer_session(
    cx: &mut TestAppContext,
    path: &std::path::Path,
    drafts: &std::path::Path,
    selection: std::ops::Range<usize>,
) -> (SessionState, f32) {
    let (window, app) = mount_with_session(cx, SessionState::default(), Some(path.to_owned()));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_drafts_path_for_test(drafts.to_owned());
            deliver_many_threads(app, cx);
            app.set_thread_for_test("thread-00".to_owned(), long_thread("thread-00"), cx);
        });
    });
    render(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat.clone());
    cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| {
            chat.set_draft_text(FALLBACK_DRAFT.to_owned(), window, cx);
        });
        window.render_frame(cx);
        app.update(cx, |app, cx| {
            app.select_thread("thread-05", cx);
            app.set_thread_for_test("thread-05".to_owned(), long_thread("thread-05"), cx);
        });
        window.render_frame(cx);
        chat.update(cx, |chat, cx| {
            chat.set_draft_text(DRAFT.to_owned(), window, cx);
            chat.restore_composer_selection("thread-05", selection.clone(), cx);
        });
        window.render_frame(cx);
    })
    .expect("type the draft");
    let max = cx.read(|cx| app.read(cx).sidebar_tree.scroll().max_offset().y);
    assert!(
        max > px(100.0),
        "the sidebar must be able to scroll: {max:?}"
    );
    let offset = -f32::from(max) / 2.0;
    cx.update_window(window, |_, window, cx| {
        window.scroll(
            "sidebar-thread-scroll",
            ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(offset))),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("scroll the sidebar");
    cx.update(|cx| app.update(cx, |app, cx| app.settle_drafts_for_test(cx)));
    flush(cx, window, &app);
    let saved = SessionState::load_from(path);
    (saved, offset)
}

/// Mounts as a live start does: the fixture shows (and draws) while Orbit may still connect,
/// with the saved drafts back.
fn mount_awaiting_orbit(
    cx: &mut TestAppContext,
    session: SessionState,
    path: PathBuf,
    drafts: PathBuf,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(true);
    let (window, app) = mount_with_session(cx, session, Some(path));
    crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(false);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            assert!(!app.offline_demo, "the fixture waits for Orbit");
            app.set_drafts_path_for_test(drafts);
            app.restore_saved_drafts_for_test(cx);
        });
    });
    render(cx, window);
    (window, app)
}

/// [`mount_awaiting_orbit`], then `before_sync` (what the user does first), then the live shell
/// syncs. The saved view waits for that sync instead of applying to the fixture.
fn mount_live(
    cx: &mut TestAppContext,
    session: SessionState,
    path: PathBuf,
    drafts: PathBuf,
    before_sync: impl FnOnce(
        &mut ConnMacApp,
        &mut gpui_kit::Window,
        &mut gpui_kit::Context<'_, ConnMacApp>,
    ),
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_awaiting_orbit(cx, session, path, drafts);
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            before_sync(app, window, cx);
            deliver_many_threads(app, cx);
        });
    })
    .expect("sync the live shell");
    (window, app)
}

fn draft_text(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> String {
    cx.read(|cx| {
        let chat = app.read(cx).chat.read(cx);
        chat.composer_for_test().read(cx).draft_text_for_test(cx)
    })
}

/// Opens `thread` the way a click does.
fn open_thread(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    thread: &str,
) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread(thread, cx);
            app.set_thread_for_test(thread.to_owned(), long_thread(thread), cx);
        });
    });
    render(cx, window);
}

fn composer_selection(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> std::ops::Range<usize> {
    cx.read(|cx| {
        let chat = app.read(cx).chat.read(cx);
        chat.composer_for_test()
            .read(cx)
            .selected_range_for_test(cx)
    })
}

pub(crate) fn composer_focused(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
) -> bool {
    cx.update_window(window, |_, window, cx| {
        app.read(cx).chat.read(cx).spike_input_focused(window, cx)
    })
    .expect("read focus")
}

#[gpui_kit::test]
fn restart_restores_composer_selection_focus_and_sidebar_scroll(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let drafts = dir.path().join("drafts.json");
    // "😀" spans bytes 7..11; select "😀 w".
    let selection = 7..13;
    let (saved, offset) = save_composer_session(cx, &path, &drafts, selection.clone());
    assert_eq!(
        saved.composer_selection,
        Some(SavedSelection {
            environment: String::new(),
            thread_id: "thread-05".to_owned(),
            start: 7,
            end: 13,
        })
    );
    assert_eq!(saved.focused_surface, Some(FocusedSurface::Composer));
    let saved_scroll = saved.sidebar_scroll_y.expect("sidebar scroll saved");
    assert!(
        (saved_scroll - offset).abs() < 0.5,
        "{saved_scroll} vs {offset}: scrolled down is negative"
    );

    let (window, app) = mount_live(cx, saved, path.clone(), drafts, |app, window, cx| {
        assert!(
            window.focused(cx).is_none_or(|f| f == app.focus_handle),
            "nothing has the keyboard before sync, so the saved focus may apply"
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            assert_eq!(app.layout.selected_thread_id.as_deref(), Some("thread-05"));
            app.set_thread_for_test("thread-05".to_owned(), long_thread("thread-05"), cx);
        });
    });
    render(cx, window);
    assert_eq!(draft_text(cx, &app), DRAFT, "the draft is back");
    assert_eq!(
        composer_selection(cx, &app),
        selection,
        "selection restored"
    );
    assert!(
        composer_focused(cx, window, &app),
        "composer has the keyboard"
    );
    let restored = cx.read(|cx| f32::from(app.read(cx).sidebar_tree.scroll().offset().y));
    assert!(
        (restored - offset).abs() < 0.5,
        "sidebar scroll survives the first layout: {restored} vs {offset}"
    );

    // Saved again before anything moved, the restored state is what is written.
    flush(cx, window, &app);
    let again = SessionState::load_from(&path);
    assert_eq!(
        again.composer_selection.map(|s| s.start..s.end),
        Some(selection)
    );
    assert_eq!(again.focused_surface, Some(FocusedSurface::Composer));
}

#[gpui_kit::test]
fn restored_selection_never_lands_on_another_thread(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let drafts = dir.path().join("drafts.json");
    let (mut saved, _) = save_composer_session(cx, &path, &drafts, 1..6);
    // The saved thread is gone on the next start: the newest thread opens instead.
    saved.selected_thread_id = Some("thread-deleted".to_owned());
    if let Some(selection) = &mut saved.composer_selection {
        selection.thread_id = "thread-deleted".to_owned();
    }

    let (window, app) = mount_live(cx, saved, path, drafts, |_, _, _| {});
    render(cx, window);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout.selected_thread_id.as_deref(),
            Some("thread-00")
        );
    });
    assert_eq!(draft_text(cx, &app), FALLBACK_DRAFT);
    assert_ne!(
        composer_selection(cx, &app),
        1..6,
        "the fallback thread keeps its own caret, not the saved selection"
    );
}

#[gpui_kit::test]
fn an_early_flush_before_sync_keeps_the_saved_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let drafts = dir.path().join("drafts.json");
    let (saved, _) = save_composer_session(cx, &path, &drafts, 7..13);

    // The fixture's empty draft is on screen while Orbit may still connect.
    let (window, app) = mount_awaiting_orbit(cx, saved.clone(), path.clone(), drafts);
    flush(cx, window, &app);
    let again = SessionState::load_from(&path);
    assert_eq!(again.composer_selection, saved.composer_selection);
    assert_eq!(again.sidebar_scroll_y, saved.sidebar_scroll_y);
    assert_eq!(again.focused_surface, saved.focused_surface);
}

#[gpui_kit::test]
fn navigation_or_another_environment_cancels_the_saved_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let drafts = dir.path().join("drafts.json");
    let (saved, _) = save_composer_session(cx, &path, &drafts, 7..13);

    // The user opens another thread before sync, then the saved one: no stale selection.
    let (window, app) = mount_live(
        cx,
        saved.clone(),
        path.clone(),
        drafts.clone(),
        |app, _, cx| {
            app.select_thread("thread-07", cx);
        },
    );
    render(cx, window);
    open_thread(cx, window, &app, "thread-05");
    assert_eq!(draft_text(cx, &app), DRAFT);
    assert_ne!(composer_selection(cx, &app), 7..13, "not resurrected");

    // The same thread id on another environment is another thread.
    let mut elsewhere = saved;
    if let Some(selection) = &mut elsewhere.composer_selection {
        selection.environment = "https://elsewhere.example".to_owned();
    }
    let (window, app) = mount_live(cx, elsewhere, path, drafts, |_, _, _| {});
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-05".to_owned(), long_thread("thread-05"), cx);
        });
    });
    render(cx, window);
    assert_eq!(draft_text(cx, &app), DRAFT);
    assert_ne!(composer_selection(cx, &app), 7..13, "environment mismatch");
    assert!(
        composer_focused(cx, window, &app),
        "the focus still restores"
    );
}

#[gpui_kit::test]
fn scrolling_or_focusing_before_sync_wins_over_the_saved_view(cx: &mut TestAppContext) {
    use gpui_kit::Focusable as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let drafts = dir.path().join("drafts.json");
    let (saved, _) = save_composer_session(cx, &path, &drafts, 7..13);

    let (window, app) = mount_live(cx, saved, path.clone(), drafts, |app, window, cx| {
        let scroll = app.sidebar_tree.scroll();
        scroll.set_offset(gpui_kit::point(px(0.0), px(-40.0)));
        let search = app.sidebar_search_input.focus_handle(cx);
        window.focus(&search, cx);
    });
    render(cx, window);
    let (offset, search_focused, composer) = cx
        .update_window(window, |_, window, cx| {
            let app = app.read(cx);
            (
                f32::from(app.sidebar_tree.scroll().offset().y),
                app.sidebar_search_input.focus_handle(cx).is_focused(window),
                app.chat.read(cx).spike_input_focused(window, cx),
            )
        })
        .expect("read view");
    assert_eq!(offset, -40.0, "the user's scroll is kept");
    assert!(search_focused && !composer, "the user's focus is kept");
    flush(cx, window, &app);
    let again = SessionState::load_from(&path);
    assert_eq!(again.sidebar_scroll_y, Some(-40.0));
    assert_eq!(again.focused_surface, None, "the search field is not saved");
}

/// The new copy of an update handover started on `thread-05` with `stale draft` and a parked
/// anchor in `thread-12`; the outgoing app then wrote `final draft` and sent GO.
fn handover_guest(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
) -> (AnyWindowHandle, Entity<ConnMacApp>, PathBuf) {
    let path = dir.join("session_state.json");
    let drafts = dir.join("drafts.json");
    let session = SessionState {
        selected_thread_id: Some("thread-05".to_owned()),
        reading_positions: vec![SavedReadingPosition {
            environment: String::new(),
            thread_id: "thread-12".to_owned(),
            item: "u-5".to_owned(),
            offset_px: 4.0,
        }],
        ..SessionState::default()
    };
    write_thread_draft(&drafts, "stale draft");
    let (window, app) = mount_with_session(cx, session, Some(path));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_drafts_path_for_test(drafts.clone());
            app.restore_saved_drafts_for_test(cx);
            deliver_many_threads(app, cx);
            app.set_thread_for_test("thread-05".to_owned(), long_thread("thread-05"), cx);
        });
    });
    render(cx, window);
    (window, app, drafts)
}

fn write_thread_draft(path: &std::path::Path, text: &str) {
    let file = json!({
        "version": 1,
        "drafts": [],
        "slots": [],
        "threads": [["thread-05", { "text": text, "attachments": [] }]],
    });
    std::fs::write(path, file.to_string()).expect("write drafts");
}

fn go_take_over(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    go: &crate::handover::Go,
) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.take_over(Some(go), window, cx));
    })
    .expect("take over");
    render(cx, window);
}

#[gpui_kit::test]
fn a_handover_takes_the_outgoing_apps_last_view_of_the_same_thread(cx: &mut TestAppContext) {
    let _state = crate::handover::TestHandover::incoming();
    let dir = tempfile::tempdir().expect("tempdir");
    let (window, app, drafts) = handover_guest(cx, dir.path());
    assert_eq!(draft_text(cx, &app), "stale draft");
    assert_eq!(
        reading_position(cx, &app),
        None,
        "the guest opened at the bottom"
    );

    // During the warm-up the user edited the draft, scrolled up, selected and focused.
    write_thread_draft(&drafts, "final draft");
    let go = crate::handover::Go {
        selected_thread_id: Some("thread-05".to_owned()),
        reading_positions: vec![SavedReadingPosition {
            environment: String::new(),
            thread_id: "thread-05".to_owned(),
            item: "u-3".to_owned(),
            offset_px: 6.0,
        }],
        sidebar_scroll_y: Some(-100.0),
        composer_selection: Some(SavedSelection {
            environment: String::new(),
            thread_id: "thread-05".to_owned(),
            start: 0,
            end: 5,
        }),
        focused_surface: Some(FocusedSurface::Composer),
        ..crate::handover::Go::default()
    };
    go_take_over(cx, window, &app, &go);
    assert_eq!(
        draft_text(cx, &app),
        "final draft",
        "the live draft is replaced"
    );
    assert_eq!(composer_selection(cx, &app), 0..5);
    assert!(composer_focused(cx, window, &app));
    let scroll = cx.read(|cx| f32::from(app.read(cx).sidebar_tree.scroll().offset().y));
    assert!((scroll + 100.0).abs() < 0.5, "sidebar scroll {scroll}");
    assert_eq!(
        reading_position(cx, &app).map(|position| position.item),
        Some("u-3".to_owned()),
        "the shown thread moves to GO's reading position"
    );

    // GO left thread-12 out (read back to the bottom): its stale anchor is gone.
    open_thread(cx, window, &app, "thread-12");
    assert_eq!(reading_position(cx, &app), None);
}

#[gpui_kit::test]
fn a_handover_switches_to_the_outgoing_apps_thread_and_clears_its_draft(cx: &mut TestAppContext) {
    let _state = crate::handover::TestHandover::incoming();
    let dir = tempfile::tempdir().expect("tempdir");
    let (window, app, drafts) = handover_guest(cx, dir.path());
    // The user emptied thread-05's draft and moved to thread-09.
    std::fs::write(
        &drafts,
        json!({ "version": 1, "drafts": [], "slots": [], "threads": [] }).to_string(),
    )
    .expect("write drafts");
    let go = crate::handover::Go {
        selected_thread_id: Some("thread-09".to_owned()),
        ..crate::handover::Go::default()
    };
    go_take_over(cx, window, &app, &go);
    assert_eq!(
        cx.read(|cx| app.read(cx).layout.selected_thread_id.clone()),
        Some("thread-09".to_owned())
    );
    open_thread(cx, window, &app, "thread-05");
    assert_eq!(draft_text(cx, &app), "", "the emptied draft stays empty");
}

#[gpui_kit::test]
fn a_handover_to_a_thread_not_listed_yet_still_replaces_the_live_draft(cx: &mut TestAppContext) {
    let _state = crate::handover::TestHandover::incoming();
    let dir = tempfile::tempdir().expect("tempdir");
    let (window, app, drafts) = handover_guest(cx, dir.path());
    write_thread_draft(&drafts, "final draft");
    let go = crate::handover::Go {
        selected_thread_id: Some("thread-later".to_owned()),
        ..crate::handover::Go::default()
    };
    go_take_over(cx, window, &app, &go);
    assert_eq!(draft_text(cx, &app), "final draft");
}

/// An update restart leaves the browser host running for the updated Conn; every other
/// quit shuts it down.
#[gpui_kit::test]
fn host_quit_mode_is_shutdown_by_default_and_detach_for_an_update_restart(cx: &mut TestAppContext) {
    use crate::runtime_warmup::HostQuitMode;
    let session_dir = tempfile::tempdir().expect("tempdir");
    let (window, app) = mount_with_session(
        cx,
        SessionState::default(),
        Some(session_dir.path().join("session_state.json")),
    );
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).host_quit_mode(),
            HostQuitMode::Shutdown,
            "an explicit quit (Cmd+Q, the Quit menu, the last window) shuts the host down"
        );
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(
                Some(AvailableUpdate {
                    install_path: PathBuf::from("/Applications/Conn.app"),
                    new_commit: "c".repeat(40),
                    new_short_version: None,
                    new_bundle_version: None,
                }),
                cx,
            );
        });
    });
    super::session::RELAUNCH_SUCCEEDS.with(|ok| ok.set(true));
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.restart_for_update(window, cx));
    })
    .expect("window");
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).host_quit_mode(),
            HostQuitMode::Detach,
            "the updated Conn reattaches to the host"
        );
    });
}

/// The one-time relaunch from `Commander.app` into `Conn.app`: the renamed app cannot authenticate
/// to this one's host, which would otherwise keep the browser profile locked.
#[gpui_kit::test]
fn an_update_across_the_rename_shuts_the_host_down(cx: &mut TestAppContext) {
    use crate::runtime_warmup::HostQuitMode;
    let session_dir = tempfile::tempdir().expect("tempdir");
    let (window, app) = mount_with_session(
        cx,
        SessionState::default(),
        Some(session_dir.path().join("session_state.json")),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_running_bundle_for_test(Some(crate::update_check::RunningBundle {
                install_path: PathBuf::from("/Applications/Commander.app"),
                running_commit: "a".repeat(40),
                running_bundle_identifier: Some("com.nckrtl.conn".to_owned()),
                running_short_version: None,
            }));
            app.set_available_update_for_test(
                Some(AvailableUpdate {
                    install_path: PathBuf::from("/Applications/Conn.app"),
                    new_commit: "c".repeat(40),
                    new_short_version: None,
                    new_bundle_version: None,
                }),
                cx,
            );
        });
    });
    super::session::RELAUNCH_SUCCEEDS.with(|ok| ok.set(true));
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.restart_for_update(window, cx));
    })
    .expect("window");
    cx.update(|cx| {
        assert_eq!(app.read(cx).host_quit_mode(), HostQuitMode::Shutdown);
    });
}

#[gpui_kit::test]
fn host_quit_mode_returns_to_shutdown_when_the_update_relaunch_fails(cx: &mut TestAppContext) {
    use crate::runtime_warmup::HostQuitMode;
    let session_dir = tempfile::tempdir().expect("tempdir");
    let (window, app) = mount_with_session(
        cx,
        SessionState::default(),
        Some(session_dir.path().join("session_state.json")),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(
                Some(AvailableUpdate {
                    install_path: PathBuf::from("/Applications/Conn.app"),
                    new_commit: "d".repeat(40),
                    new_short_version: None,
                    new_bundle_version: None,
                }),
                cx,
            );
        });
    });
    super::session::RELAUNCH_SUCCEEDS.with(|ok| ok.set(false));
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.restart_for_update(window, cx));
    })
    .expect("window");
    super::session::RELAUNCH_SUCCEEDS.with(|ok| ok.set(true));
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).host_quit_mode(),
            HostQuitMode::Shutdown,
            "no relaunch: a later quit is an explicit one"
        );
    });
}

#[gpui_kit::test]
fn host_quit_mode_follows_how_a_handover_ends(cx: &mut TestAppContext) {
    use crate::runtime_warmup::HostQuitMode;
    let (_window, app) = mount_with_session(cx, SessionState::default(), None);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            // A completed handover: the new copy reattaches.
            app.quit_with_host(HostQuitMode::Detach, cx);
            assert_eq!(app.host_quit_mode(), HostQuitMode::Detach);
            // A cancelled or refused one: this copy quits explicitly.
            app.quit_with_host(HostQuitMode::Shutdown, cx);
            assert_eq!(app.host_quit_mode(), HostQuitMode::Shutdown);
        });
    });
}

/// A link to a pretend panel service that records how it was let go: `detach` when its
/// connection is closed without `ShutdownService`, `shutdown` when it was asked to stop and
/// waited for.
struct QuitLink(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);

/// The pretend connection both halves and the control share.
#[derive(Default)]
struct QuitWire {
    closed: std::sync::atomic::AtomicBool,
    asked_to_stop: std::sync::atomic::AtomicBool,
    reported: std::sync::atomic::AtomicBool,
}

struct QuitReader(std::sync::Arc<QuitWire>);

impl conn_panel_browser::panel_service::LinkReader for QuitReader {
    fn recv(
        &mut self,
    ) -> Result<
        conn_panel_browser::panel_service::ServiceToShell,
        conn_panel_browser::panel_service::LinkError,
    > {
        use std::sync::atomic::Ordering;
        loop {
            if self.0.closed.load(Ordering::Acquire) {
                return Err(conn_panel_browser::panel_service::LinkError::new(
                    conn_panel_browser::panel_service::LinkErrorKind::Disconnected,
                    "closed",
                ));
            }
            // The service answers `ShutdownService` once.
            if self.0.asked_to_stop.load(Ordering::Acquire)
                && !self.0.reported.swap(true, Ordering::AcqRel)
            {
                return Ok(conn_panel_browser::panel_service::ServiceToShell::ServiceExiting);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

struct QuitWriter(std::sync::Arc<QuitWire>);

impl conn_panel_browser::panel_service::LinkWriter for QuitWriter {
    fn send(
        &mut self,
        command: &conn_panel_browser::panel_service::ShellToService,
    ) -> Result<(), conn_panel_browser::panel_service::LinkError> {
        if *command == conn_panel_browser::panel_service::ShellToService::ShutdownService {
            self.0
                .asked_to_stop
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }
}

struct QuitControl {
    wire: std::sync::Arc<QuitWire>,
    log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl conn_panel_browser::panel_service::LinkControl for QuitControl {
    fn disconnect(&self) {
        use std::sync::atomic::Ordering;
        if !self.wire.closed.swap(true, Ordering::AcqRel)
            && !self.wire.asked_to_stop.load(Ordering::Acquire)
        {
            self.log.lock().expect("log").push("detach");
        }
    }

    fn wait_exit(&self) {
        self.disconnect();
        self.log.lock().expect("log").push("shutdown");
    }
}

impl conn_panel_browser::panel_service::ServiceLink for QuitLink {
    fn service_pid(&self) -> u32 {
        1
    }

    fn split(
        self: Box<Self>,
    ) -> Result<
        conn_panel_browser::panel_service::LinkHalves,
        conn_panel_browser::panel_service::LinkError,
    > {
        let wire = std::sync::Arc::new(QuitWire::default());
        Ok(conn_panel_browser::panel_service::LinkHalves {
            reader: Box::new(QuitReader(std::sync::Arc::clone(&wire))),
            writer: Box::new(QuitWriter(std::sync::Arc::clone(&wire))),
            control: Box::new(QuitControl { wire, log: self.0 }),
        })
    }

    fn detach(self: Box<Self>) {
        self.0.lock().expect("log").push("detach");
    }

    fn shutdown(self: Box<Self>) {
        self.0.lock().expect("log").push("shutdown");
    }
}

/// A connector that counts its starts.
struct QuitConnector {
    starts: std::sync::atomic::AtomicUsize,
    log: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl conn_panel_browser::panel_service::Connector for QuitConnector {
    fn connect_or_start(
        &self,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Box<dyn conn_panel_browser::panel_service::ServiceLink>, String> {
        self.starts
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(Box::new(QuitLink(std::sync::Arc::clone(&self.log))))
    }

    fn connect_existing(
        &self,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Box<dyn conn_panel_browser::panel_service::ServiceLink>>, String> {
        Ok(None)
    }
}

fn quit_runtime() -> (
    &'static conn_panel_browser::panel_service::PanelServiceRuntime,
    std::sync::Arc<QuitConnector>,
) {
    let runtime: &'static conn_panel_browser::panel_service::PanelServiceRuntime = Box::leak(
        Box::new(conn_panel_browser::panel_service::PanelServiceRuntime::new()),
    );
    let connector = std::sync::Arc::new(QuitConnector {
        starts: std::sync::atomic::AtomicUsize::new(0),
        log: std::sync::Arc::default(),
    });
    runtime.set_connector(connector.clone());
    (runtime, connector)
}

/// The quit mode leaves the panel service beside the CEF host: an update restart or completed
/// handover detaches, every other quit shuts it down, and a Conn that never started one
/// starts none to quit it.
#[test]
fn host_quit_mode_detaches_or_shuts_down_the_panel_service_only_when_started() {
    use crate::runtime_warmup::HostQuitMode;
    for mode in [HostQuitMode::Shutdown, HostQuitMode::Detach] {
        let (runtime, connector) = quit_runtime();
        mode.apply_to(runtime);
        assert_eq!(
            connector.starts.load(std::sync::atomic::Ordering::Acquire),
            0,
            "{mode:?}: quitting without a bridge panel starts nothing"
        );
        assert!(connector.log.lock().expect("log").is_empty());
        assert!(!runtime.started());
    }
    for (mode, expected) in [
        (HostQuitMode::Shutdown, "shutdown"),
        (HostQuitMode::Detach, "detach"),
    ] {
        let (runtime, connector) = quit_runtime();
        runtime.request();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !runtime.is_running() {
            assert!(std::time::Instant::now() < deadline, "never connected");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        mode.apply_to(runtime);
        assert_eq!(
            connector.log.lock().expect("log").as_slice(),
            [expected],
            "{mode:?}"
        );
    }
}
