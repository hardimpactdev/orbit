//! The shell's cards in every layout: their place, corners and edges, the gaps between them, the
//! resize handles over the gaps, and the corners what a card shows leaves free.

use conn_state::RightPanelTab;
use conn_theme::Tokens;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Point, Quad,
    TestAppContext, point, px, size,
};

use crate::app::ConnMacApp;
use crate::shell::{INNER_BORDER_PX, PANEL_GAP_PX, card_corners};
use crate::theme::hsla;

use super::{
    TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, headless_shot_context, mount_two_thread_app,
    render_frames, two_project_shell,
};

const HANDLES: [&str; 2] = ["Resize sidebar", "Resize panel"];

fn theme(theme_id: &str) -> Tokens {
    Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a built-in theme"))
}

/// Puts the window in one layout: the thread list, the right panel, and the panel maximized.
fn lay_out(
    app: &mut ConnMacApp,
    layout: (bool, bool, bool),
    cx: &mut gpui_kit::Context<'_, ConnMacApp>,
) {
    let (sidebar, panel, maximized) = layout;
    if app.layout().sidebar_open != sidebar {
        app.toggle_sidebar(cx);
    }
    if app.layout().right_panel_open != panel {
        app.toggle_right_panel(cx);
    }
    if app.right_panel_state_for_test().0 != maximized {
        app.toggle_right_panel_maximized(cx);
    }
}

fn unscaled(quad: &Quad, scale: f32) -> Bounds<Pixels> {
    let at = |v: gpui_kit::ScaledPixels| px(v.as_f32() / scale);
    Bounds::from_corners(
        point(at(quad.bounds.left()), at(quad.bounds.top())),
        point(at(quad.bounds.right()), at(quad.bounds.bottom())),
    )
}

/// The card edges in the last frame, from left to right: the quads with the shell's top corners.
fn cards(window: &gpui_kit::Window, tokens: &Tokens) -> Vec<(Bounds<Pixels>, Quad)> {
    let scale = window.scale_factor();
    let top = card_corners(&conn_theme::ShellGeometry::default()).top_left;
    let mut cards: Vec<_> = window
        .painted_quads()
        .into_iter()
        .filter(|quad| {
            quad.border_color == hsla(tokens.shell_inner_border)
                && quad.corner_radii.top_left == top.scale(scale)
        })
        .map(|quad| (unscaled(&quad, scale), quad))
        .collect();
    let place = |b: &Bounds<Pixels>| (f32::from(b.left()), f32::from(b.top()));
    cards.sort_by(|a, b| {
        place(&a.0)
            .partial_cmp(&place(&b.0))
            .expect("finite places")
    });
    // GPUI paints an edge without a fill in bands, each with the whole edge's bounds.
    cards.dedup_by(|a, b| a.0 == b.0);
    cards
}

fn has_handle(window: &gpui_kit::Window, label: &str) -> bool {
    window.try_find_by_label(label).is_some()
}

