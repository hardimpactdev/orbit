//! Sidebar tests: filters, Orbit filing, drops, row drags, the settled shelf and message search.

use conn_contract::from_json;
use conn_state::ShellState;
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MouseButton, Point, TestAppContext, px};
use serde_json::json;

use crate::app::ConnMacApp;

use super::{
    ThreadSeedSpec, center_by_label, click_row, drag_row, focus_sidebar_row, has_label,
    kitchen_sink_shell, kitchen_sink_thread, labelled, make_thread_shell, mount_app,
    mount_kitchen_sink, open_thread, press, release, render_twice, row_center, search_for,
    sidebar_rows, two_project_shell,
};

/// Whether the last frame painted a row's shape at `bounds` in `fill`.
fn row_shape(
    window: &gpui_kit::Window,
    bounds: gpui_kit::Bounds<gpui_kit::Pixels>,
    fill: gpui_kit::Hsla,
) -> bool {
    let scale = window.scale_factor();
    window.painted_quads().into_iter().any(|quad| {
        quad.bounds == bounds.scale(scale)
            && quad.background == fill.into()
            && quad.corner_radii == gpui_kit::Corners::all(px(10.0)).scale(scale)
    })
}

#[gpui_kit::test]
fn search_and_pinned_divider_match_the_sidebar_spacing(cx: &mut TestAppContext) {
    use gpui_kit::size;
    use gpui_kit::test::TestQueryExt as _;

    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    shell.projects = two_project_shell().projects;
    shell.threads.retain(|t| {
        matches!(
            t.id.as_str(),
            "ios-cache" | "cache" | "schema" | "review" | "grandchild" | "active-cache" | "idle"
        )
    });
    for t in &mut shell.threads {
        if matches!(t.id.as_str(), "active-cache" | "idle") {
            t.project_id = "proj-other".into();
        }
    }
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    for width in [conn_state::SIDEBAR_MIN_WIDTH, conn_state::SIDEBAR_MAX_WIDTH] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_thread("schema", cx);
                app.set_sidebar_width_for_test(width, cx);
            })
        });
        render_twice(cx, window);
        cx.update_window(window, |_, window, cx| {
            let tokens = app.read(cx).tokens_for_test().clone();
            let by_label =
                |window: &gpui_kit::Window, label: &str| window.find_by_label(label).bounds();
            let search = window.find("sidebar-search").bounds();
            let tools = window.find("sidebar-tools").bounds();
            let new_thread = window.find("sidebar-new-thread").bounds();
            let list = window.find("sidebar-thread-scroll").bounds();

            // The bar: 28px containers, 4px from the painted card's edges and from each other.
            let scale = window.scale_factor();
            let card = window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.background
                        == crate::theme::hsla(conn_ui::chrome::card_fill(&tokens)).into()
                        && quad.corner_radii == gpui_kit::Corners::all(px(14.0)).scale(scale)
                })
                .map(|quad| quad.bounds)
                .min_by(|a, b| a.left().partial_cmp(&b.left()).expect("a position"))
                .expect("the list's card is painted");
            let inset = px(4.0).scale(scale);
            assert_eq!(card.right(), px(width).scale(scale), "the list's own card");
            assert_eq!(search.left().scale(scale) - card.left(), inset);
            assert_eq!(search.top().scale(scale) - card.top(), inset);
            assert_eq!(card.right() - tools.right().scale(scale), inset);
            assert_eq!(card.bottom() - list.bottom().scale(scale), inset);
            assert_eq!(tools.left() - search.right(), px(4.0));
            assert_eq!(
                (search.size.height, tools.size.height),
                (px(28.0), px(28.0))
            );
            assert_eq!(new_thread.size, size(px(24.0), px(24.0)));
            assert_eq!(new_thread.center().y, tools.center().y);
            assert_eq!(list.top() - search.bottom(), px(4.0));

            // Every row is 36px and as wide as the containers.
            let first = by_label(window, "Build Conn Server thread cache");
            let child = by_label(window, "Write the cache schema migration");
            let last_child = by_label(window, "Review cache invalidation");
            let last_pinned = by_label(window, "iOS offline cache, foreground sync");
            let first_active = by_label(window, "GPUI offline cache production pass");
            let unpinned = by_label(window, "Idle thread");
            for row in [
                first,
                child,
                last_child,
                last_pinned,
                first_active,
                unpinned,
            ] {
                assert_eq!(row.size.height, px(36.0));
                assert_eq!((row.left(), row.right()), (search.left(), tools.right()));
                assert_eq!(row.left().scale(scale) - card.left(), inset);
                assert_eq!(card.right() - row.right().scale(scale), inset);
            }
            assert_eq!(first.top() - search.bottom(), px(16.0));
            assert_eq!(child.top() - first.bottom(), px(2.0));
            assert_eq!(last_child.top() - child.bottom(), px(2.0));
            assert_eq!(last_pinned.top() - last_child.bottom(), px(6.0));
            assert_eq!(unpinned.top() - first_active.bottom(), px(6.0));

            // Marks under the search's icon, titles under its text, pins under New thread.
            let (icon_center, text) = (search.left() + px(17.5), search.left() + px(31.0));
            for id in ["cache", "ios-cache", "active-cache", "idle"] {
                let mark = by_label(window, &format!("Thread mark: {id}"));
                let title = by_label(window, &format!("Thread title: {id}"));
                assert_eq!(mark.center().x, icon_center, "{id}");
                assert_eq!(title.left(), text, "{id}");
            }
            for id in ["schema", "review"] {
                let mark = by_label(window, &format!("Thread mark: {id}"));
                assert_eq!(mark.left(), text, "{id} stands under its thread's title");
            }
            let pins = window.find_all_by_label("Unpin thread");
            assert_eq!(pins.len(), 2, "only pinned rows have a pin");
            for pin in pins {
                assert_eq!(pin.bounds().center().x, new_thread.center().x);
            }

            // The selected agent and the hovered thread have the row's shape.
            window.pointer_move(unpinned.center(), None, cx);
            window.render_frame(cx);
            assert_eq!(
                by_label(window, "Idle thread"),
                unpinned,
                "hover moves nothing"
            );
            assert!(row_shape(
                window,
                child,
                conn_ui::chrome::selected_fill(&tokens)
            ));
            assert!(row_shape(
                window,
                unpinned,
                conn_ui::chrome::hover_fill(&tokens)
            ));

            let line_size = size(first.size.width - px(19.0), px(1.0)).scale(scale);
            let line = window
                .painted_quads()
                .into_iter()
                .find(|q| {
                    q.bounds.size == line_size
                        && q.background == conn_ui::chrome::bar_line(&tokens).into()
                })
                .expect("a solid 1px divider as wide as what is in the rows")
                .bounds;
            assert_eq!(line.left(), (first.left() + px(9.5)).scale(scale));
            assert_eq!(
                line.top() - last_pinned.bottom().scale(scale),
                px(16.0).scale(scale)
            );
            assert_eq!(
                first_active.top().scale(scale) - line.bottom(),
                px(16.0).scale(scale)
            );
        })
        .expect("the window is open");
    }

    for (project, visible_row) in [
        ("proj-parity", "Write the cache schema migration"),
        ("proj-other", "GPUI offline cache production pass"),
    ] {
        cx.update(|cx| app.update(cx, |app, cx| app.select_workspace(Some(project.into()), cx)));
        render_twice(cx, window);
        cx.update_window(window, |_, window, _| {
            assert!(window.find_by_label(visible_row).visible());
            assert!(window.find_all("pinned-divider").is_empty());
        })
        .expect("the window is open");
    }
}

#[gpui_kit::test]
fn opening_a_thread_the_project_filter_hides_widens_the_filter(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.select_workspace(Some("proj-other".to_owned()), cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
        Some("proj-other".to_owned())
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| app.select_thread("thread-failed", cx));
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
        None,
        "the thread's project is not in the filter, so the filter shows every project"
    );
    assert!(
        labelled(cx, window, "Failed thread card"),
        "and the thread's row is there"
    );
}

/// A Hub `project-sync` snapshot covering `environment`, with `projects` as
/// `(id, slug, name, icon)` and `filings` as `(thread, project)`.
pub(super) fn project_sync_json(
    environment: &str,
    projects: &[(i64, &str, &str, serde_json::Value)],
    filings: &[(&str, i64)],
) -> serde_json::Value {
    json!({"data": {
        "environments": [environment],
        "projects": projects.iter().map(|(id, slug, name, icon)| json!({
            "id": id, "slug": slug, "name": name, "icon": icon, "icon_revision": if icon.is_null() { 0 } else { 1 },
        })).collect::<Vec<_>>(),
        "filings": filings.iter().map(|(thread, project)| json!({
            "environment_id": environment, "thread_id": thread, "project_id": project,
            "updated_at": "2026-12-18T09:00:00Z",
        })).collect::<Vec<_>>(),
        "limits": {"projects": 500, "filings": 5000},
    }})
}

fn sync_hub(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    cx.update(|cx| app.update(cx, |app, cx| app.run_project_sync_for_test(cx)));
    render_twice(cx, window);
}

fn sidebar_key(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, id: &str) -> String {
    cx.read(|cx| {
        let shell = app.read(cx).shell();
        shell
            .project_key(shell.find_thread(id).expect("thread"))
            .into_owned()
    })
}

#[gpui_kit::test]
fn orbit_filing_filters_the_original_thread_and_tracks_refiling(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = two_project_shell();
    let id = "thread-failed";
    // Conn Server's legacy metadata files the thread under 40: stale once the Hub covers it.
    let thread = shell
        .threads
        .iter_mut()
        .find(|t| t.id == id)
        .expect("thread");
    thread.orbit_project = Some(Some(conn_contract::OrbitProjectRef {
        id: 40,
        slug: "stale".to_owned(),
    }));
    let original = thread.project_id.clone();
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    let env = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.install_project_sync_for_test(std::sync::Arc::clone(&hub));
        });
    });
    assert_eq!(
        sidebar_key(cx, &app, id),
        "orbit-project:40",
        "no snapshot yet: Conn Server's metadata is all there is"
    );

    let workspace = conn_desktop::orbit::OrbitWorkspace {
        id: "machines".to_owned(),
        name: "Machines".to_owned(),
        color: "#000".to_owned(),
        icon: None,
        image: None,
        project_refs: vec![],
        project_keys: vec!["mini".to_owned()],
    };
    let projects = [
        (
            85,
            "mini",
            "Mac mini",
            json!({"kind": "emoji", "emoji": "🖥"}),
        ),
        (84, "nick", "", serde_json::Value::Null),
    ];
    for (project_id, slug, label) in [(85, "mini", "Mac mini"), (84, "nick", "nick")] {
        hub.push_json(&project_sync_json(&env, &projects, &[(id, project_id)]));
        sync_hub(cx, window, &app);
        assert_eq!(
            sidebar_key(cx, &app, id),
            format!("orbit-project:{project_id}")
        );
        let in_workspace = cx.read(|cx| {
            let shell = app.read(cx).shell();
            crate::sidebar::thread_list::thread_in_scope(
                shell,
                std::slice::from_ref(&workspace),
                Some("machines"),
                shell.find_thread(id).expect("thread"),
            )
        });
        assert_eq!(in_workspace, slug == "mini");
        if slug == "nick" {
            assert!(
                !labelled(cx, window, "Failed thread card"),
                "reassigned away from the open Mac mini scope"
            );
        }
        click_row(cx, window, "Filter by project", MouseButton::Left);
        click_row(cx, window, &format!("Filter by {label}"), MouseButton::Left);
        assert!(labelled(cx, window, "Failed thread card"));
        click_row(cx, window, "Failed thread card", MouseButton::Left);
        assert_eq!(open_thread(cx, &app).as_deref(), Some(id));
        assert_eq!(
            cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
            Some(conn_state::orbit_filing_key(project_id))
        );
    }

    // A failed refresh keeps the last valid snapshot.
    hub.push(Err(conn_desktop::orbit::HubError::Network(
        "down".to_owned(),
    )));
    sync_hub(cx, window, &app);
    assert_eq!(sidebar_key(cx, &app, id), "orbit-project:84");
    assert!(labelled(cx, window, "Failed thread card"));

    // Unfiled by the Hub: Conn Server's stale 40 never comes back.
    hub.push_json(&project_sync_json(&env, &projects, &[]));
    sync_hub(cx, window, &app);
    let changes = cx
        .read(|cx| app.read(cx).project_sync_changes_for_test())
        .expect("applied");
    assert_eq!(changes.unfiled.len(), 1, "{changes:?}");
    assert_eq!(sidebar_key(cx, &app, id), original);
    assert!(!labelled(cx, window, "Failed thread card"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_workspace(Some(original.clone()), cx)
        })
    });
    render_twice(cx, window);
    assert!(labelled(cx, window, "Failed thread card"));

    // A new Hub identity drops the old snapshot: the environment is no longer covered.
    cx.update(|cx| app.update(cx, |app, cx| app.finish_identity_for_test(1, cx)));
    cx.update(|cx| app.update(cx, |app, cx| app.finish_identity_for_test(2, cx)));
    assert_eq!(sidebar_key(cx, &app, id), "orbit-project:40");
}

