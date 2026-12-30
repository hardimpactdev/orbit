//! Sidebar status dots and thread hover cards.

use conn_contract::from_json;
use conn_state::ShellState;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Quad, ScrollDelta,
    TestAppContext, point, px, size,
};
use serde_json::json;

use crate::app::ConnMacApp;

use super::{
    TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, ThreadSeedSpec, center_by_label, drag_row,
    fixture_server_config, has_label, kitchen_sink_shell, kitchen_sink_thread, labelled,
    make_thread_shell, mount_app, open_thread, orbit_filed_thread, release, render_frames,
    row_center,
};

/// The fill painted for the element at `bounds`, and its line, which GPUI may paint in pieces.
pub(super) fn painted_card(window: &gpui_kit::Window, bounds: Bounds<Pixels>) -> (Quad, Vec<Quad>) {
    let scale = window.scale_factor();
    let close = |a: Pixels, b: Pixels| f32::from(a - b).abs() <= 0.5;
    let boxes: Vec<Quad> = window
        .painted_quads()
        .into_iter()
        .filter(|quad| {
            let b = super::shell_cards::unscaled(quad, scale);
            close(b.left(), bounds.left())
                && close(b.top(), bounds.top())
                && close(b.right(), bounds.right())
                && close(b.bottom(), bounds.bottom())
        })
        .collect();
    match boxes.as_slice() {
        [fill, line @ ..] if !line.is_empty() => (*fill, line.to_vec()),
        other => panic!("a fill and a line at {bounds:?}, not {other:?}"),
    }
}

/// Both cards paint the lab's raised surface: the control fill, opaque, a 1px line and 10px
/// corners, in each theme.
#[gpui_kit::test]
fn hover_card_radius_matches_thread_details_card(cx: &mut TestAppContext) {
    use crate::panels::chrome::{bar_control_border, bar_fill};

    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.toggle_thread_details(window, cx));
    })
    .expect("mounted window");
    for (theme_id, line) in [
        ("dark-ocean", gpui_kit::hsla(0.0, 0.0, 1.0, 0.08)),
        ("conn-light", gpui_kit::hsla(0.0, 0.0, 0.0, 0.13)),
    ] {
        let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
        let tokens = conn_theme::Tokens::derive(&theme);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_tokens(tokens.clone(), cx);
                app.open_thread_hover_for_test("thread-pinned", cx);
            });
        });
        render_frames(cx, window);
        cx.update_window(window, |_, window, _| {
            let details = painted_card(window, window.find("thread-details-card").bounds());
            let hover = painted_card(window, window.find("sidebar-thread-hover-card").bounds());
            assert_eq!(bar_control_border(&tokens), line, "{theme_id}");
            assert_eq!(bar_fill(&tokens).a, 1.0, "{theme_id}: opaque");
            let scale = window.scale_factor();
            let corners = gpui_kit::Corners::all(px(10.0)).scale(scale);
            for (fill, outline) in [&details, &hover] {
                assert_eq!(fill.background, bar_fill(&tokens).into(), "{theme_id}");
                assert_eq!(fill.corner_radii, corners, "{theme_id}");
                for piece in outline {
                    assert_eq!(piece.border_color, line, "{theme_id}");
                    assert_eq!(
                        piece.border_widths,
                        gpui_kit::Edges::all(px(1.0)).scale(scale),
                        "{theme_id}"
                    );
                    assert_eq!(piece.corner_radii, corners, "{theme_id}");
                }
            }
        })
        .expect("mounted window");
    }
}