#[gpui_kit::test]
fn every_card_has_24px_top_and_14px_bottom_corners_and_one_edge_in_every_layout(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(RightPanelTab::Files, cx)
        });
    });
    let sidebar_w = conn_state::SIDEBAR_DEFAULT_WIDTH;
    let wide = TEST_WINDOW_WIDTH;
    let panel_left = wide - conn_state::RIGHT_PANEL_DEFAULT_WIDTH;
    let list = (4.0, sidebar_w, 44.0);
    // (window width, (thread list, right panel, maximized), each card's left, right and top).
    let layouts = [
        (
            wide,
            (true, false, false),
            vec![list, (sidebar_w + 4.0, wide - 4.0, 44.0)],
        ),
        (
            wide,
            (true, true, false),
            vec![
                list,
                (sidebar_w + 4.0, panel_left - 4.0, 44.0),
                (panel_left, wide - 4.0, 44.0),
            ],
        ),
        (wide, (false, false, false), vec![(4.0, wide - 4.0, 44.0)]),
        (
            wide,
            (false, true, false),
            vec![
                (4.0, panel_left - 4.0, 44.0),
                (panel_left, wide - 4.0, 44.0),
            ],
        ),
        (wide, (false, true, true), vec![(4.0, wide - 4.0, 44.0)]),
        (
            wide,
            (true, true, true),
            vec![list, (sidebar_w + 4.0, wide - 4.0, 44.0)],
        ),
        // Narrow: the thread fills the window, the others lie over it with an inset all round.
        (700.0, (false, false, false), vec![(4.0, 696.0, 44.0)]),
        (
            700.0,
            (true, true, false),
            vec![(4.0, 229.0, 44.0), (4.0, 696.0, 44.0), (394.0, 696.0, 88.0)],
        ),
        (
            700.0,
            (true, true, true),
            vec![(4.0, 229.0, 44.0), (4.0, 696.0, 44.0)],
        ),
    ];
    for theme_id in ["dark-ocean", "conn-light"] {
        let tokens = theme(theme_id);
        cx.update(|cx| app.update(cx, |app, cx| app.set_tokens(tokens.clone(), cx)));
        for (width, layout, expected) in &layouts {
            let at = format!("{theme_id} {width} {layout:?}");
            cx.update(|cx| app.update(cx, |app, cx| lay_out(app, *layout, cx)));
            cx.simulate_window_resize(window, size(px(*width), px(TEST_WINDOW_HEIGHT)));
            render_frames(cx, window);
            cx.update_window(window, |_, window, _| {
                let scale = window.scale_factor();
                let shown = cards(window, &tokens);
                let mut places: Vec<_> = shown
                    .iter()
                    .map(|(b, _)| {
                        assert_eq!(b.bottom(), px(TEST_WINDOW_HEIGHT - 4.0), "{at}");
                        (
                            f32::from(b.left()),
                            f32::from(b.right()),
                            f32::from(b.top()),
                        )
                    })
                    .collect();
                places.sort_by(|a, b| a.partial_cmp(b).expect("finite places"));
                assert_eq!(&places, expected, "{at}");
                for (_, card) in &shown {
                    assert_eq!(
                        card.corner_radii,
                        card_corners(&conn_theme::ShellGeometry::default()).scale(scale),
                        "{at}"
                    );
                    let edges = &card.border_widths;
                    for edge in [edges.top, edges.right, edges.bottom, edges.left] {
                        assert_eq!(edge, px(INNER_BORDER_PX).scale(scale), "{at}");
                    }
                }
                // Nothing is drawn in a gap: no line, below the header or in it.
                let gaps = places
                    .windows(2)
                    .filter(|pair| pair[1].0 - pair[0].1 == 4.0);
                for gap in gaps {
                    let line = window.painted_quads().into_iter().find(|quad| {
                        let b = unscaled(quad, scale);
                        f32::from(b.left()) >= gap[0].1 && f32::from(b.right()) <= gap[1].0
                    });
                    assert!(line.is_none(), "{at}: a line in the gap {line:?}");
                }
                let beside = *width == wide;
                let (sidebar, panel, maximized) = *layout;
                assert_eq!(has_handle(window, HANDLES[0]), beside && sidebar, "{at}");
                assert_eq!(
                    has_handle(window, HANDLES[1]),
                    beside && panel && !maximized,
                    "{at}"
                );
            })
            .expect("the window is open");
        }
    }
}

fn handle(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> Bounds<Pixels> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find_by_label(label).bounds()
    })
    .expect("the window is open")
}

fn drag(cx: &mut TestAppContext, window: AnyWindowHandle, from: Point<Pixels>, dx: f32) {
    let to = from + point(px(dx), px(0.0));
    cx.update_window(window, |_, window, cx| {
        window.pointer_move(from, None, cx);
        window.pointer_down(from, MouseButton::Left, cx);
        window.render_frame(cx);
        window.pointer_move(to, Some(MouseButton::Left), cx);
        window.render_frame(cx);
        window.pointer_up(to, MouseButton::Left, cx);
        window.render_frame(cx);
        window.render_frame(cx);
    })
    .expect("the window is open");
}