#[gpui_kit::test]
fn orbit_filing_hub_icons_names_and_removed_projects_reach_the_filter_menu(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(two_project_shell(), cx)));
    let env = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.install_project_sync_for_test(std::sync::Arc::clone(&hub));
        });
    });
    let id = "thread-failed";
    let lucide = json!({"kind": "lucide", "name": "rocket", "color": "teal"});
    // Project 90's only filing is an older settled thread the client never read.
    hub.push_json(&project_sync_json(
        &env,
        &[
            (85, "mini", "Mac mini", lucide),
            (90, "archive", "Archive", serde_json::Value::Null),
        ],
        &[(id, 85), ("older-only", 90)],
    ));
    sync_hub(cx, window, &app);
    let icon = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            app.read(cx)
                .shell()
                .hub_filings()
                .and_then(|hub| hub.project(85))
                .and_then(|p| p.icon.clone())
        })
    };
    assert_eq!(
        icon(cx),
        Some(conn_state::HubProjectIcon::Lucide {
            name: "rocket".to_owned(),
            color: conn_contract::ProjectIconColor::Teal,
        })
    );
    click_row(cx, window, "Filter by project", MouseButton::Left);
    assert!(labelled(cx, window, "Filter by Mac mini"));
    assert!(
        labelled(cx, window, "Filter by Archive"),
        "a Project with only older filings is offered"
    );
    click_row(cx, window, "Filter by project", MouseButton::Left);

    // Icon removed, Project 90 removed with its filing.
    hub.push_json(&project_sync_json(
        &env,
        &[(85, "mini", "Mac mini", serde_json::Value::Null)],
        &[(id, 85)],
    ));
    sync_hub(cx, window, &app);
    let changes = cx
        .read(|cx| app.read(cx).project_sync_changes_for_test())
        .expect("applied");
    assert_eq!(changes.removed_projects, [90]);
    assert_eq!(changes.icons.len(), 1);
    assert_eq!(icon(cx), None);
    click_row(cx, window, "Filter by project", MouseButton::Left);
    assert!(labelled(cx, window, "Filter by Mac mini"));
    assert!(!labelled(cx, window, "Filter by Archive"));
}

/// One Hub Project `mini` ("Mac mini", id 85) holding `thread-failed`, with `icon` confirmed at
/// `revision`.
fn icon_sync_json(env: &str, icon: serde_json::Value, revision: i64) -> serde_json::Value {
    let mut body = project_sync_json(
        env,
        &[(85, "mini", "Mac mini", icon)],
        &[("thread-failed", 85)],
    );
    body["data"]["projects"][0]["icon_revision"] = json!(revision);
    body
}

/// The Hub's answer to an icon write.
fn icon_written(icon: serde_json::Value, revision: i64) -> serde_json::Value {
    json!({"data": {"id": 85, "slug": "mini", "name": "Mac mini", "icon": icon, "icon_revision": revision}})
}

/// Mounts the app with the Hub's `icon` at `revision` applied live, and opens the icon editor
/// from the Mac mini row of the project filter menu.
fn open_icon_editor(
    cx: &mut TestAppContext,
    icon: serde_json::Value,
    revision: i64,
) -> (
    AnyWindowHandle,
    Entity<ConnMacApp>,
    std::sync::Arc<crate::app::project_sync_tests::ScriptedHub>,
    String,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(two_project_shell(), cx)));
    let env = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.install_project_sync_for_test(std::sync::Arc::clone(&hub));
        });
    });
    hub.push_json(&icon_sync_json(&env, icon, revision));
    sync_hub(cx, window, &app);
    click_row(cx, window, "Filter by project", MouseButton::Left);
    click_row(cx, window, "Edit icon for Mac mini", MouseButton::Left);
    assert!(
        labelled(cx, window, "Edit icon for Mac mini"),
        "the editor opened"
    );
    assert!(
        !labelled(cx, window, "Filter by Mac mini"),
        "the filter menu made way for it"
    );
    let (popover, viewport) = cx
        .update_window(window, |_, window, cx| {
            use gpui_kit::test::TestQueryExt as _;
            window.render_frame(cx);
            let popover = window.find_by_label("Edit icon for Mac mini").bounds();
            (popover, window.viewport_size())
        })
        .expect("the window is open");
    assert!(
        popover.origin.x >= px(0.0)
            && popover.origin.x + popover.size.width <= viewport.width
            && popover.origin.y + popover.size.height <= viewport.height,
        "the editor stays inside the window: {popover:?}"
    );
    (window, app, hub, env)
}

fn editor(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
) -> Option<crate::sidebar::project_icon_editor::ProjectIconEditor> {
    cx.read(|cx| app.read(cx).project_icon_editor().cloned())
}

fn hub_icon(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
) -> Option<conn_state::HubProjectIcon> {
    cx.read(|cx| {
        app.read(cx)
            .shell()
            .hub_filings()
            .and_then(|hub| hub.project(85))
            .and_then(|p| p.icon.clone())
    })
}

#[gpui_kit::test]
fn orbit_filing_icon_editor_saves_a_lucide_pick_against_the_live_revision_and_refreshes(
    cx: &mut TestAppContext,
) {
    let (window, app, hub, env) = open_icon_editor(cx, serde_json::Value::Null, 4);
    let opened = editor(cx, &app).expect("open");
    assert_eq!(
        opened.expected_revision,
        Some(4),
        "the live revision, never 0"
    );

    click_row(cx, window, "Icon rocket", MouseButton::Left);
    click_row(cx, window, "Color teal", MouseButton::Left);
    assert_eq!(
        editor(cx, &app).expect("open").preview(),
        conn_desktop::orbit::ProjectIconFace::Lucide {
            name: "rocket".to_owned(),
            color: conn_desktop::orbit::projects::ProjectIconColor::Teal,
        },
        "the preview draws the pick through the shared rules"
    );
    assert!(hub.writes().is_empty(), "picking never writes");

    let rocket = json!({"kind": "lucide", "name": "rocket", "color": "teal"});
    hub.push_write(200, &icon_written(rocket.clone(), 5));
    hub.push_json(&icon_sync_json(&env, rocket.clone(), 5));
    click_row(cx, window, "Save icon", MouseButton::Left);
    assert_eq!(
        hub.writes(),
        [(
            "/projects/mini".to_owned(),
            json!({"icon": rocket, "expected_icon_revision": 4})
        )]
    );
    assert_eq!(
        editor(cx, &app),
        None,
        "a confirmed write closes the editor"
    );
    assert!(!labelled(cx, window, "Edit icon for Mac mini"));
    assert_eq!(
        hub_icon(cx, &app),
        Some(conn_state::HubProjectIcon::Lucide {
            name: "rocket".to_owned(),
            color: conn_contract::ProjectIconColor::Teal,
        }),
        "the refreshed snapshot reaches every surface"
    );
    let revision = cx.read(|cx| {
        app.read(cx)
            .shell()
            .hub_filings()
            .and_then(|hub| hub.project(85))
            .and_then(|p| p.icon_revision)
    });
    assert_eq!(revision, Some(5));
}

#[gpui_kit::test]
fn orbit_filing_icon_editor_cancel_writes_nothing(cx: &mut TestAppContext) {
    let emoji = json!({"kind": "emoji", "emoji": "🖥"});
    let (window, app, hub, _) = open_icon_editor(cx, emoji, 2);
    click_row(cx, window, "Emoji tab", MouseButton::Left);
    click_row(cx, window, "Emoji 🚀", MouseButton::Left);
    click_row(cx, window, "Monogram tab", MouseButton::Left);
    click_row(cx, window, "Cancel icon edit", MouseButton::Left);
    assert_eq!(editor(cx, &app), None);
    assert!(hub.writes().is_empty(), "cancel never writes");
    assert_eq!(
        hub_icon(cx, &app),
        Some(conn_state::HubProjectIcon::Emoji("🖥".to_owned()))
    );

    // Save with nothing changed does nothing either.
    click_row(cx, window, "Filter by project", MouseButton::Left);
    click_row(cx, window, "Edit icon for Mac mini", MouseButton::Left);
    click_row(cx, window, "Save icon", MouseButton::Left);
    assert!(hub.writes().is_empty());
    assert!(editor(cx, &app).is_some());
}

#[gpui_kit::test]
fn orbit_filing_icon_editor_clear_sends_an_explicit_null_and_falls_back_to_the_monogram(
    cx: &mut TestAppContext,
) {
    let emoji = json!({"kind": "emoji", "emoji": "🖥"});
    let (window, app, hub, env) = open_icon_editor(cx, emoji, 2);
    click_row(cx, window, "Clear icon", MouseButton::Left);
    assert_eq!(
        editor(cx, &app).expect("open").preview(),
        conn_desktop::orbit::project_icon_face("Mac mini", "mini", None),
        "a cleared draft previews the label's monogram"
    );
    hub.push_write(200, &icon_written(serde_json::Value::Null, 3));
    hub.push_json(&icon_sync_json(&env, serde_json::Value::Null, 3));
    click_row(cx, window, "Save icon", MouseButton::Left);
    let writes = hub.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].1,
        json!({"icon": null, "expected_icon_revision": 2})
    );
    assert!(
        writes[0]
            .1
            .as_object()
            .is_some_and(|body| body.contains_key("icon")),
        "a clear names the icon as null"
    );
    assert_eq!(editor(cx, &app), None);
    assert_eq!(hub_icon(cx, &app), None);
}