/// How much each card darkens what is under it, down from its edge: the hover card's shadow is the
/// details card's. Measured against a frame without the card, so what lies there does not count.
#[cfg(target_os = "macos")]
#[test]
fn hover_card_has_the_thread_details_cards_shadow() {
    let mut ctx = super::headless_shot_context();
    for theme_id in ["dark-ocean", "conn-light"] {
        let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
        let tokens = conn_theme::Tokens::derive(&theme);
        let (window, app) = crate::panels::shots::open(
            &mut ctx,
            &tokens.clone(),
            (1100.0, 900.0),
            move |window, cx| ConnMacApp::new(theme_id.into(), tokens, None, window, cx),
        );
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
            });
        });
        ctx.run_until_parked();
        ctx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .expect("the window is open");
        let plain = ctx.capture_screenshot(window).expect("a screenshot");
        let mut alphas = Vec::new();
        for id in ["thread-details-card", "sidebar-thread-hover-card"] {
            let details = id == "thread-details-card";
            ctx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    if details {
                        app.toggle_thread_details(window, cx);
                    } else {
                        app.open_thread_hover_for_test("thread-pinned", cx);
                    }
                });
            })
            .expect("the window is open");
            ctx.run_until_parked();
            let (bounds, scale) = ctx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    window.render_frame(cx);
                    (window.find(id).bounds(), window.scale_factor())
                })
                .expect("the window is open");
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            ctx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    if details {
                        app.toggle_thread_details(window, cx);
                    } else {
                        app.dismiss_thread_hover(cx);
                    }
                });
            })
            .expect("the window is open");
            let x = (f32::from(bounds.center().x) * scale) as u32;
            let at = |down: f32| {
                let y = ((f32::from(bounds.bottom()) + down) * scale) as u32;
                let sum = |image: &image::RgbaImage| {
                    // A few pixels beside each other even out the dither.
                    (x - 4..x + 4)
                        .flat_map(|x| image.get_pixel(x, y).0[..3].to_vec())
                        .map(f32::from)
                        .sum::<f32>()
                };
                1.0 - sum(&image) / sum(&plain)
            };
            alphas.push([2.0, 8.0, 16.0, 24.0, 32.0].map(at));
        }
        for (details, hover) in alphas[0].iter().zip(&alphas[1]) {
            assert!(
                (details - hover).abs() < 0.03,
                "{theme_id}: {alphas:?} differ"
            );
        }
        assert!(
            alphas[0][0] > 0.08,
            "{theme_id}: a shadow at all: {alphas:?}"
        );
    }
}

/// Rests the pointer on the row labelled `title` until its card shows.
fn rest_on_row(cx: &mut TestAppContext, window: AnyWindowHandle, title: &str) {
    let at = row_center(cx, window, title);
    let _ = cx.update_window(window, |_, window, cx| window.pointer_move(at, None, cx));
    cx.executor()
        .advance_clock(crate::sidebar::hover_card_state::OPEN_DELAY * 2);
    cx.run_until_parked();
    render_frames(cx, window);
}