fn widths(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> (f32, f32) {
    cx.read(|cx| {
        let layout = app.read(cx).layout();
        (layout.sidebar_width, layout.right_panel_width)
    })
}

/// The thread list, thread and right panel fill the window with one gap between each two.
fn assert_cards_abut(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    let tokens = cx.read(|cx| app.read(cx).tokens_for_test().clone());
    cx.update_window(window, |_, window, _| {
        let shown = cards(window, &tokens);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0].0.left(), px(4.0));
        assert_eq!(shown[2].0.right(), window.viewport_size().width - px(4.0));
        for pair in shown.windows(2) {
            assert_eq!(pair[1].0.left() - pair[0].0.right(), px(PANEL_GAP_PX));
        }
    })
    .expect("the window is open");
}

#[gpui_kit::test]
fn gap_drag_preserves_panel_bounds(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-other", cx);
            app.add_right_panel_tab(RightPanelTab::Browser, cx);
            lay_out(app, (true, true, false), cx);
        });
    });
    render_frames(cx, window);
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    for (index, label) in HANDLES.into_iter().enumerate() {
        let focused = cx
            .update_window(window, |_, window, cx| {
                composer.update(cx, |composer, cx| composer.focus_input(window, cx));
                window.focused(cx)
            })
            .expect("the window is open");
        assert!(focused.is_some());
        let gap_left = |(sidebar, panel): (f32, f32)| {
            if index == 0 {
                sidebar
            } else {
                TEST_WINDOW_WIDTH - panel - PANEL_GAP_PX
            }
        };
        let moved = |before: (f32, f32), after: (f32, f32)| gap_left(after) - gap_left(before);
        // The handle is the gap and 4px of each card, from under the header to the cards' end.
        let place = handle(cx, window, label);
        assert_eq!(
            place.left(),
            px(gap_left(widths(cx, &app)) - 4.0),
            "{label}"
        );
        assert_eq!(place.size.width, px(12.0), "{label}");
        assert_eq!(
            (place.top(), place.bottom()),
            (px(44.0), px(TEST_WINDOW_HEIGHT - 4.0)),
            "{label}: the header's controls stay free"
        );
        // It drags from every part of it, also over what the cards show there.
        for from in [0.5, 6.0, 11.5] {
            for dx in [-20.0, 20.0] {
                let place = handle(cx, window, label);
                let before = widths(cx, &app);
                drag(
                    cx,
                    window,
                    point(place.left() + px(from), place.center().y),
                    dx,
                );
                assert_eq!(moved(before, widths(cx, &app)), dx, "{label} from {from}");
                assert_cards_abut(cx, window, &app);
            }
        }
        // Both ends stop at the width limits, with the gaps kept.
        for dx in [-2000.0, 2000.0] {
            let from = handle(cx, window, label).center();
            drag(cx, window, from, dx);
            assert_cards_abut(cx, window, &app);
            let (sidebar, panel) = widths(cx, &app);
            assert!(
                (conn_state::SIDEBAR_MIN_WIDTH..=conn_state::SIDEBAR_MAX_WIDTH).contains(&sidebar)
            );
            assert!(panel >= conn_state::RIGHT_PANEL_MIN_WIDTH);
        }
        let now = cx
            .update_window(window, |_, window, cx| window.focused(cx))
            .expect("the window is open");
        assert_eq!(now, focused, "{label}: a drag leaves the keyboard alone");
        // 1px past the handle belongs to the card.
        for outside in [-1.0, 13.0] {
            let place = handle(cx, window, label);
            let before = widths(cx, &app);
            drag(
                cx,
                window,
                point(place.left() + px(outside), place.center().y),
                20.0,
            );
            assert_eq!(widths(cx, &app), before, "{label} from {outside}");
        }
    }

    // Collapse, maximize and restore: a handle is there only with its gap.
    for (layout, shown) in [
        ((false, true, false), [false, true]),
        ((true, true, true), [true, false]),
        ((false, true, true), [false, false]),
        ((true, true, false), [true, true]),
    ] {
        cx.update(|cx| app.update(cx, |app, cx| lay_out(app, layout, cx)));
        render_frames(cx, window);
        let found = cx
            .update_window(window, |_, window, _| {
                HANDLES.map(|label| has_handle(window, label))
            })
            .expect("the window is open");
        assert_eq!(found, shown, "{layout:?}");
    }
    assert_cards_abut(cx, window, &app);
}