#[gpui_kit::test]
fn orbit_filing_icon_editor_conflict_refreshes_from_the_hub_and_waits_for_a_deliberate_retry(
    cx: &mut TestAppContext,
) {
    use crate::sidebar::project_icon_editor::IconEditorStatus;

    let (window, app, hub, env) = open_icon_editor(cx, serde_json::Value::Null, 1);
    click_row(cx, window, "Emoji tab", MouseButton::Left);
    click_row(cx, window, "Emoji 🚀", MouseButton::Left);

    // Another client set 🔥 meanwhile: the Hub refuses revision 1.
    let theirs = json!({"kind": "emoji", "emoji": "🔥"});
    hub.push_write(
        409,
        &json!({"error": {
            "code": "project.icon_revision_conflict",
            "message": "the Project icon changed since revision 1",
            "details": {"icon_revision": 3},
        }}),
    );
    hub.push_json(&icon_sync_json(&env, theirs, 3));
    click_row(cx, window, "Save icon", MouseButton::Left);
    assert_eq!(
        hub.writes().len(),
        1,
        "a conflict is never resent on its own"
    );
    let refreshed = editor(cx, &app).expect("the editor stays open");
    assert_eq!(refreshed.status, IconEditorStatus::Refreshed);
    assert_eq!(
        refreshed.expected_revision,
        Some(3),
        "the Hub's refreshed revision"
    );
    assert_eq!(
        refreshed.draft,
        Some(conn_desktop::orbit::projects::OrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned()
        }),
        "the user's pick stays"
    );
    assert!(labelled(
        cx,
        window,
        "The icon changed in Orbit. Review it, then save again."
    ));
    assert_eq!(
        hub_icon(cx, &app),
        Some(conn_state::HubProjectIcon::Emoji("🔥".to_owned())),
        "the sidebar shows the Hub's current icon"
    );

    // The deliberate retry names the refreshed revision.
    let ours = json!({"kind": "emoji", "emoji": "🚀"});
    hub.push_write(200, &icon_written(ours.clone(), 4));
    hub.push_json(&icon_sync_json(&env, ours.clone(), 4));
    click_row(cx, window, "Save icon", MouseButton::Left);
    let writes = hub.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(
        writes[1].1,
        json!({"icon": ours, "expected_icon_revision": 3})
    );
    assert_eq!(editor(cx, &app), None);
    assert_eq!(
        hub_icon(cx, &app),
        Some(conn_state::HubProjectIcon::Emoji("🚀".to_owned()))
    );
}

#[gpui_kit::test]
fn files_dropped_on_a_thread_row_open_that_thread(cx: &mut TestAppContext) {
    let (window, app) = mount_kitchen_sink(cx);
    let file = std::env::temp_dir().join(format!("conn-row-drop-{}.png", std::process::id()));
    if let Err(err) = std::fs::write(&file, [0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        panic!("failed to write the dropped file: {err}");
    }
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.thread_files_dropped("thread-failed", vec![file.clone()], window, cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-failed"),
        "the drop opens the thread it landed on (the composer takes the files once it has a server)"
    );
    let _ = std::fs::remove_file(file);
}

#[gpui_kit::test]
fn the_thread_shortcuts_walk_an_open_subagent_in_place(cx: &mut TestAppContext) {
    let (window, app) = mount_kitchen_sink(cx);
    let mut shell = kitchen_sink_shell();
    let mut subagent = make_thread_shell(ThreadSeedSpec {
        id: "thread-subagent",
        project_id: "proj-parity",
        title: "Delegated subagent",
        status: "running",
        activity_run_status: Some("running"),
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    });
    subagent.lineage.parent_thread_id = Some("thread-waiting".to_owned());
    subagent.lineage.relationship_to_parent =
        Some(conn_contract::OrchestrationV2AppThreadLineageRelationshipToParent::Subagent);
    shell.threads.push(subagent);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("thread-subagent", cx);
        });
    });
    render_twice(cx, window);
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let child = order
        .iter()
        .position(|id| id == "thread-subagent")
        .expect("visible child");
    assert_eq!(&order[child - 1], "thread-waiting");
    press(cx, window, "cmd-shift-[");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-waiting"));
    press(cx, window, "cmd-shift-]");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-subagent"));
}

/// The kitchen sink with `count` older settled threads, newest first (`Older settled 00`...).
fn kitchen_sink_with_older_settled(count: usize) -> ShellState {
    let base = kitchen_sink_shell();
    let older: Vec<(String, String, String)> = (0..count)
        .map(|n| {
            (
                format!("old-{n:02}"),
                format!("Older settled {n:02}"),
                format!("2026-11-10T00:{:02}:00.000Z", 59 - n),
            )
        })
        .collect();
    let mut threads = base.threads.clone();
    for (id, title, at) in &older {
        threads.push(make_thread_shell(ThreadSeedSpec {
            id,
            project_id: "proj-parity",
            title,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: Some(at),
            pending_kind: None,
        }));
    }
    ShellState::from_parts(base.projects, threads, Vec::new(), Some(100))
}

#[gpui_kit::test]
fn the_settled_shelf_shows_ten_rows_and_its_footer_adds_a_page(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_with_older_settled(12), cx);
            app.toggle_settled_shelf(cx);
        });
    });
    render_twice(cx, window);
    let rows = sidebar_rows(cx, &app);
    assert!(rows.contains(&"old-08".to_owned()), "ten rows show");
    assert!(!rows.contains(&"old-09".to_owned()));
    assert!(
        rows.contains(&"shelf:settled:more".to_owned()),
        "the footer is a row the keyboard reaches"
    );
    // The list scrolls; what is below the fold is not on screen to be found.
    reveal_row(cx, window, &app, "shelf:settled:more");
    assert!(
        labelled(cx, window, "Settled (13)"),
        "the header counts every settled thread"
    );
    assert!(
        labelled(cx, window, "Show 3 more"),
        "the footer offers the rest"
    );

    click_row(cx, window, "Show 3 more", MouseButton::Left);
    let rows = sidebar_rows(cx, &app);
    assert!(rows.contains(&"old-11".to_owned()), "a page more shows");
    assert!(
        !rows.contains(&"shelf:settled:more".to_owned()),
        "and the footer is gone"
    );

    // Closing the shelf keeps the choice, and drops the rows and the footer.
    reveal_row(cx, window, &app, "shelf:settled");
    click_row(cx, window, "Settled (13)", MouseButton::Left);
    assert!(!sidebar_rows(cx, &app).contains(&"old-00".to_owned()));
}

fn reveal_row(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    key: &str,
) {
    cx.update(|cx| app.update(cx, |app, _| app.reveal_sidebar_row_for_test(key)));
    render_twice(cx, window);
}

#[gpui_kit::test]
fn enter_on_the_shelf_footer_shows_more_and_does_not_close_the_shelf(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_with_older_settled(12), cx);
            app.toggle_settled_shelf(cx);
        });
    });
    render_twice(cx, window);
    focus_sidebar_row(cx, window, &app, "shelf:settled:more");
    press(cx, window, "enter");
    assert!(
        sidebar_rows(cx, &app).contains(&"old-11".to_owned()),
        "a page more shows"
    );
    assert!(cx.read(|cx| app.read(cx).settled_shelf_open_for_test()));
}

#[gpui_kit::test]
fn dragging_a_row_over_pinned_pins_it_and_over_another_active_row_reorders(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let pinned = row_center(cx, window, "Pinned active thread");

    drag_row(cx, window, failed, pinned);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test()),
        Some(("thread-failed".to_owned(), Some(Section::Pinned))),
        "held over the pinned row it would land in Pinned"
    );
    assert!(
        labelled(cx, window, "Pinned") && labelled(cx, window, "Active"),
        "both sections show their labels while a row is held"
    );
    assert!(labelled(cx, window, "Pin"), "the held row wears the verb");
    release(cx, window, pinned);
    assert!(
        matches!(
            cx.read(|cx| app.read(cx).last_drop_for_test()),
            Some(DropPlan::Pin { .. })
        ),
        "the drop pins"
    );
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-selected"),
        "the click that ends a drag opens nothing"
    );
    assert!(cx.read(|cx| app.read(cx).held_row_for_test()).is_none());

    // Dropped on another active row, it takes that row's place among the active rows.
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let active: Vec<&String> = order
        .iter()
        .filter(|id| id.as_str() != "thread-pinned" && id.as_str() != "thread-settled-1")
        .collect();
    assert!(active.len() >= 3);
    let title = |id: &str| match id {
        "thread-failed" => "Failed thread card",
        "thread-selected" => "Selected kitchen-sink thread",
        "thread-waiting" => "Thread awaiting approval",
        _ => "Unselected background working thread",
    };
    let first = row_center(cx, window, title(active[0]));
    let last = row_center(cx, window, title(active[active.len() - 1]));
    drag_row(cx, window, first, last);
    release(cx, window, last);
    assert!(
        matches!(
            cx.read(|cx| app.read(cx).last_drop_for_test()),
            Some(DropPlan::MoveActive {
                unpin: false,
                unsettle: false,
                ..
            })
        ),
        "the drop reorders the active rows"
    );
}

/// The kitchen-sink shell with an Orbit task on its pinned thread and on two active ones, one of
/// them at a gate.
fn mount_task_owners(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_kitchen_sink(cx);
    let mut shell = kitchen_sink_shell();
    for thread in &mut shell.threads {
        let task = match thread.id.as_str() {
            "thread-pinned" => conn_contract::ThreadOrbitTask {
                pull_request_number: Some(42),
                ..crate::fixture::orbit_task("reviewing")
            },
            "thread-working-bg" => crate::fixture::orbit_task("implementing"),
            "thread-failed" => conn_contract::ThreadOrbitTask {
                gate: Some("merge".to_owned()),
                ..crate::fixture::orbit_task("reviewing")
            },
            _ => continue,
        };
        thread.orbit_tasks = Some(vec![task]);
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.allow_gestures_offline_for_test();
            app.set_shell(shell, cx);
        });
    });
    render_twice(cx, window);
    (window, app)
}

#[gpui_kit::test]
fn threads_that_own_orbit_tasks_stand_between_pinned_and_active_without_a_pill(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, app) = mount_task_owners(cx);
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let at = |id: &str| order.iter().position(|key| key == id);
    assert_eq!(at("thread-pinned"), Some(0), "order: {order:?}");
    assert!(
        at("thread-working-bg") < Some(3) && at("thread-failed") < Some(3),
        "the task owners follow the pinned thread (order: {order:?})"
    );
    assert!(at("thread-selected") >= Some(3) && at("thread-waiting") >= Some(3));
    let drawn: Vec<String> = sidebar_rows(cx, &app)
        .into_iter()
        .filter(|row| row.starts_with("thread-"))
        .collect();
    assert_eq!(drawn, order, "the walk follows what is drawn");

    for label in [
        // The quiet pinned thread shows its task.
        "Working: Pinned active thread",
        // The others keep their own badges, one with a task at a gate.
        "Working: Unselected background working thread",
        "Failed: Failed thread card",
    ] {
        assert!(labelled(cx, window, label), "missing {label}");
    }
    assert!(!labelled(cx, window, "Question: Failed thread card"));
    for label in [
        "Orbit task: Reviewing · PR #42",
        "Orbit task: Implementing",
        "Orbit task needs you: Gate",
    ] {
        assert!(!labelled(cx, window, label), "a pill: {label}");
    }
    cx.update_window(window, |_, window, _| {
        let heading = window.find("sidebar-tasks-heading").bounds();
        let row = |label: &str| window.find_by_label(label).bounds();
        assert!(row("Pinned active thread").bottom() <= heading.top());
        assert!(heading.bottom() <= row("Failed thread card").top());
        assert!(window.find_all("pinned-divider").is_empty());
        let line = window.find("tasks-divider").bounds();
        assert!(row("Unselected background working thread").bottom() <= line.top());
        assert!(line.bottom() <= row("Thread awaiting approval").top());
    })
    .expect("the window is open");

    // The last task goes: so does the section.
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    render_twice(cx, window);
    cx.update_window(window, |_, window, _| {
        assert!(window.find_all("sidebar-tasks-heading").is_empty());
        assert!(window.find_all("tasks-divider").is_empty());
        assert!(window.find("pinned-divider").visible());
    })
    .expect("the window is open");
}