/// The last row of a long list in a short window: its card stays inside the window at its widest,
/// lets the pointer through, and goes at once on a scroll, a menu, a press and a drag.
#[gpui_kit::test]
fn thread_hover_card_of_the_last_row_stays_in_bounds_and_out_of_the_way(cx: &mut TestAppContext) {
    const LAST: &str = "Last row";
    const SHORT_PX: f32 = 480.0;
    let title = format!(
        "{LAST} {}",
        "with a title far wider than the card ".repeat(4)
    );
    let card_label = format!("Thread preview: {title}");

    let (window, app) = mount_app(cx);
    let mut shell = kitchen_sink_shell();
    shell
        .threads
        .retain(|thread| thread.id == "thread-selected");
    for n in 0..20 {
        let id = format!("thread-row-{n}");
        let title = if n == 19 {
            title.clone()
        } else {
            format!("Row {n}")
        };
        let mut thread = make_thread_shell(ThreadSeedSpec {
            id: &id,
            project_id: "proj-parity",
            title: &title,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        });
        // The oldest is the last of the list.
        thread.created_at = format!("2026-11-21T{:02}:00:00.000Z", 23 - n);
        shell.threads.push(thread);
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.allow_gestures_offline_for_test();
            app.set_shell(shell, cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    cx.simulate_window_resize(window, size(px(TEST_WINDOW_WIDTH), px(SHORT_PX)));
    render_frames(cx, window);
    let scroll = |cx: &mut TestAppContext, by: f32| {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "sidebar-thread-scroll",
                ScrollDelta::Pixels(point(px(0.0), px(by))),
                cx,
            );
        })
        .expect("mounted window");
        render_frames(cx, window);
    };
    let away = point(px(TEST_WINDOW_WIDTH - 200.0), px(200.0));
    let leave = |cx: &mut TestAppContext| {
        let _ = cx.update_window(window, |_, window, cx| window.pointer_move(away, None, cx));
        render_frames(cx, window);
    };
    // The card's place does not depend on the row's: half a pixel up or down, it is the same.
    let mut row_tops = Vec::new();
    let mut place = |cx: &mut TestAppContext, up: f32| {
        leave(cx);
        scroll(cx, -5_000.0);
        scroll(cx, up);
        rest_on_row(cx, window, &title);
        let (row, card, composer) = cx
            .update_window(window, |_, window, _| {
                (
                    window.find_by_label(&title).bounds(),
                    window.find_by_label(&card_label).bounds(),
                    window.find("chat-composer-card").bounds(),
                )
            })
            .expect("mounted window");
        assert_eq!(card.left(), row.right() + px(4.0), "4px beside its row");
        assert_eq!(card.size.width, px(320.0), "as wide as it may be");
        assert_eq!(
            card.bottom(),
            px(SHORT_PX - 5.0),
            "it moves up only to stay 5px inside the window"
        );
        assert!(card.top() < row.top(), "{card:?} beside {row:?}");
        row_tops.push(row.top());
        (card, composer)
    };
    place(cx, 0.5);
    let (card, composer) = place(cx, 0.0);
    assert_eq!(row_tops[0] - row_tops[1], px(0.5), "the list moved the row");

    // A scroll takes it down at once.
    scroll(cx, 40.0);
    assert!(!labelled(cx, window, &card_label), "a scroll closes it");

    // The row's menu too.
    scroll(cx, -5_000.0);
    leave(cx);
    rest_on_row(cx, window, &title);
    assert!(labelled(cx, window, &card_label), "it opens again");
    super::click_row(cx, window, &title, MouseButton::Right);
    assert!(!labelled(cx, window, &card_label), "the menu closes it");
    let _ = cx.update_window(window, |_, window, cx| window.press("escape", cx));
    leave(cx);

    // What lies under the card takes the press.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_hover_for_test("thread-row-19", cx)
        });
    });
    render_frames(cx, window);
    let shared = card.intersect(&composer);
    assert!(
        shared.size.width > px(20.0) && shared.size.height > px(20.0),
        "the card lies over the composer: {card:?}, {composer:?}"
    );
    let root = cx.read(|cx| app.read(cx).root_focus_for_test());
    cx.update_window(window, |_, window, cx| {
        assert!(has_label(window, cx, &card_label));
        window.focus(&root, cx);
        let at = point(composer.left() + px(30.0), composer.top() + px(24.0));
        assert!(card.contains(&at), "{at:?} in {card:?}");
        window.pointer_move(at, None, cx);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(!root.is_focused(window), "the composer took the press");
    })
    .expect("mounted window");
    cx.update(|cx| app.update(cx, |app, cx| app.dismiss_thread_hover(cx)));

    // A row under its open card still drags and opens.
    leave(cx);
    rest_on_row(cx, window, &title);
    let from = row_center(cx, window, &title);
    let to = point(from.x, from.y - px(60.0));
    drag_row(cx, window, from, to);
    assert!(!labelled(cx, window, &card_label), "a drag closes it");
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test())
            .map(|(id, _)| id)
            .as_deref(),
        Some("thread-row-19")
    );
    let _ = cx.update_window(window, |_, window, cx| window.press("escape", cx));
    release(cx, window, from);
    leave(cx);
    rest_on_row(cx, window, &title);
    super::click_row(cx, window, &title, MouseButton::Left);
    assert!(!labelled(cx, window, &card_label), "a press closes it");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-row-19"));
}

#[gpui_kit::test]
fn sidebar_badges_have_a_10px_glyph_and_a_surface_ring(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            // Select a working thread so we assert both selected and unselected rows with dots.
            app.set_thread_for_test("thread-working-bg".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for (thread_id, label) in [("thread-working-bg","Working: Unselected background working thread"), ("thread-waiting","Waiting: Thread awaiting approval"), ("thread-failed","Failed: Failed thread card")] {
            let favicon = window
                .find_by_label(&format!("Thread mark: {thread_id}"))
                .bounds();
            let cutout = window
                .find_by_label(label)
                .bounds();
            let width = f32::from(cutout.size.width);
            let height = f32::from(cutout.size.height);
            assert!(
                (width - 13.0).abs() <= 0.5 && (height - 13.0).abs() <= 0.5,
                "{thread_id} status cutout must be 13x13 (10px icon + 1.5px ring on each side), got {width:.1}x{height:.1}"
            );
            let center_x = f32::from(cutout.center().x);
            let center_y = f32::from(cutout.center().y);
            let expected_x = f32::from(favicon.right()) - 1.0;
            let expected_y = f32::from(favicon.top()) + 1.0;
            assert!(
                (center_x - expected_x).abs() <= 0.75 && (center_y - expected_y).abs() <= 0.75,
                "{thread_id} cutout center must sit on the icon corner (half-width/half-height) = ({expected_x:.1}, {expected_y:.1}), got ({center_x:.1}, {center_y:.1})"
            );
        }
    });
}