#[gpui_kit::test]
fn a_wide_sidebar_gives_way_in_a_small_window_and_comes_back(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| lay_out(app, (true, true, false), cx)));
    render_frames(cx, window);
    let from = handle(cx, window, HANDLES[0]).center();
    drag(cx, window, from, 2000.0);
    let preferred = widths(cx, &app);
    assert_eq!(preferred.0, conn_state::SIDEBAR_MAX_WIDTH);
    let saved = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).saved_panel_widths_for_test());
    assert_eq!(saved(cx), (Some(preferred.0), None));
    let resize = |cx: &mut TestAppContext, width: f32| {
        cx.simulate_window_resize(window, size(px(width), px(TEST_WINDOW_HEIGHT)));
        render_frames(cx, window);
    };
    let drawn = |cx: &mut TestAppContext| -> Vec<f32> {
        let tokens = cx.read(|cx| app.read(cx).tokens_for_test().clone());
        cx.update_window(window, |_, window, _| {
            cards(window, &tokens)
                .iter()
                .map(|(card, _)| f32::from(card.size.width))
                .collect()
        })
        .expect("the window is open")
    };

    for width in [1100.0, 852.0, 844.0, 800.0, crate::MIN_WINDOW_WIDTH_PX] {
        resize(cx, width);
        assert_cards_abut(cx, window, &app);
        let shown = drawn(cx);
        assert!(shown[1] >= 184.0, "at {width} the thread shows: {shown:?}");
        let [list, panel] = HANDLES.map(|label| handle(cx, window, label));
        assert!(
            list.right() < panel.left(),
            "at {width}: {list:?} {panel:?}"
        );
        for (right_panel, place) in [(false, list), (true, panel)] {
            for from in [0.5, 6.0, 11.5] {
                // Each handle takes its own drag. One pressed and let go changes nothing.
                let at = point(place.left() + px(from), place.center().y);
                let dragged = cx
                    .update_window(window, |_, window, cx| {
                        window.pointer_move(at, None, cx);
                        window.pointer_down(at, MouseButton::Left, cx);
                        window.render_frame(cx);
                        let dragged = app.read(cx).dragged_gap_for_test();
                        let held = Some(MouseButton::Left);
                        window.pointer_move(at + point(px(0.0), px(9.0)), held, cx);
                        window.pointer_up(at, MouseButton::Left, cx);
                        window.render_frame(cx);
                        dragged
                    })
                    .expect("the window is open");
                assert_eq!(dragged, Some(right_panel), "at {width} from {from}");
            }
        }
    }
    // At the minimum neither card can shrink further, and trying to loses no width.
    for label in HANDLES {
        for dx in [-50.0, 50.0] {
            let before = drawn(cx);
            let from = handle(cx, window, label).center();
            drag(cx, window, from, dx);
            assert_eq!(drawn(cx), before, "{label} {dx}");
        }
    }
    resize(cx, TEST_WINDOW_WIDTH);
    assert_eq!(widths(cx, &app), preferred);
    assert_eq!(saved(cx), (Some(preferred.0), None));
    assert_eq!(
        drawn(cx)[0],
        preferred.0 - 4.0,
        "drawn at the preferred width again"
    );

    // Where there is room, each moves on its own, from the width shown.
    resize(cx, 1000.0);
    let before = drawn(cx);
    let from = handle(cx, window, HANDLES[0]).center();
    drag(cx, window, from, -100.0);
    let after = drawn(cx);
    assert_eq!(after[0], before[0] - 100.0);
    assert!(
        after[2] > before[2] && widths(cx, &app).1 == preferred.1,
        "the squeezed panel takes the room back, up to its own width"
    );
    let from = handle(cx, window, HANDLES[1]).center();
    drag(cx, window, from, 30.0);
    let last = drawn(cx);
    assert_eq!((last[0], last[2]), (after[0], after[2] - 30.0));
    assert_cards_abut(cx, window, &app);
}