/// A quiet thread's Orbit task shows on the top-right corner of the row's icon and nowhere else:
/// the title runs as far as on a row without a task. A goal keeps its place, and a settled row
/// draws no badge.
#[gpui_kit::test]
fn a_quiet_task_owner_shows_its_task_on_the_icon_and_nothing_at_the_rows_end(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestQueryExt as _;
    let (window, app) = mount_kitchen_sink(cx);
    let mut shell = kitchen_sink_shell();
    let project = shell.projects[0].id.clone();
    let task = |stage: &str| crate::fixture::orbit_task(stage);
    let owners = [
        ("own-none", "No task", None),
        (
            "own-gate",
            "At a gate",
            Some(conn_contract::ThreadOrbitTask {
                gate: Some("merge".to_owned()),
                ..task("reviewing")
            }),
        ),
        (
            "own-attention",
            "Needs attention",
            Some(conn_contract::ThreadOrbitTask {
                needs_attention: true,
                ..task("parked")
            }),
        ),
        ("own-failed", "Task failed", Some(task("failed"))),
        ("own-running", "Task running", Some(task("running"))),
        (
            "own-implementing",
            "Task implementing",
            Some(task("implementing")),
        ),
        ("own-queued", "Task queued", Some(task("queued"))),
        ("own-merged", "Task merged", Some(task("merged"))),
        ("own-goal", "Goal and task", Some(task("implementing"))),
        ("own-settled", "Settled owner", Some(task("implementing"))),
    ];
    shell.threads = owners
        .iter()
        .map(|(id, title, task)| {
            let mut thread = make_thread_shell(ThreadSeedSpec {
                id,
                project_id: &project,
                title,
                status: "completed",
                activity_run_status: None,
                pinned_at: None,
                settled_at: (*id == "own-settled").then_some("2026-11-22T11:00:00.000Z"),
                pending_kind: None,
            });
            thread.orbit_tasks = task.clone().map(|task| vec![task]);
            if *id == "own-goal" {
                thread.goal = Some(Some(
                    serde_json::from_value(json!({"objective": "Ship it", "status": "paused"}))
                        .expect("goal decodes"),
                ));
            }
            thread
        })
        .collect();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.toggle_settled_shelf(cx);
        });
    });
    render_twice(cx, window);

    cx.update_window(window, |_, window, cx| {
        let title_end = |window: &mut gpui_kit::Window, id: &str| {
            window
                .find_by_label(&format!("Thread title: {id}"))
                .bounds()
                .right()
        };
        let plain = title_end(window, "own-none");
        for (id, title, badge) in [
            ("own-gate", "At a gate", Some("Question")),
            ("own-attention", "Needs attention", Some("Question")),
            ("own-failed", "Task failed", Some("Failed")),
            ("own-running", "Task running", Some("Working")),
            ("own-implementing", "Task implementing", Some("Working")),
            ("own-queued", "Task queued", Some("Waiting")),
            ("own-merged", "Task merged", None),
            ("own-goal", "Goal and task", Some("Goal paused")),
        ] {
            for label in ["Question", "Failed", "Working", "Waiting", "Goal paused"] {
                assert_eq!(
                    has_label(window, cx, &format!("{label}: {title}")),
                    badge == Some(label),
                    "{title}: {label}"
                );
            }
            assert_eq!(title_end(window, id), plain, "{title}: its title is cut");
            if let Some(badge) = badge {
                let mark = window
                    .find_by_label(&format!("Thread mark: {id}"))
                    .bounds()
                    .center();
                let badge = window
                    .find_by_label(&format!("{badge}: {title}"))
                    .bounds()
                    .center();
                assert!(
                    badge.x > mark.x && badge.y < mark.y,
                    "{title}: the badge is at the icon's top right"
                );
            }
        }
    })
    .expect("the window is open");

    reveal_row(cx, window, &app, "own-settled");
    assert!(labelled(cx, window, "Thread mark: own-settled"));
    assert!(!labelled(cx, window, "Working: Settled owner"));
}

#[gpui_kit::test]
fn dragging_a_task_thread_orders_it_among_tasks_and_pins_it(cx: &mut TestAppContext) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    let (window, app) = mount_task_owners(cx);
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let first = if order[1] == "thread-failed" {
        "Failed thread card"
    } else {
        "Unselected background working thread"
    };

    // Held over the active rows, it stays in Tasks: it goes to the end of them.
    let from = row_center(cx, window, first);
    let over_active = row_center(cx, window, "Thread awaiting approval");
    drag_row(cx, window, from, over_active);
    cx.update_window(window, |_, window, _| {
        assert!(window.find("sidebar-drag-boundary-Tasks").visible());
        assert!(window.find("sidebar-drag-boundary-Active").visible());
    })
    .expect("both sections have their labels while a row is held");
    release(cx, window, over_active);
    let Some(DropPlan::MoveActive {
        order: dropped,
        unpin: false,
        unsettle: false,
        ..
    }) = cx.read(|cx| app.read(cx).last_drop_for_test())
    else {
        panic!("the drop reorders the task owners");
    };
    assert_eq!(
        dropped,
        [order[2].clone(), order[1].clone()],
        "only the task owners are ordered"
    );

    let from = row_center(cx, window, first);
    let pinned = row_center(cx, window, "Pinned active thread");
    drag_row(cx, window, from, pinned);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test())
            .and_then(|(_, target)| target),
        Some(Section::Pinned)
    );
    release(cx, window, pinned);
    assert!(matches!(
        cx.read(|cx| app.read(cx).last_drop_for_test()),
        Some(DropPlan::Pin { .. })
    ));
}

/// With nothing pinned, the first task row's slot is in Tasks, and Pinned is above the heading.
#[gpui_kit::test]
fn with_nothing_pinned_a_task_reaches_the_first_slot_and_pins_above_the_heading(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    use gpui_kit::test::TestQueryExt as _;
    let (window, app) = mount_task_owners(cx);
    let mut shell = cx.read(|cx| app.read(cx).shell().clone());
    shell.threads.retain(|thread| thread.id != "thread-pinned");
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let (first, second) = if order[0] == "thread-failed" {
        ("Failed thread card", "Unselected background working thread")
    } else {
        ("Unselected background working thread", "Failed thread card")
    };
    let (heading, row) = cx
        .update_window(window, |_, window, _| {
            (
                window.find("sidebar-tasks-heading").bounds(),
                window.find_by_label(first).bounds(),
            )
        })
        .expect("the window is open");
    let from = row_center(cx, window, second);
    let at = |y| Point { x: from.x, y };

    let above = at(heading.top() - px(2.0));
    drag_row(cx, window, from, above);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test())
            .and_then(|(_, target)| target),
        Some(Section::Pinned),
        "above the heading it pins"
    );
    press(cx, window, "escape");
    release(cx, window, above);
    render_twice(cx, window);

    // The row's top edge, then its centre, whose drop is let through.
    for to in [at(row.top() + px(1.0)), at(row.center().y)] {
        drag_row(cx, window, from, to);
        assert_eq!(
            cx.read(|cx| app.read(cx).held_row_for_test())
                .and_then(|(_, target)| target),
            Some(Section::Active),
            "over the first task row it stays in Tasks"
        );
        if to.y == row.center().y {
            release(cx, window, to);
        } else {
            press(cx, window, "escape");
            release(cx, window, to);
            render_twice(cx, window);
        }
    }
    let Some(DropPlan::MoveActive { order: dropped, .. }) =
        cx.read(|cx| app.read(cx).last_drop_for_test())
    else {
        panic!("the drop reorders the task owners");
    };
    assert_eq!(dropped, [order[1].clone(), order[0].clone()]);
}

/// Task rows of two environments in one list: each command goes to the server of its own thread.
#[gpui_kit::test]
fn a_task_drop_sends_each_command_to_its_threads_environment(cx: &mut TestAppContext) {
    use super::composer::pump_until;
    use super::queue_tray::spawn_dispatch_server;
    use conn_client::{Credential, ServerConfig};

    cx.executor().allow_parking();
    let config = |http_base_url| ServerConfig {
        http_base_url,
        credential: Credential::Bearer("test-token".to_owned()),
    };
    let (primary_url, _primary_tags, primary) = spawn_dispatch_server();
    let (linked_url, _linked_tags, linked) = spawn_dispatch_server();
    let (window, app) = super::mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: config(primary_url),
            label: Some("primary".to_owned()),
            orbit_server_id: Some("primary".to_owned()),
        }),
    );
    let shell_with = |id: &str, project: &str, title: &str| {
        let mut shell = kitchen_sink_shell();
        shell.projects[0].id = project.to_owned();
        let mut thread = make_thread_shell(ThreadSeedSpec {
            id,
            project_id: project,
            title,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        });
        thread.orbit_tasks = Some(vec![crate::fixture::orbit_task("implementing")]);
        ShellState::from_parts(shell.projects, vec![thread], Vec::new(), Some(100))
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell_with("task-home", "proj-home", "Home task"), cx);
            app.connect_linked_for_test("mini", config(linked_url), cx);
            app.add_linked_shell_for_test(
                "mini",
                "mini",
                shell_with("task-mini", "proj-mini", "Mini task"),
                cx,
            );
        })
    });
    assert!(pump_until(cx, |cx| {
        cx.read(|cx| {
            let app = app.read(cx);
            app.primary_connected_for_test() && app.linked_connected_for_test("mini")
        })
    }));
    render_twice(cx, window);
    let sent = |cx: &mut TestAppContext, count: usize| {
        let (mut home, mut mini) = (Vec::new(), Vec::new());
        let named = |command: serde_json::Value| {
            [&command["type"], &command["threadId"]].map(|v| v.as_str().unwrap_or("").to_owned())
        };
        let all = pump_until(cx, |_| {
            home.extend(primary.try_iter().map(named));
            mini.extend(linked.try_iter().map(named));
            home.len() + mini.len() >= count
        });
        assert!(all, "sent home: {home:?}, to mini: {mini:?}");
        (home, mini)
    };
    let command = |kind: &str, id: &str| [kind.to_owned(), id.to_owned()];

    // Neither row has a key yet, so a reorder writes one for each.
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let title = |id: &str| {
        if id == "task-home" {
            "Home task"
        } else {
            "Mini task"
        }
    };
    let from = row_center(cx, window, title(&order[0]));
    let to = row_center(cx, window, title(&order[1]));
    drag_row(cx, window, from, to);
    release(cx, window, to);
    let (home, mini) = sent(cx, 2);
    assert_eq!(home, [command("thread.active.reorder", "task-home")]);
    assert_eq!(mini, [command("thread.active.reorder", "task-mini")]);

    // The servers never show the drop through, so its hold runs out; then the linked row pins.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(11));
    cx.run_until_parked();
    render_twice(cx, window);
    let from = row_center(cx, window, "Mini task");
    let heading = cx
        .update_window(window, |_, window, _| {
            window.find("sidebar-tasks-heading").bounds()
        })
        .expect("the window is open");
    let above = Point {
        x: from.x,
        y: heading.top() - px(2.0),
    };
    drag_row(cx, window, from, above);
    release(cx, window, above);
    let (home, mini) = sent(cx, 1);
    assert!(home.is_empty(), "the primary server got {home:?}");
    assert_eq!(mini, [command("thread.pin", "task-mini")]);
}