#[gpui_kit::test]
fn thread_hover_card_opens_for_the_hovered_row_and_closes_for_menus(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let card = "Thread preview: Pinned active thread";
    assert!(
        !cx.update_window(window, |_, w, cx| has_label(w, cx, card))
            .unwrap_or(true)
    );

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_hover_for_test("thread-pinned", cx)
        });
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_hover.open_for().map(str::to_owned)),
        Some("thread-pinned".to_owned())
    );
    // The first frame measures the row; the card shows once that frame has re-rendered.
    for _ in 0..3 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
    assert!(
        cx.update_window(window, |_, w, cx| has_label(w, cx, card))
            .unwrap_or(false),
        "an open hover state must render the flyout inside the hovered row: {:?}",
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.elements()
                .iter()
                .filter_map(|e| e.label().map(str::to_owned))
                .collect::<Vec<_>>()
        })
    );

    // A right-click opens the Thread Actions menu and must take the flyout down.
    let row_pt = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Selected kitchen-sink thread")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate sidebar thread row: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_down(row_pt, MouseButton::Right, cx);
        window.pointer_up(row_pt, MouseButton::Right, cx);
        window.render_frame(cx);
    });
    assert!(
        !cx.update_window(window, |_, w, cx| has_label(w, cx, card))
            .unwrap_or(true),
        "opening the thread menu must close the hover flyout"
    );
}

#[test]
fn hover_card_model_lists_only_the_fields_the_thread_has() {
    use conn_contract::OrchestrationV2ProviderFailureClass as FailureClass;

    use conn_state::providers::ModelCatalog;

    use crate::sidebar::hover_card_state::{HoverError, hover_card_model};

    let shell = kitchen_sink_shell();
    let mut thread = shell
        .threads
        .iter()
        .find(|t| t.id == "thread-selected")
        .cloned()
        .expect("kitchen-sink thread");
    let project =
        crate::sidebar::ThreadProject::Conn(shell.project("proj-parity").expect("project"));

    let plain = hover_card_model(&thread, project, None, &ModelCatalog::default());
    assert_eq!(plain.project, "conn-gpui");
    assert_eq!(plain.branch.as_deref(), Some("feat/parity-check"));
    assert_eq!(plain.model, "claude-sonnet-4-6");
    assert_eq!(plain.environment, None);
    assert_eq!(plain.subagents, None);
    assert_eq!(plain.handed_off_from, None);
    assert_eq!(plain.error, None);
    assert!(plain.pull_requests.is_empty());

    thread.subagent_count = Some(2);
    thread.provider_instance_history = Some(Some(vec![
        "codex".to_owned(),
        thread.provider_instance_id.clone(),
    ]));
    thread.last_error = Some(Some("boom".to_owned()));
    thread.last_error_class = Some(Some(FailureClass::UsageLimit));
    let rich = hover_card_model(&thread, project, Some("Mac mini"), &ModelCatalog::default());
    assert_eq!(rich.environment.as_deref(), Some("Mac mini"));
    assert_eq!(rich.subagents, Some(2));
    assert_eq!(rich.handed_off_from.as_deref(), Some("Codex"));
    assert_eq!(rich.error, Some(HoverError::UsageLimit));

    thread.last_error_class = Some(Some(FailureClass::ProviderError));
    assert_eq!(
        hover_card_model(&thread, project, None, &ModelCatalog::default()).error,
        Some(HoverError::Failed)
    );
    thread.last_error = Some(Some("  ".to_owned()));
    assert_eq!(
        hover_card_model(&thread, project, None, &ModelCatalog::default()).error,
        None
    );
}

/// One Claude provider whose models the hover card names the way the composer does.
fn claude_catalog() -> conn_state::providers::ModelCatalog {
    let provider = from_json(json!({
        "instanceId": "claude-default",
        "driver": "claudeAgent",
        "displayName": "Claude",
        "enabled": true,
        "installed": true,
        "status": "ready",
        "auth": {"status": "authenticated"},
        "checkedAt": "2026-11-21T00:00:00Z",
        "models": [{
            "slug": "claude-opus-5-5",
            "name": "Claude Opus 5.5",
            "isCustom": false,
            "capabilities": null
        }],
    }))
    .expect("a provider");
    conn_state::providers::ModelCatalog::from_providers(&[Some(provider)])
}