#[gpui_kit::test]
fn a_focused_gap_shows_its_stripe_and_moves_with_the_arrow_keys(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| lay_out(app, (true, true, false), cx)));
    render_frames(cx, window);
    for (right_panel, label) in HANDLES.into_iter().enumerate() {
        let right_panel = right_panel == 1;
        let before = widths(cx, &app);
        cx.update_window(window, |_, window, cx| {
            let focus = app.read(cx).seam_focus_for_test(right_panel);
            window.focus(&focus, cx);
            window.press("right", cx);
            window.press("right", cx);
            window.press("left", cx);
            window.render_frame(cx);
            let place = window.find_by_label(label).bounds();
            let scale = window.scale_factor();
            let stripe = hsla(app.read(cx).tokens_for_test().muted_foreground);
            assert!(
                window.painted_quads().iter().any(|quad| {
                    let b = unscaled(quad, scale);
                    quad.background == stripe.into()
                        && b.left() == place.left() + px(4.0)
                        && b.size.width == px(PANEL_GAP_PX)
                        && b.size.height == place.size.height
                }),
                "{label}: the stripe fills the gap"
            );
        })
        .expect("the window is open");
        let after = widths(cx, &app);
        let expected = if right_panel {
            (before.0, before.1 - 8.0)
        } else {
            (before.0 + 8.0, before.1)
        };
        assert_eq!(after, expected, "{label}");
    }
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()),
        {
            let (sidebar, panel) = widths(cx, &app);
            (Some(sidebar), Some(panel))
        },
        "the widths are kept"
    );
}

/// A rectangle clips what a card shows, so an opaque fill in it could square off a corner.
#[cfg(target_os = "macos")]
#[test]
fn what_a_card_shows_leaves_its_corners_to_the_outer_shell() {
    let mut ctx = headless_shot_context();
    for theme_id in ["dark-ocean", "conn-light"] {
        let tokens = theme(theme_id);
        let (window, app) = crate::panels::shots::open(
            &mut ctx,
            &tokens.clone(),
            (1100.0, 420.0),
            move |window, cx| ConnMacApp::new(theme_id.into(), tokens, None, window, cx),
        );
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(two_project_shell(), cx);
                app.select_thread("thread-other", cx);
            });
        });
        for tab in [
            RightPanelTab::Files,
            RightPanelTab::Diff,
            RightPanelTab::Browser,
            RightPanelTab::Device,
            RightPanelTab::Database,
            RightPanelTab::PullRequests,
        ] {
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.add_right_panel_tab(tab.clone(), cx);
                    lay_out(app, (true, true, false), cx);
                });
            });
            ctx.run_until_parked();
            let (places, scale) = ctx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    window.render_frame(cx);
                    let tokens = app.read(cx).tokens_for_test().clone();
                    let places: Vec<_> = cards(window, &tokens).into_iter().map(|c| c.0).collect();
                    (places, window.scale_factor())
                })
                .expect("the window is open");
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            if let Some(dir) = std::env::var_os("CONN_SHELL_SHOTS_DIR") {
                let name = format!("{theme_id}-{tab:?}.png");
                image
                    .save(std::path::Path::new(&dir).join(name))
                    .expect("a saved PNG");
            }
            let pixel = |x: Pixels, y: Pixels| {
                *image.get_pixel((f32::from(x) * scale) as u32, (f32::from(y) * scale) as u32)
            };
            assert_eq!(places.len(), 3, "{theme_id} {tab:?}");
            let shell = pixel(places[0].right() + px(2.0), places[0].center().y);
            for (index, card) in places.iter().enumerate() {
                for (x, y) in [
                    (card.left() + px(1.0), card.top() + px(1.0)),
                    (card.right() - px(2.0), card.top() + px(1.0)),
                    (card.left() + px(1.0), card.bottom() - px(2.0)),
                    (card.right() - px(2.0), card.bottom() - px(2.0)),
                ] {
                    let corner = pixel(x, y);
                    // The composer's shadow may tint a corner by a shade; a fill is far off.
                    assert!(
                        (0..4).all(|c| corner.0[c].abs_diff(shell.0[c]) <= 2),
                        "{theme_id} {tab:?}: card {index} at {x:?}, {y:?}: {corner:?}, {shell:?}"
                    );
                }
            }
        }
    }
}