/// In a long list, scrolled: the bar stays, a pin lands, and a click then opens the row under the
/// pointer.
#[gpui_kit::test]
fn dragging_a_row_over_pinned_in_a_long_scrolled_list_keeps_the_row_targets(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    use gpui_kit::test::TestQueryExt as _;
    let (window, app) = mount_app(cx);
    let title = |n: usize| format!("Background thread number {n}");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(super::render_redraws::busy_shell(120), cx);
            app.allow_gestures_offline_for_test();
        })
    });
    render_twice(cx, window);
    let bar = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            ["sidebar-search", "sidebar-tools"].map(|id| window.find(id).bounds())
        })
        .expect("the window is open")
    };
    let resting = bar(cx);
    let first = row_center(cx, window, "Pinned active thread");
    cx.update_window(window, |_, window, cx| {
        let by = gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-60.0)));
        window.scroll("sidebar-thread-scroll", by, cx);
        window.render_frame(cx);
    })
    .expect("the window is open");
    let pinned = row_center(cx, window, "Pinned active thread");
    assert_eq!(first.y - pinned.y, px(60.0), "the rows scroll");
    assert_eq!(bar(cx), resting, "the bar stays");

    // Back up, as the pinned row is partly under the bar now.
    cx.update_window(window, |_, window, cx| {
        let by = gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(40.0)));
        window.scroll("sidebar-thread-scroll", by, cx);
        window.render_frame(cx);
    })
    .expect("the window is open");
    let pinned = row_center(cx, window, "Pinned active thread");
    let shown: Vec<usize> = cx
        .update_window(window, |_, window, _| {
            let list = window.find("sidebar-thread-scroll").bounds();
            (0..120)
                .filter(|n| {
                    window
                        .try_find_by_label(&title(*n))
                        .is_some_and(|row| list.contains(&row.bounds().center()))
                })
                .collect()
        })
        .expect("the window is open");
    let (held, next) = (title(shown[2]), title(shown[5]));
    let from = row_center(cx, window, &held);
    // To just inside the list, clear of the edge where a held row scrolls it.
    let to = Point {
        x: pinned.x,
        y: pinned.y + px(20.0),
    };
    drag_row(cx, window, from, to);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test())
            .and_then(|(_, section)| section),
        Some(Section::Pinned)
    );
    release(cx, window, to);
    assert!(matches!(
        cx.read(|cx| app.read(cx).last_drop_for_test()),
        Some(DropPlan::Pin { .. })
    ));
    assert_eq!(bar(cx), resting, "a drag does not move the bar either");

    click_row(cx, window, &next, MouseButton::Left);
    assert_eq!(
        open_thread(cx, &app),
        Some(format!("thread-extra-{}", shown[5]))
    );
    press(cx, window, "cmd-shift-]");
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let at = order
        .iter()
        .position(|id| *id == format!("thread-extra-{}", shown[5]))
        .expect("the row is listed");
    assert_eq!(open_thread(cx, &app).as_ref(), order.get(at + 1));
}

#[gpui_kit::test]
fn dragging_an_active_row_to_the_settled_header_settles_it_and_escape_cancels(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let header = row_center(cx, window, "Settled (1)");

    drag_row(cx, window, failed, header);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test()),
        Some(("thread-failed".to_owned(), Some(Section::Settled)))
    );
    assert!(
        labelled(cx, window, "Settle"),
        "the held row says what it would do"
    );
    press(cx, window, "escape");
    assert!(
        cx.read(|cx| app.read(cx).held_row_for_test()).is_none(),
        "Escape lets go"
    );
    release(cx, window, header);
    assert!(
        cx.read(|cx| app.read(cx).last_drop_for_test()).is_none(),
        "and nothing dropped"
    );

    drag_row(cx, window, failed, header);
    release(cx, window, header);
    assert_eq!(
        cx.read(|cx| app.read(cx).last_drop_for_test()),
        Some(DropPlan::Settle)
    );
}

#[gpui_kit::test]
fn a_press_that_does_not_move_far_is_a_click_and_a_search_holds_rows_still(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(failed, None, cx);
        window.pointer_down(failed, MouseButton::Left, cx);
        window.pointer_move(
            Point {
                x: failed.x,
                y: failed.y + px(3.0),
            },
            Some(MouseButton::Left),
            cx,
        );
        window.pointer_up(failed, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-failed"),
        "a press that stayed within the drag distance opens the thread"
    );
}

#[gpui_kit::test]
fn the_settle_button_sweeps_the_rows_between_and_applies_them_on_release(cx: &mut TestAppContext) {
    use crate::app::PressMode;
    use conn_state::sidebar_drag::SweepAction;
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let active: Vec<String> = order
        .iter()
        .filter(|id| id.as_str() != "thread-pinned" && id.as_str() != "thread-settled-1")
        .cloned()
        .collect();
    let title = |id: &str| match id {
        "thread-failed" => "Failed thread card",
        "thread-selected" => "Selected kitchen-sink thread",
        "thread-waiting" => "Thread awaiting approval",
        _ => "Unselected background working thread",
    };
    let top = row_center(cx, window, title(&active[0]));
    let third = row_center(cx, window, title(&active[2]));
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(top, None, cx);
        app.update(cx, |app, cx| {
            app.row_pressed(
                &active[0],
                top,
                PressMode::Sweep(SweepAction::Settle),
                true,
                cx,
            );
        });
        window.pointer_move(
            Point {
                x: top.x,
                y: top.y + px(12.0),
            },
            Some(MouseButton::Left),
            cx,
        );
        window.pointer_move(third, Some(MouseButton::Left), cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).swept_rows_for_test()),
        active[..3].to_vec(),
        "the rows from the button's row to the one under the pointer"
    );
    release(cx, window, third);
    assert_eq!(
        cx.read(|cx| app.read(cx).last_sweep_for_test()),
        Some(active[..3].to_vec()),
        "release applies the sweep"
    );
}

fn message_hit(thread_id: &str, snippet: &str) -> conn_contract::OrchestrationThreadSearchMatch {
    match from_json(json!({
        "threadId": thread_id,
        "projectId": "proj-parity",
        "source": "assistant",
        "snippet": snippet,
        "messageCreatedAt": "2026-11-22T10:00:00.000Z",
    })) {
        Ok(found) => found,
        Err(err) => panic!("search match failed to decode: {err}"),
    }
}

#[gpui_kit::test]
fn a_thread_a_message_matches_is_listed_after_the_title_matches_with_the_message(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_kitchen_sink(cx);
    search_for(cx, window, &app, "zebrafish");
    assert!(
        cx.read(|cx| app.read(cx).search_results_for_test(cx))
            .is_empty(),
        "no title says it"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.message_matches_for_test(
                "zebrafish",
                vec![message_hit(
                    "thread-failed",
                    "…the zebrafish migration finished…",
                )],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).search_results_for_test(cx)),
        ["thread-failed"],
        "the thread is listed for its message"
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).excerpt_for_test("thread-failed"))
            .as_deref(),
        Some("…the zebrafish migration finished…")
    );
    assert!(labelled(cx, window, "Failed thread card, conn-gpui"));
}

/// The launcher renders in the open, tab-less right panel, then gives way to a picked surface and
/// does not return when a panel with tabs reopens. The "no tabs shows the launcher" rule itself
/// is `LayoutState::shows_surface_launcher`; this drives its wiring through real frames, where
/// debug assertions catch duplicate AX ids and hover styles.
#[gpui_kit::test]
fn the_right_panel_renders_the_launcher_then_a_picked_surface_without_panic(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let frames = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
    };
    let open = |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).layout().right_panel_open);

    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    frames(cx);
    assert!(open(cx), "toggling opens the right panel on the launcher");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        });
    });
    frames(cx);

    // The add menu's Browser adds a peer tab each time (`createBrowserSurface`), each with its
    // own browser rendered in turn.
    let browser_tabs = |cx: &mut TestAppContext| {
        cx.update(|cx| app.read(cx).right_panel_tabs().browser_ids().count())
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        });
    });
    frames(cx);
    assert_eq!(browser_tabs(cx), 2, "a second browser tab opens");
    let first = cx.update(|cx| app.read(cx).right_panel_tabs().tabs()[0].clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(first.clone(), cx)
        })
    });
    frames(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.close_right_panel_tab(&first, cx)));
    frames(cx);
    assert_eq!(browser_tabs(cx), 1, "closing one leaves the other");
    assert!(
        open(cx),
        "closing a tab that is not the last keeps the panel"
    );

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_right_panel(cx);
            app.toggle_right_panel(cx);
        });
    });
    frames(cx);
    assert!(open(cx), "reopening restores the panel with its tab");
}

#[gpui_kit::test]
fn hovering_the_settle_button_highlights_only_its_icon(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    // The icon takes its colour from the button's group on hover; a debug build trips on a
    // second hover style on the same element, so moving the pointer over it must not panic.
    let _ = cx.update_window(window, |_, window, cx| {
        let row = center_by_label(window, cx, "Failed thread card");
        window.pointer_move(row, None, cx);
        window.render_frame(cx);
        // The settle icon sits at the right end of the title line; move across the row's width.
        for dx in [60.0, 120.0, 160.0] {
            let over = Point {
                x: px(f32::from(row.x) + dx),
                y: px(f32::from(row.y) - 8.0),
            };
            window.pointer_move(over, None, cx);
            window.render_frame(cx);
        }
    });
}

/// The lab's cache migration group, including children that must stay off the sidebar.
pub(super) fn agent_sidebar_shell() -> ShellState {
    let mut shell = kitchen_sink_shell();
    shell.projects[0].title = "conn".to_owned();
    shell.threads.clear();
    for (id, title, status, parent, question) in [
        (
            "cache",
            "Build Conn Server thread cache",
            "idle",
            None,
            false,
        ),
        (
            "schema",
            "Write the cache schema migration",
            "running",
            Some("cache"),
            false,
        ),
        (
            "review",
            "Review cache invalidation",
            "waiting",
            Some("cache"),
            false,
        ),
        (
            "grandchild",
            "Check invalidation coverage",
            "running",
            Some("review"),
            false,
        ),
        (
            "bench",
            "Benchmark cold start",
            "idle",
            Some("cache"),
            false,
        ),
        (
            "finished",
            "Completed agent",
            "completed",
            Some("cache"),
            false,
        ),
        (
            "failed-agent",
            "Failed agent",
            "failed",
            Some("cache"),
            false,
        ),
        (
            "stopped",
            "Stopped agent",
            "interrupted",
            Some("cache"),
            false,
        ),
        (
            "server-wait",
            "Agent waiting for input",
            "waiting",
            Some("cache"),
            false,
        ),
        (
            "question",
            "Link Mini with its Overview",
            "waiting",
            None,
            true,
        ),
        (
            "ios-cache",
            "iOS offline cache, foreground sync",
            "idle",
            None,
            false,
        ),
        (
            "sync",
            "Foreground sync on resume",
            "running",
            Some("ios-cache"),
            false,
        ),
        (
            "active-cache",
            "GPUI offline cache production pass",
            "idle",
            None,
            false,
        ),
        ("idle", "Idle thread", "idle", None, false),
        ("failed", "Failed thread", "failed", None, false),
        ("done", "Completed thread", "completed", None, false),
    ] {
        let mut t = make_thread_shell(ThreadSeedSpec {
            id,
            title,
            status,
            project_id: "proj-parity",
            activity_run_status: None,
            pinned_at: matches!(id, "cache" | "ios-cache").then_some("2026-11-22T12:00:00Z"),
            settled_at: None,
            pending_kind: question.then_some("user_input"),
        });
        if let Some(parent) = parent {
            let root = if parent == "review" { "cache" } else { parent };
            t.lineage = from_json(json!({"parentThreadId": parent, "rootThreadId": root, "relationshipToParent": "subagent"})).unwrap();
        }
        if matches!(id, "schema" | "sync") {
            t.provider_instance_id = "codex".to_owned();
        }
        shell.threads.push(t);
    }
    shell
}