#[test]
fn hover_card_names_the_model_like_the_composer() {
    use conn_state::providers::ModelCatalog;

    use crate::sidebar::hover_card_state::hover_card_model;

    let mut thread = kitchen_sink_shell()
        .threads
        .iter()
        .find(|t| t.id == "thread-selected")
        .cloned()
        .expect("kitchen-sink thread");
    thread.model_selection.model = serde_json::Value::String("claude-opus-5-5".to_owned());
    let none = crate::sidebar::ThreadProject::None;
    let named = hover_card_model(&thread, none, None, &claude_catalog());
    assert_eq!(named.model, "Opus 5.5");
    // A model the catalog lacks keeps its slug.
    let unknown = hover_card_model(&thread, none, None, &ModelCatalog::default());
    assert_eq!(unknown.model, "claude-opus-5-5");
}

/// Runs one scripted Hub `project-sync` read covering the primary environment.
fn sync_hub_projects(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    projects: &[(i64, &str, &str, serde_json::Value)],
    filings: &[(&str, i64)],
) {
    let env = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    hub.push_json(&super::sidebar::project_sync_json(&env, projects, filings));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.install_project_sync_for_test(hub);
            app.run_project_sync_for_test(cx);
        });
    });
}

/// The row and the hover card show the same project: the Hub's Orbit Project filing first,
/// then the Conn project, else `No project`. Conn Server's legacy `orbitProject` never overrides an
/// environment the Hub covers.
#[gpui_kit::test]
fn hover_card_shows_the_project_the_row_shows(cx: &mut TestAppContext) {
    use crate::sidebar::ThreadProject;
    use crate::sidebar::hover_card_state::hover_card_model;

    let spec = |id: &'static str, project_id: &'static str| ThreadSeedSpec {
        id,
        project_id,
        title: id,
        status: "completed",
        activity_run_status: None,
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    };
    // A short list, so every row is on screen.
    let parity = kitchen_sink_shell();
    let mut shell = ShellState::from_parts(parity.projects, Vec::new(), Vec::new(), Some(1));
    // Filed in Orbit only: the thread's Conn project is gone, as for a scratch thread.
    let orbit_only = make_thread_shell(spec("thread-orbit-only", "proj-gone"));
    // Filed in Orbit and also in a Conn project: the filing wins, as on the row.
    let both = make_thread_shell(spec("thread-orbit-both", "proj-parity"));
    // Conn Server still says 99, the Hub has no filing: the Conn project shows.
    let mut stale = make_thread_shell(spec("thread-stale", "proj-parity"));
    stale.orbit_project = Some(Some(conn_contract::OrbitProjectRef {
        id: 99,
        slug: "stale".to_owned(),
    }));
    let neither = make_thread_shell(spec("thread-neither", "proj-gone"));
    shell.threads.extend([orbit_only, both, stale, neither]);

    let expected = [
        ("thread-orbit-only", "Orbit HQ"),
        ("thread-orbit-both", "Orbit HQ"),
        ("thread-stale", "conn-gpui"),
        ("thread-neither", "No project"),
    ];
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test("thread-stale".to_owned(), kitchen_sink_thread(), cx);
        })
    });
    sync_hub_projects(
        cx,
        &app,
        &[(
            12,
            "orbit",
            "Orbit HQ",
            json!({"kind": "emoji", "emoji": "🛰"}),
        )],
        &[("thread-orbit-only", 12), ("thread-orbit-both", 12)],
    );
    for (id, name) in expected {
        cx.read(|cx| {
            let shell = app.read(cx).shell();
            let thread = shell.find_thread(id).expect("thread");
            let project = ThreadProject::of(shell, thread, shell.project(&thread.project_id));
            assert_eq!(project.name(), name, "{id}");
            let catalog = conn_state::providers::ModelCatalog::default();
            assert_eq!(
                hover_card_model(thread, project, None, &catalog).project,
                name,
                "{id}: the card model"
            );
        });
        cx.update(|cx| app.update(cx, |app, cx| app.open_thread_hover_for_test(id, cx)));
        // The row is measured, then the card is laid out beside it.
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
        assert!(
            labelled(cx, window, &format!("Project {name}")),
            "{id}: the card names the project {name}"
        );
    }
}