#[gpui_kit::test]
fn active_direct_agents_have_rows_badges_and_independent_navigation(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(agent_sidebar_shell(), cx)));
    render_twice(cx, window);
    let rows = sidebar_rows(cx, &app);
    assert_eq!(&rows[..3], ["cache", "schema", "review"]);
    for id in ["schema", "review"] {
        assert_eq!(rows.iter().filter(|row| row.as_str() == id).count(), 1);
    }
    for id in [
        "grandchild",
        "bench",
        "finished",
        "failed-agent",
        "stopped",
        "server-wait",
    ] {
        assert!(!rows.iter().any(|row| row == id), "{id} has no row");
    }
    for label in [
        "Waiting: Build Conn Server thread cache",
        "Working: Write the cache schema migration",
        "Waiting: Review cache invalidation",
        "Question: Link Mini with its Overview",
        "Failed: Failed thread",
    ] {
        assert!(labelled(cx, window, label), "missing badge {label}");
    }
    for title in ["Idle thread", "Completed thread"] {
        assert!(labelled(cx, window, title));
        for badge in ["Working", "Waiting", "Question", "Failed", "Done"] {
            assert!(!labelled(cx, window, &format!("{badge}: {title}")));
        }
    }

    focus_sidebar_row(cx, window, &app, "cache");
    press(cx, window, "down");
    press(cx, window, "enter");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("schema"));
    click_row(cx, window, "Review cache invalidation", MouseButton::Left);
    assert_eq!(open_thread(cx, &app).as_deref(), Some("review"));
    click_row(
        cx,
        window,
        "Open parent thread: Build Conn Server thread cache",
        MouseButton::Left,
    );
    assert_eq!(open_thread(cx, &app).as_deref(), Some("cache"));
}

#[gpui_kit::test]
fn direct_agent_question_takes_priority_over_its_working_child(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    let question = shell
        .find_thread("question")
        .unwrap()
        .pending_runtime_request
        .clone();
    let agent = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    agent.pending_runtime_request = question;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    assert!(labelled(cx, window, "Question: Review cache invalidation"));
}

/// [`agent_sidebar_shell`] with active goals: on the working agent `schema`, on its parent
/// `cache` (now running itself), and on the agent `review`, which a question holds. The agent
/// `sync` has a paused goal.
pub(super) fn goal_sidebar_shell() -> ShellState {
    let goal = |status: &str| {
        Some(Some(
            from_json(json!({ "objective": "Land the offline cache", "status": status })).unwrap(),
        ))
    };
    let mut shell = agent_sidebar_shell();
    let question = shell
        .find_thread("question")
        .unwrap()
        .pending_runtime_request
        .clone();
    for thread in &mut shell.threads {
        match thread.id.as_str() {
            "schema" => thread.goal = goal("active"),
            "cache" => {
                thread.status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
                thread.goal = goal("active");
            }
            "review" => {
                thread.goal = goal("active");
                thread.pending_runtime_request = question.clone();
            }
            "sync" => thread.goal = goal("paused"),
            _ => {}
        }
    }
    shell
}

fn running_agent_record(child: &str) -> conn_state::SubagentRecord {
    conn_state::SubagentRecord {
        id: format!("task-{child}"),
        run_id: Some("run-1".into()),
        title: child.into(),
        status: conn_state::TurnItemStatus::Running,
        provider_instance_id: "codex".into(),
        child_thread_id: Some(child.into()),
        remote_child: None,
        workflow: false,
        started_at: None,
        updated_at: "2026-11-22T15:00:00Z".into(),
        completed_at: None,
    }
}

#[gpui_kit::test]
fn native_agent_row_follows_its_parents_record_until_it_has_its_own_run(cx: &mut TestAppContext) {
    use conn_state::{ThreadState, TurnItemStatus};

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "cache")
        .unwrap()
        .active_run_id = Some("run-1".into());
    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "bench")
        .unwrap()
        .latest_run_id = None;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(
                app.thread_open_for_test("cache"),
                "the sidebar needs the active parent's projection"
            );
        })
    });
    let mut parent = ThreadState::new("cache");
    for child in ["bench", "finished"] {
        let record = running_agent_record(child);
        parent.subagents.insert(record.id.clone(), record);
    }
    for (status, visible) in [
        (TurnItemStatus::Running, true),
        (TurnItemStatus::Completed, false),
    ] {
        parent.subagents.get_mut("task-bench").unwrap().status = status;
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test("cache".into(), parent.clone(), cx);
                app.select_thread("idle", cx);
            })
        });
        render_twice(cx, window);
        assert_eq!(
            labelled(cx, window, "Working: Benchmark cold start"),
            visible
        );
        assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "finished"));
    }
}

#[gpui_kit::test]
fn completed_agent_row_waits_while_its_subagent_is_working(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    let review = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    review.status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    review.pending_background_tasks = Some(Some(vec![
        from_json(json!({
            "kind": "subagent", "taskId": "task-coverage", "childThreadId": "grandchild"
        }))
        .unwrap(),
    ]));
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell.clone(), cx)));
    render_twice(cx, window);
    assert!(labelled(cx, window, "Waiting: Review cache invalidation"));
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "grandchild"));

    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "grandchild")
        .unwrap()
        .status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "review"));
}

#[gpui_kit::test]
fn nested_native_agent_opens_its_projection_and_waits_for_its_child(cx: &mut TestAppContext) {
    check_nested_native_agent(cx, false);
}

#[gpui_kit::test]
fn hidden_sidebar_tracks_a_native_agent_started_by_a_background_thread(cx: &mut TestAppContext) {
    check_nested_native_agent(cx, true);
}

fn check_nested_native_agent(cx: &mut TestAppContext, hide_sidebar: bool) {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;

    let running_child = |parent: &str, child: &str| conn_client::ClientEvent::Thread {
        thread_id: parent.into(),
        generation: None,
        item: from_json(json!({
            "kind": "event", "sequence": 1,
            "event": {
                "type": "subagent.updated", "id": "event-1", "threadId": parent,
                "occurredAt": "2026-11-22T15:00:00Z",
                "payload": {
                    "id": format!("task-{child}"), "threadId": parent, "parentNodeId": "node",
                    "origin": "provider_native", "createdBy": "agent", "driver": "codex",
                    "providerInstanceId": "codex", "childThreadId": child, "prompt": child,
                    "status": "running", "updatedAt": "2026-11-22T15:00:00Z"
                }
            }
        }))
        .unwrap(),
    };

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    for thread in &mut shell.threads {
        match thread.id.as_str() {
            "cache" => thread.active_run_id = Some("run-1".into()),
            "review" | "grandchild" => {
                thread.provider_instance_id = "codex".into();
                thread.status = Status::Idle;
                thread.latest_run_id = None;
            }
            _ => {}
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(app.thread_open_for_test("cache"));
            assert!(!app.thread_open_for_test("review"));
            if hide_sidebar {
                app.toggle_sidebar(cx);
            }
            app.apply_batch_for_test(vec![running_child("cache", "review")], cx);
            assert!(
                app.thread_open_for_test("review"),
                "the root record makes the direct agent live"
            );
            app.apply_batch_for_test(vec![running_child("review", "grandchild")], cx);
            if hide_sidebar {
                app.toggle_sidebar(cx);
            }
        })
    });
    render_twice(cx, window);
    assert!(labelled(cx, window, "Waiting: Review cache invalidation"));
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "grandchild"));
}

#[gpui_kit::test]
fn completed_agent_waits_for_a_remote_child_before_its_shell_arrives(cx: &mut TestAppContext) {
    verify_remote_child_wait(cx, false);
}

#[gpui_kit::test]
fn active_agent_waits_for_a_remote_child_before_its_shell_arrives(cx: &mut TestAppContext) {
    verify_remote_child_wait(cx, true);
}

fn verify_remote_child_wait(cx: &mut TestAppContext, active: bool) {
    use conn_state::{ThreadState, TurnItemStatus};

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    shell.threads.retain(|t| t.id != "grandchild");
    let review = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    review.status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    review.pending_background_tasks = Some(Some(vec![
        from_json(json!({
            "kind": "subagent", "taskId": "task-grandchild", "childThreadId": "grandchild"
        }))
        .unwrap(),
    ]));
    if active {
        review.status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
        review.subagent_count = Some(1);
        review.pending_background_tasks = Some(Some(Vec::new()));
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(
                app.thread_open_for_test("review"),
                "the pending subagent needs its projection"
            );
        })
    });
    let mut record = running_agent_record("grandchild");
    record.child_thread_id = None;
    record.remote_child = Some(("env-remote".into(), "grandchild".into()));
    for (status, waiting) in [
        (TurnItemStatus::Running, true),
        (TurnItemStatus::Completed, false),
    ] {
        let mut projection = ThreadState::new("review");
        record.status = status;
        projection
            .subagents
            .insert(record.id.clone(), record.clone());
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test("review".into(), projection, cx);
                app.select_thread("idle", cx);
            })
        });
        render_twice(cx, window);
        assert_eq!(
            labelled(cx, window, "Waiting: Review cache invalidation"),
            waiting
        );
        let rows = sidebar_rows(cx, &app);
        assert_eq!(rows.iter().any(|id| id == "review"), active || waiting);
        assert!(!rows.iter().any(|id| id == "grandchild"));
    }
}

#[gpui_kit::test]
fn listed_parent_renders_live_remote_subagent_record_without_merged_shell(cx: &mut TestAppContext) {
    use conn_state::{ThreadState, TurnItemStatus};

    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    // Keep only listed parent `cache` (no local child shells) to simulate an unmerged remote child.
    shell.threads.retain(|t| t.id == "cache" || t.id == "idle");
    if let Some(cache) = shell.threads.iter_mut().find(|t| t.id == "cache") {
        cache.status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
        cache.active_run_id = None;
    }
    let mut record = running_agent_record("remote-task-1");
    record.title = "Replicate GPUI ThreadHoverCard".into();
    record.provider_instance_id = "gemini".into();
    record.child_thread_id = None;
    record.remote_child = Some(("conn-chat-lab".into(), "remote-task-1".into()));

    let mut projection = ThreadState::new("cache");
    projection
        .subagents
        .insert(record.id.clone(), record.clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test("cache".into(), projection.clone(), cx);
            app.select_thread("cache", cx);
        });
    });
    render_twice(cx, window);

    let rows = sidebar_rows(cx, &app);
    let cache_idx = rows.iter().position(|id| id == "cache").expect("cache row");
    assert_eq!(
        rows.get(cache_idx + 1).map(String::as_str),
        Some("remote-task-1"),
        "live remote subagent record must render directly beneath its listed parent: {rows:?}"
    );
    assert!(
        labelled(cx, window, "Working: Replicate GPUI ThreadHoverCard"),
        "live remote subagent record must show Working status badge"
    );
    assert!(
        labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "listed parent must show Waiting badge while remote subagent record is live"
    );

    // Completing the remote subagent removes both the child row and the parent's Waiting badge.
    projection.subagents.get_mut(&record.id).unwrap().status = TurnItemStatus::Completed;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("cache".into(), projection, cx);
        });
    });
    render_twice(cx, window);

    let rows = sidebar_rows(cx, &app);
    assert!(
        !rows.iter().any(|id| id == "remote-task-1"),
        "completed remote subagent record must disappear from sidebar: {rows:?}"
    );
    assert!(
        !labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "parent Waiting badge must clear once remote subagent completes"
    );
}

fn background_subagent_event(
    seq: i64,
    parent: &str,
    task_id: &str,
    child: Option<&str>,
    remote: Option<(&str, &str)>,
    status: &str,
) -> conn_state::ThreadStreamItem {
    let remote_child = remote
        .map(|(env, tid)| json!({ "environmentId": env, "threadId": tid, "label": "remote" }))
        .unwrap_or(serde_json::Value::Null);
    from_json(json!({
        "kind": "event",
        "sequence": seq,
        "event": {
            "type": "subagent.updated",
            "id": format!("event-{parent}-{seq}"),
            "threadId": parent,
            "occurredAt": "2026-12-16T12:00:00Z",
            "payload": {
                "id": task_id,
                "threadId": parent,
                "runId": "run-1",
                "parentNodeId": "node-1",
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": "codex",
                "providerInstanceId": "codex",
                "childThreadId": child,
                "remoteChild": remote_child,
                "prompt": task_id,
                "status": status,
                "updatedAt": "2026-12-16T12:00:00Z"
            }
        }
    }))
    .unwrap_or_else(|e| panic!("subagent.updated item: {e}"))
}

fn empty_thread_snapshot_item(id: &str, seq: i64) -> conn_state::ThreadStreamItem {
    use conn_state_testkit::{SyntheticThread, synthetic_thread_snapshot_json};

    let mut snapshot: serde_json::Value =
        serde_json::from_str(&synthetic_thread_snapshot_json(SyntheticThread {
            turns: 1,
            commands_per_turn: 0,
            command_output_bytes: 0,
            assistant_bytes: 32,
        }))
        .unwrap_or_else(|e| panic!("synthetic snapshot: {e}"));
    snapshot["snapshotSequence"] = json!(seq);
    snapshot["projection"]["thread"]["id"] = json!(id);
    from_json(snapshot).unwrap_or_else(|e| panic!("thread snapshot item: {e}"))
}

fn shell_thread_updated_event(
    seq: i64,
    thread: &conn_state::ThreadShell,
) -> conn_client::ClientEvent {
    let thread_json =
        serde_json::to_value(thread).unwrap_or_else(|e| panic!("thread shell json: {e}"));
    let item: conn_state::ShellStreamItem = from_json(json!({
        "kind": "thread.updated",
        "sequence": seq,
        "location": "active",
        "thread": thread_json,
    }))
    .unwrap_or_else(|e| panic!("thread.updated item: {e}"));
    conn_client::ClientEvent::Shell(item)
}

fn shell_snapshot_event(seq: i64, shell: &ShellState) -> conn_client::ClientEvent {
    let projects =
        serde_json::to_value(&shell.projects).unwrap_or_else(|e| panic!("projects json: {e}"));
    let threads =
        serde_json::to_value(&shell.threads).unwrap_or_else(|e| panic!("threads json: {e}"));
    let archived = serde_json::to_value(&shell.archived_threads)
        .unwrap_or_else(|e| panic!("archived json: {e}"));
    let item: conn_state::ShellStreamItem = from_json(json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": seq,
            "projects": projects,
            "threads": threads,
            "archivedThreads": archived,
        }
    }))
    .unwrap_or_else(|e| panic!("shell snapshot item: {e}"));
    conn_client::ClientEvent::Shell(item)
}

fn minimal_native_sidebar_shell(include_bench: bool, parent_running: bool) -> ShellState {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;

    let mut shell = agent_sidebar_shell();
    shell.threads.retain(|t| {
        matches!(t.id.as_str(), "idle" | "cache") || (include_bench && t.id == "bench")
    });
    for thread in &mut shell.threads {
        match thread.id.as_str() {
            "cache" => {
                thread.status = if parent_running {
                    Status::Running
                } else {
                    Status::Completed
                };
                thread.active_run_id = parent_running.then(|| "run-parent".into());
                thread.subagent_count = None;
                thread.pending_background_tasks = None;
            }
            "bench" => {
                thread.provider_instance_id = "codex".into();
                thread.status = Status::Idle;
                thread.active_run_id = None;
                thread.latest_run_id = None;
            }
            _ => {}
        }
    }
    shell
}

#[gpui_kit::test]
fn background_cold_parent_idle_before_child_arrives_updates_visible_sidebar_and_cleans_up(
    cx: &mut TestAppContext,
) {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));

    // Start with cold idle parent `cache` and historical cold parent `ios-cache`, before `bench` arrives.
    let mut shell = minimal_native_sidebar_shell(false, false);
    let mut extra = agent_sidebar_shell();
    extra
        .threads
        .retain(|t| matches!(t.id.as_str(), "ios-cache" | "sync"));
    for thread in &mut extra.threads {
        thread.status = Status::Idle;
        thread.active_run_id = None;
        if thread.id == "sync" {
            thread.provider_instance_id = "codex".into();
            thread.latest_run_id = None;
        }
    }
    shell.threads.extend(extra.threads);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
        });
    });
    render_twice(cx, window);

    // Event order 2 (Mac proof failure 1): native Codex child arrives while parent is already idle.
    let bench = minimal_native_sidebar_shell(true, false)
        .threads
        .into_iter()
        .find(|t| t.id == "bench")
        .unwrap_or_else(|| panic!("bench thread"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(vec![shell_thread_updated_event(2, &bench)], cx);
            assert!(
                app.thread_subscribed_for_test("cache"),
                "cold unsettled parent with an idle native child must be probed"
            );
            assert!(
                app.thread("cache").is_none(),
                "background probe must not hold the parent transcript in memory"
            );
            assert!(
                app.thread_subscribed_for_test("ios-cache"),
                "historical cold parent is initially probed once"
            );
        });
    });

    // Authoritative subagent.updated(running) arrives for background parent `cache` while `idle` stays selected.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        1,
                        "cache",
                        "task-bench",
                        Some("bench"),
                        None,
                        "running",
                    ),
                }],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread must stay selected"
    );
    assert!(
        labelled(cx, window, "Working: Benchmark cold start"),
        "visible sidebar must show native child without focusing parent"
    );
    assert!(
        labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "visible sidebar must mark idle parent waiting on live child"
    );
    assert!(
        cx.read(|cx| app.read(cx).thread("cache").is_none()),
        "parent transcript stays unheld in memory"
    );

    // Historical cold parent `ios-cache` synchronizes with zero live subagents: no invented status, no retained transcript.
    let sync_item: conn_state::ThreadStreamItem =
        from_json(json!({ "kind": "synchronized" })).unwrap_or_else(|e| panic!("sync item: {e}"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![
                    conn_client::ClientEvent::Thread {
                        thread_id: "ios-cache".into(),
                        generation: None,
                        item: empty_thread_snapshot_item("ios-cache", 1),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "ios-cache".into(),
                        generation: None,
                        item: sync_item.clone(),
                    },
                ],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "sync"),
        "historical idle child must stay hidden without invented status"
    );
    assert!(
        cx.read(|cx| app.read(cx).thread("ios-cache").is_none()),
        "historical cold parent must not retain a full transcript"
    );

    // Terminal cleanup removes child and parent waiting badge while keeping `idle` selected.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![
                    conn_client::ClientEvent::Thread {
                        thread_id: "cache".into(),
                        generation: None,
                        item: background_subagent_event(
                            2,
                            "cache",
                            "task-bench",
                            Some("bench"),
                            None,
                            "completed",
                        ),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "cache".into(),
                        generation: None,
                        item: sync_item,
                    },
                ],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread remains selected after terminal cleanup"
    );
    assert!(
        !labelled(cx, window, "Working: Benchmark cold start"),
        "completed child must leave visible sidebar"
    );
    assert!(
        !labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "parent waiting badge must clear after terminal cleanup"
    );
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "bench"),
        "completed child row must be removed"
    );
}

#[gpui_kit::test]
fn background_parent_busy_to_idle_before_child_shell_arrives_updates_visible_sidebar(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));

    // Event order 1 + busy->idle (Mac proof failure 2):
    // 1. Parent is working, child shell has NOT arrived yet.
    let working_without_child = minimal_native_sidebar_shell(false, true);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
            app.set_shell(working_without_child, cx);
            app.select_thread("idle", cx);
        });
    });

    // 2. Running subagent event arrives on the background parent before the parent goes idle.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        1,
                        "cache",
                        "task-bench",
                        Some("bench"),
                        None,
                        "running",
                    ),
                }],
                cx,
            );
        });
    });

    // 3. Parent goes idle BEFORE the child shell arrives.
    let idle_cache = minimal_native_sidebar_shell(false, false)
        .threads
        .into_iter()
        .find(|t| t.id == "cache")
        .unwrap_or_else(|| panic!("idle cache thread"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(vec![shell_thread_updated_event(2, &idle_cache)], cx);
            assert!(
                app.thread_subscribed_for_test("cache"),
                "idle parent with a running background subagent must remain subscribed before child shell arrives"
            );
            assert!(
                app.thread("cache").is_none(),
                "parent transcript stays unheld in memory"
            );
        });
    });

    // 4. Native Codex child shell arrives AFTER parent is already idle.
    let bench = minimal_native_sidebar_shell(true, false)
        .threads
        .into_iter()
        .find(|t| t.id == "bench")
        .unwrap_or_else(|| panic!("bench thread"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(vec![shell_thread_updated_event(3, &bench)], cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread must stay selected"
    );
    assert!(
        labelled(cx, window, "Working: Benchmark cold start"),
        "late-arriving idle child shell must immediately show Working from parent live_subagents"
    );
    assert!(
        labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "idle parent must show Waiting once its live subagent child appears"
    );

    // 5. Terminal subagent event clears the visible sidebar.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        2,
                        "cache",
                        "task-bench",
                        Some("bench"),
                        None,
                        "completed",
                    ),
                }],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "bench"),
        "terminal subagent clears child row"
    );
    assert!(
        !labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "terminal subagent clears parent Waiting badge"
    );
}