#[gpui_kit::test]
fn hover_card_shows_the_orbit_project_and_the_model_name_the_composer_shows(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    let parity = kitchen_sink_shell();
    let shell = ShellState::from_parts(
        parity.projects,
        vec![orbit_filed_thread()],
        Vec::new(),
        Some(1),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_server_config_for_test(fixture_server_config(), cx);
        })
    });
    // Conn Server's metadata says `orbit`; the Hub files it under 12 by its own name and icon.
    sync_hub_projects(
        cx,
        &app,
        &[(
            12,
            "orbit",
            "Orbit Platform",
            json!({"kind": "monogram", "text": "OP", "color": "violet"}),
        )],
        &[("thread-orbit-filed", 12)],
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_hover_for_test("thread-orbit-filed", cx)
        })
    });
    for _ in 0..3 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
    assert!(labelled(cx, window, "Project Orbit Platform"));
    assert!(!labelled(cx, window, "Project No project"));
    assert!(labelled(cx, window, "Model Opus 5.5"));
}

#[gpui_kit::test]
fn thread_hover_card_top_is_level_with_the_hovered_row(cx: &mut TestAppContext) {
    use conn_state::providers::ModelCatalog;

    use crate::sidebar::hover_card_state::{card_height, hover_card_model};

    let (window, app) = mount_app(cx);
    let mut shell = kitchen_sink_shell();
    let prs: Vec<conn_contract::ThreadPullRequestLink> = (0..40)
        .map(|n| {
            from_json(json!({
                "host": "github.com", "repository": "a/b", "number": n,
                "url": "https://example.test/pr", "source": "manual",
                "linkedAt": "2026-11-22T15:00:00.000Z", "snapshot": null, "stack": null
            }))
            .expect("pull request link")
        })
        .collect();
    for thread in shell.threads.iter_mut().filter(|t| t.id == "thread-failed") {
        thread.pull_requests = Some(prs.clone());
    }
    let thread = shell
        .threads
        .iter()
        .find(|t| t.id == "thread-failed")
        .cloned()
        .expect("thread");
    let model = hover_card_model(
        &thread,
        crate::sidebar::ThreadProject::Conn(shell.project("proj-parity").expect("project")),
        None,
        &ModelCatalog::default(),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
            app.open_thread_hover_for_test("thread-failed", cx);
        });
    });
    let (row, card) = cx
        .update_window(window, |_, w, cx| {
            for _ in 0..3 {
                w.render_frame(cx);
            }
            (
                w.find_by_label("Failed thread card").bounds(),
                w.find_by_label("Thread preview: Failed thread card")
                    .bounds(),
            )
        })
        .expect("window");
    assert_eq!(
        card.top(),
        row.top(),
        "card top {:?} must sit level with the row top {:?}, not slide up the window",
        card.top(),
        row.top()
    );
    assert_eq!(
        card.left(),
        row.right() + px(4.0),
        "card must open 4px to the right of the row"
    );
    assert!(
        f32::from(card.bottom()) <= TEST_WINDOW_HEIGHT - 4.0,
        "card must stay inside the window"
    );
    // The pure height estimate that trims the list matches the laid-out card.
    let lines =
        ((f32::from(card.size.height) - card_height(&model, 0) - 17.0) / 26.0).round() as usize;
    let estimated = card_height(&model, lines);
    assert!(
        (estimated - f32::from(card.size.height)).abs() <= 1.0,
        "estimated {estimated} vs laid-out {:?} with {lines} lines",
        card.size.height
    );
}

#[gpui_kit::test]
fn a_threads_linked_issues_are_in_the_hover_card_and_not_on_the_row(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = kitchen_sink_shell();
    let issue = |key: &str| {
        json!({
            "tracker": "github", "host": "github.com", "scope": "nckrtl/conn", "key": key,
            "projectId": "p", "url": "https://github.com/nckrtl/conn/issues/1", "source": "agent",
            "linkedAt": "2026-11-23T10:00:00.000Z", "displayKey": format!("#{key}"), "title": "t"
        })
    };
    for thread in &mut shell.threads {
        if thread.id == "thread-pinned" {
            let mut value = serde_json::to_value(&*thread).expect("a thread serializes");
            value["issues"] = json!([issue("1"), issue("2"), issue("3")]);
            *thread = from_json(value).expect("a thread with issues decodes");
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    assert!(
        !cx.update_window(window, |_, w, cx| has_label(w, cx, "3 linked issues"))
            .unwrap_or(true),
        "the row no longer shows the linked issues"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_thread_hover_for_test("thread-pinned", cx)
        });
    });
    for _ in 0..3 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
    assert!(
        cx.update_window(window, |_, w, cx| has_label(w, cx, "3 linked issues"))
            .unwrap_or(false),
        "the hover card lists them"
    );
}