#[gpui_kit::test]
fn background_working_parent_with_known_child_and_own_run_precedence(cx: &mut TestAppContext) {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));

    // Normal working parent with known native child (never focused).
    let shell = minimal_native_sidebar_shell(true, true);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
            app.set_shell(shell.clone(), cx);
            app.select_thread("idle", cx);
            assert!(
                app.thread_subscribed_for_test("cache"),
                "working parent with known native child must be subscribed"
            );
            assert!(
                app.thread("cache").is_none(),
                "engine watch must not load full transcript into held"
            );
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        1,
                        "cache",
                        "task-bench",
                        Some("bench"),
                        None,
                        "running",
                    ),
                }],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread stays selected"
    );
    assert!(
        labelled(cx, window, "Working: Benchmark cold start"),
        "working parent updates known native child in visible sidebar"
    );

    // Own-run precedence: once the child has its own completed run, it ignores the parent's running record.
    let mut bench = shell
        .threads
        .into_iter()
        .find(|t| t.id == "bench")
        .unwrap_or_else(|| panic!("bench thread"));
    bench.latest_run_id = Some("run-own".into());
    bench.status = Status::Completed;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(vec![shell_thread_updated_event(2, &bench)], cx);
        });
    });
    render_twice(cx, window);
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "bench"),
        "child with its own completed run must override parent running subagent record"
    );
}

#[gpui_kit::test]
fn background_subagents_discover_linked_delegates_without_sqlite_race_and_isolate_environments(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));

    let shell = minimal_native_sidebar_shell(true, false);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("primary.sqlite3"), cx);
            app.start_linked_engine_for_test("env-other", &dir.path().join("other.sqlite3"), cx);
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);

            // Another environment emits a running subagent for the SAME thread id `cache` -> must be isolated.
            app.apply_env_thread_item_for_test(
                "env-other",
                "cache",
                background_subagent_event(1, "cache", "task-bench", Some("bench"), None, "running"),
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        !labelled(cx, window, "Working: Benchmark cold start"),
        "foreign environment subagent must not affect primary parent's visible sidebar"
    );
    assert!(
        !labelled(cx, window, "Waiting: Build Conn Server thread cache"),
        "foreign environment subagent must not mark primary parent waiting"
    );

    // Primary non-held background parent receives a remote delegate -> discovered synchronously without SQLite flush.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        2,
                        "cache",
                        "task-remote",
                        None,
                        Some(("env-remote", "remote-child-1")),
                        "running",
                    ),
                }],
                cx,
            );
            assert!(
                app.thread("cache").is_none(),
                "parent transcript remains unheld in memory"
            );
            let remotes = app.held_remote_children_for_test();
            assert!(
                remotes.iter().any(|work| {
                    work.parent_thread_id == "cache"
                        && work.environment_id == "env-remote"
                        && work.thread_id == "remote-child-1"
                }),
                "remote delegate must be discovered synchronously without waiting for SQLite commit: {remotes:?}"
            );
        });
    });
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread stays selected"
    );

    // Terminal cleanup clears synchronous remote delegate discovery too.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "cache".into(),
                    generation: None,
                    item: background_subagent_event(
                        3,
                        "cache",
                        "task-remote",
                        None,
                        Some(("env-remote", "remote-child-1")),
                        "completed",
                    ),
                }],
                cx,
            );
            assert!(
                app.held_remote_children_for_test().is_empty(),
                "terminal remote subagent must clear synchronous delegate discovery"
            );
        });
    });
}

#[gpui_kit::test]
fn background_cold_parents_already_subscribed_do_not_leak_probe_slots_past_eight(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));

    let make_parent = |idx: usize, running: bool, updated_at: &str| {
        let id = format!("parent-{idx}");
        let title = format!("Parent {idx}");
        let mut thread = make_thread_shell(ThreadSeedSpec {
            id: &id,
            title: &title,
            status: if running { "running" } else { "completed" },
            project_id: "proj-parity",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        });
        thread.active_run_id = running.then(|| format!("run-{idx}"));
        thread.subagent_count = None;
        thread.pending_background_tasks = None;
        thread.updated_at = updated_at.to_owned();
        thread
    };
    let make_child = |idx: usize, updated_at: &str| {
        let id = format!("child-{idx}");
        let title = format!("Child {idx}");
        let parent_id = format!("parent-{idx}");
        let mut thread = make_thread_shell(ThreadSeedSpec {
            id: &id,
            title: &title,
            status: "idle",
            project_id: "proj-parity",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        });
        thread.provider_instance_id = "codex".to_owned();
        thread.active_run_id = None;
        thread.latest_run_id = None;
        thread.updated_at = updated_at.to_owned();
        thread.lineage = from_json(json!({
            "parentThreadId": parent_id,
            "rootThreadId": parent_id,
            "relationshipToParent": "subagent",
        }))
        .unwrap_or_else(|e| panic!("child lineage: {e}"));
        thread
    };

    // Start with 8 active parents (each with an idle native Codex child) plus an unrelated open thread.
    let mut shell = minimal_native_sidebar_shell(false, false);
    shell.threads.retain(|t| t.id == "idle");
    for idx in 0..8 {
        shell
            .threads
            .push(make_parent(idx, true, "2026-12-16T10:00:00Z"));
        shell.threads.push(make_child(idx, "2026-12-16T10:00:00Z"));
    }

    let sync_item: conn_state::ThreadStreamItem =
        from_json(json!({ "kind": "synchronized" })).unwrap_or_else(|e| panic!("sync item: {e}"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.use_engine_for_test(&dir.path().join("threads.sqlite3"), cx);
            app.set_shell(shell.clone(), cx);
            app.select_thread("idle", cx);
            for idx in 0..8 {
                let parent_id = format!("parent-{idx}");
                assert!(
                    app.thread_subscribed_for_test(&parent_id),
                    "working parent {parent_id} must be subscribed"
                );
                assert!(
                    app.thread(&parent_id).is_none(),
                    "working parent {parent_id} must stay unheld in memory"
                );
            }
            let mut sync_batch = Vec::new();
            for idx in 0..8 {
                let parent_id = format!("parent-{idx}");
                sync_batch.push(conn_client::ClientEvent::Thread {
                    thread_id: parent_id.clone(),
                    generation: None,
                    item: empty_thread_snapshot_item(&parent_id, 1),
                });
                sync_batch.push(conn_client::ClientEvent::Thread {
                    thread_id: parent_id,
                    generation: None,
                    item: sync_item.clone(),
                });
            }
            app.apply_batch_for_test(sync_batch, cx);
        });
    });

    // All 8 parents complete and go idle with newer `updated_at` while older parents #9 and #10 arrive.
    // Because parent-0..parent-7 are already subscribed and synchronized with no live subagents, they
    // must be stamped done immediately instead of leaking all 8 cold probe slots and starving #9/#10.
    let mut seq = 2_i64;
    let mut idle_batch = Vec::new();
    shell.threads.retain(|t| t.id == "idle");
    for idx in 0..8 {
        let parent = make_parent(idx, false, "2026-12-16T11:00:00Z");
        let child = make_child(idx, "2026-12-16T10:00:00Z");
        idle_batch.push(shell_thread_updated_event(seq, &parent));
        seq += 1;
        shell.threads.push(parent);
        shell.threads.push(child);
    }
    let parent_8 = make_parent(8, false, "2026-12-16T09:00:00Z");
    let child_8 = make_child(8, "2026-12-16T09:00:00Z");
    let parent_9 = make_parent(9, false, "2026-12-16T08:00:00Z");
    let child_9 = make_child(9, "2026-12-16T08:00:00Z");
    for thread in [&parent_8, &child_8, &parent_9, &child_9] {
        idle_batch.push(shell_thread_updated_event(seq, thread));
        seq += 1;
    }
    shell.threads.extend([parent_8, child_8, parent_9, child_9]);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(idle_batch, cx);
            assert!(
                app.thread_subscribed_for_test("parent-8"),
                "older cold parent #9 must be probed after 8 synchronized parents go idle"
            );
            assert!(
                app.thread_subscribed_for_test("parent-9"),
                "older cold parent #10 must be probed after 8 synchronized parents go idle"
            );
            assert!(
                app.thread("parent-8").is_none(),
                "cold probe #9 must not retain a full transcript"
            );
            app.apply_batch_for_test(
                vec![
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-8".into(),
                        generation: None,
                        item: background_subagent_event(
                            1,
                            "parent-8",
                            "task-8",
                            Some("child-8"),
                            None,
                            "running",
                        ),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-8".into(),
                        generation: None,
                        item: sync_item.clone(),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-9".into(),
                        generation: None,
                        item: empty_thread_snapshot_item("parent-9", 1),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-9".into(),
                        generation: None,
                        item: sync_item.clone(),
                    },
                ],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread must stay selected"
    );
    assert!(
        labelled(cx, window, "Working: Child 8"),
        "older cold parent #9 must update the visible sidebar"
    );
    assert!(
        labelled(cx, window, "Waiting: Parent 8"),
        "older cold parent #9 must show Waiting for its running child"
    );
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "child-9"),
        "settled cold parent #10 with no live subagents must keep its child hidden"
    );

    // A shell snapshot clears checked_agent_parents while parent-0..parent-7 remain subscribed and
    // synchronized: older cold parent #11 must still be probed instead of starved by the first 8.
    shell
        .threads
        .push(make_parent(10, false, "2026-12-16T07:00:00Z"));
    shell.threads.push(make_child(10, "2026-12-16T07:00:00Z"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(vec![shell_snapshot_event(100, &shell)], cx);
            assert!(
                app.thread_subscribed_for_test("parent-10"),
                "shell snapshot must not let 8 already-synchronized idle parents starve parent #11"
            );
            app.apply_batch_for_test(
                vec![
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-10".into(),
                        generation: None,
                        item: background_subagent_event(
                            1,
                            "parent-10",
                            "task-10",
                            Some("child-10"),
                            None,
                            "running",
                        ),
                    },
                    conn_client::ClientEvent::Thread {
                        thread_id: "parent-10".into(),
                        generation: None,
                        item: sync_item,
                    },
                ],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        labelled(cx, window, "Working: Child 10"),
        "older cold parent #11 must update the visible sidebar after shell snapshot"
    );
    assert!(
        labelled(cx, window, "Waiting: Parent 10"),
        "older cold parent #11 must show Waiting after shell snapshot"
    );

    // Late subagent records on an already-settled idle parent still update and clean up cleanly.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "parent-0".into(),
                    generation: None,
                    item: background_subagent_event(
                        2,
                        "parent-0",
                        "task-0",
                        Some("child-0"),
                        None,
                        "running",
                    ),
                }],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        labelled(cx, window, "Working: Child 0"),
        "late running subagent on already-settled parent must still show in visible sidebar"
    );
    assert!(
        labelled(cx, window, "Waiting: Parent 0"),
        "late running subagent on already-settled parent must mark parent Waiting"
    );

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![conn_client::ClientEvent::Thread {
                    thread_id: "parent-0".into(),
                    generation: None,
                    item: background_subagent_event(
                        3,
                        "parent-0",
                        "task-0",
                        Some("child-0"),
                        None,
                        "completed",
                    ),
                }],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert!(
        !labelled(cx, window, "Working: Child 0"),
        "terminal subagent on already-settled parent must clear child Working badge"
    );
    assert!(
        !labelled(cx, window, "Waiting: Parent 0"),
        "terminal subagent on already-settled parent must clear parent Waiting badge"
    );
    assert!(
        !sidebar_rows(cx, &app).iter().any(|id| id == "child-0"),
        "terminal subagent on already-settled parent must remove child row"
    );
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle"),
        "unrelated thread remains selected throughout"
    );
}
