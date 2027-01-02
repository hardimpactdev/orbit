//! The shell's cards in every layout: their place, corners and fill, the gaps between them with the
//! dividers in the header, the resize handles over the gaps, and the corners what a card shows
//! leaves free.

use conn_state::RightPanelTab;
use conn_theme::Tokens;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Point, Quad,
    TestAppContext, point, px, size,
};

use crate::app::ConnMacApp;
use crate::shell::{PANEL_GAP_PX, card_fill};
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

pub(super) fn unscaled(quad: &Quad, scale: f32) -> Bounds<Pixels> {
    let at = |v: gpui_kit::ScaledPixels| px(v.as_f32() / scale);
    Bounds::from_corners(
        point(at(quad.bounds.left()), at(quad.bounds.top())),
        point(at(quad.bounds.right()), at(quad.bounds.bottom())),
    )
}

/// The cards in the last frame, from left to right, found by their fill alone.
pub(super) fn cards(window: &gpui_kit::Window, tokens: &Tokens) -> Vec<(Bounds<Pixels>, Quad)> {
    let scale = window.scale_factor();
    let end = window.viewport_size().height - px(4.0);
    let mut cards: Vec<_> = window
        .painted_quads()
        .into_iter()
        .filter(|quad| quad.background == hsla(card_fill(tokens)).into())
        .map(|quad| (unscaled(&quad, scale), quad))
        // In light a bar or a gutter inside a card has the same colour; none is as high.
        .filter(|(b, _)| b.bottom() == end && b.size.height > px(100.0))
        .collect();
    let place = |b: &Bounds<Pixels>| (f32::from(b.left()), f32::from(b.top()));
    cards.sort_by(|a, b| {
        place(&a.0)
            .partial_cmp(&place(&b.0))
            .expect("finite places")
    });
    cards
}

/// The short dividers in the window's header, from left to right.
fn dividers(window: &gpui_kit::Window, tokens: &Tokens) -> Vec<Bounds<Pixels>> {
    let scale = window.scale_factor();
    let mut dividers: Vec<_> = window
        .painted_quads()
        .into_iter()
        .filter(|quad| quad.background == hsla(tokens.shell_divider_header).into())
        .map(|quad| unscaled(&quad, scale))
        .filter(|b| b.size == size(px(1.0), px(16.0)))
        .collect();
    dividers.sort_by(|a, b| a.left().partial_cmp(&b.left()).expect("finite places"));
    dividers
}

fn has_handle(window: &gpui_kit::Window, label: &str) -> bool {
    window.try_find_by_label(label).is_some()
}

#[gpui_kit::test]
fn every_card_has_14px_corners_one_fill_and_no_outline_in_every_layout(cx: &mut TestAppContext) {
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
    // (window width, (thread list, right panel, maximized), each card's left, right and top). A
    // divider stands in every gap between two of them but the one beside a maximized panel.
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
                for (place, card) in &shown {
                    assert_eq!(
                        card.corner_radii,
                        gpui_kit::Corners::all(px(14.0)).scale(scale),
                        "{at}"
                    );
                    let outline = window.painted_quads().into_iter().find(|quad| {
                        let b = unscaled(quad, scale);
                        let edges = &quad.border_widths;
                        let line = [edges.top, edges.right, edges.bottom, edges.left]
                            .iter()
                            .any(|edge| edge.as_f32() > 0.0);
                        let around = [
                            b.left() - place.left(),
                            b.right() - place.right(),
                            b.top() - place.top(),
                            b.bottom() - place.bottom(),
                        ]
                        .iter()
                        .all(|apart| f32::from(*apart).abs() <= 1.0);
                        around && line && quad.border_color.a > 0.0
                    });
                    assert!(outline.is_none(), "{at}: a line around a card {outline:?}");
                }
                // Nothing is drawn in a gap but the divider in the header.
                let mut expected_dividers = Vec::new();
                let gaps = places
                    .windows(2)
                    .filter(|pair| pair[1].0 - pair[0].1 == 4.0);
                for gap in gaps {
                    let (from, to) = (gap[0].1, gap[1].0);
                    let divider =
                        Bounds::new(point(px(from + 1.5), px(14.0)), size(px(1.0), px(16.0)));
                    let drawn = window.painted_quads().into_iter().find(|quad| {
                        let b = unscaled(quad, scale);
                        // The outer shell is as wide as the window.
                        b.size.width < px(*width)
                            && f32::from(b.left()) < to
                            && f32::from(b.right()) > from
                            && b != divider
                    });
                    assert!(drawn.is_none(), "{at}: in the gap {drawn:?}");
                    if !layout.2 {
                        expected_dividers.push(divider);
                    }
                }
                assert_eq!(dividers(window, &tokens), expected_dividers, "{at}");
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
        // Back from its limit the gap moves at once, on the same drag.
        for (past, back) in [(-2000.0, 24.0), (2000.0, -24.0)] {
            let from = handle(cx, window, label).center();
            let held = Some(MouseButton::Left);
            let at = |dx: f32| from + point(px(dx), px(0.0));
            let (limit, returned) = cx
                .update_window(window, |_, window, cx| {
                    window.pointer_move(from, None, cx);
                    window.pointer_down(from, MouseButton::Left, cx);
                    window.render_frame(cx);
                    window.pointer_move(at(past), held, cx);
                    window.render_frame(cx);
                    let layout = app.read(cx).layout();
                    let limit = (layout.sidebar_width, layout.right_panel_width);
                    window.pointer_move(at(past + back), held, cx);
                    window.render_frame(cx);
                    let layout = app.read(cx).layout();
                    let returned = (layout.sidebar_width, layout.right_panel_width);
                    window.pointer_up(at(past + back), MouseButton::Left, cx);
                    window.render_frame(cx);
                    window.render_frame(cx);
                    (limit, returned)
                })
                .expect("the window is open");
            assert_eq!(moved(limit, returned), back, "{label} back from {past}");
            assert_cards_abut(cx, window, &app);
        }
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
        assert!(shown[1] >= 280.0, "at {width} the thread shows: {shown:?}");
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
fn a_focused_gap_shows_a_line_and_moves_with_the_arrow_keys(cx: &mut TestAppContext) {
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
            let muted = hsla(app.read(cx).tokens_for_test().muted_foreground);
            let lines = |window: &gpui_kit::Window| -> Vec<_> {
                window
                    .painted_quads()
                    .iter()
                    .filter(|quad| quad.background == muted.into())
                    .map(|quad| unscaled(quad, scale))
                    .filter(|b| b.top() == place.top() && b.size.height == place.size.height)
                    .collect()
            };
            assert_eq!(
                lines(window),
                [Bounds::new(
                    point(place.left() + px(5.0), place.top()),
                    size(px(2.0), place.size.height)
                )],
                "{label}: a 2px line in the middle of the gap"
            );
            // The pointer over the gap, and dragging it, draw nothing: only its shape changes.
            let at = place.center();
            window.pointer_move(at, None, cx);
            window.pointer_down(at, MouseButton::Left, cx);
            window.render_frame(cx);
            assert!(app.read(cx).dragged_gap_for_test() == Some(right_panel));
            assert_eq!(lines(window), [], "{label}: no line for the pointer");
            window.pointer_up(at, MouseButton::Left, cx);
            window.render_frame(cx);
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

/// What stands in the right panel while its corners are looked at.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// The tab as it opens, without a server.
    Tab(&'static str),
    FileTree,
    FileSource,
    FileTable,
    #[cfg(feature = "panel-database")]
    DatabaseRows,
    #[cfg(feature = "panel-web-toolbar")]
    DockedPage,
}

#[cfg(target_os = "macos")]
impl Shown {
    fn tab(self) -> RightPanelTab {
        match self {
            Self::Tab("diff") => RightPanelTab::Diff,
            Self::Tab("device") => RightPanelTab::Device,
            Self::Tab("mission-control") => {
                RightPanelTab::Addon(conn_state::MISSION_CONTROL_ADDON_ID.to_owned())
            }
            Self::Tab("browser") => RightPanelTab::Browser,
            Self::Tab(other) => panic!("no tab {other}"),
            Self::FileTree | Self::FileSource | Self::FileTable => RightPanelTab::Files,
            #[cfg(feature = "panel-database")]
            Self::DatabaseRows => RightPanelTab::Database,
            #[cfg(feature = "panel-web-toolbar")]
            Self::DockedPage => RightPanelTab::Browser,
        }
    }

    /// What is on screen once [`Self::fill`] took.
    fn content(self) -> Option<&'static str> {
        match self {
            Self::Tab(_) => None,
            Self::FileTree => Some("files-tree-scroll"),
            Self::FileSource => Some("files-php-editor-wrap"),
            Self::FileTable => Some("files-table"),
            #[cfg(feature = "panel-database")]
            Self::DatabaseRows => Some("db-results-across"),
            #[cfg(feature = "panel-web-toolbar")]
            Self::DockedPage => Some("browser-page-viewport"),
        }
    }

    /// Fills the open tab past the card's bottom.
    fn fill(self, app: &mut ConnMacApp, cx: &mut gpui_kit::Context<'_, ConnMacApp>) {
        let right = app.right_panel_for_test().clone();
        let numbered = |from: &str, to: &str| -> String {
            (0..200).map(|n| format!("{from}{n}{to}\n")).collect()
        };
        match self {
            Self::Tab(_) => {}
            Self::FileTree => right.read(cx).files_for_test().update(cx, |files, cx| {
                let entries = (0..60)
                    .map(|n| {
                        serde_json::from_value(serde_json::json!({
                            "path": format!("file-{n:02}.rs"),
                            "kind": "file",
                        }))
                        .expect("an entry")
                    })
                    .collect();
                files.set_tree_for_test("/tmp/orbit-parity", vec![("", entries)], &[], None);
                cx.notify();
            }),
            Self::FileSource => right.read(cx).files_for_test().update(cx, |files, cx| {
                files.show_rendered_for_test("src/lib.rs", &numbered("let n = ", ";"), cx);
                files.set_render_preview_for_test(false, cx);
            }),
            Self::FileTable => right.read(cx).files_for_test().update(cx, |files, cx| {
                files.show_rendered_for_test("rows.csv", &numbered("a,b,c,d,", ""), cx);
            }),
            #[cfg(feature = "panel-database")]
            Self::DatabaseRows => {
                let database = right.read(cx).database_for_test().expect("Database");
                database.update(cx, |database, cx| {
                    let token = database.begin_vault_load_for_test();
                    let connection = super::panels::unreachable_database();
                    database.finish_vault_load_for_test(token, vec![connection], cx);
                    database.choose_first_connection_for_test(cx);
                    let rows: Vec<_> = (0..60)
                        .map(|n| {
                            serde_json::from_value(serde_json::json!({ "id": n, "title": "Row" }))
                                .expect("a row")
                        })
                        .collect();
                    database.show_result_for_test(
                        (0..60).map(|n| format!("table_{n}")).collect(),
                        conn_database::api::DatabaseQueryResult {
                            columns: vec!["id".to_owned(), "title".to_owned()],
                            row_count: rows.len(),
                            rows,
                            truncated: false,
                            duration_ms: 1.0,
                        },
                        cx,
                    );
                });
            }
            #[cfg(feature = "panel-web-toolbar")]
            Self::DockedPage => {
                let id = app.right_panel_tabs().browser_ids().last().expect("a tab");
                let page = app
                    .browser_weak_for_test(id, cx)
                    .and_then(|page| page.upgrade())
                    .expect("Browser");
                page.update(cx, |page, cx| {
                    page.restore("https://example.test/", cx);
                    let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 255, 255]));
                    page.set_frame_for_test(
                        std::sync::Arc::new(gpui_kit::RenderImage::new(vec![image::Frame::new(
                            image,
                        )])),
                        cx,
                    );
                    page.laravel_toolbar().update(cx, |bar, cx| {
                        let page = serde_json::json!({ "request_id": "r1", "profiler": {} });
                        bar.on_page_update(serde_json::from_value(page).expect("a page"), cx);
                        assert!(bar.is_visible());
                    });
                    cx.notify();
                });
            }
        }
    }
}

/// A rectangle clips what a card shows, so an opaque fill in it could square off a corner. Every
/// pixel outside a card's curve is the outer shell's, with the panels full, at whole and
/// fractional widths, after each switch between them and with the pointer in either corner.
#[cfg(target_os = "macos")]
#[test]
fn what_a_card_shows_leaves_its_corners_to_the_outer_shell() {
    #[cfg(feature = "panel-web-toolbar")]
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(false));
    let mut ctx = headless_shot_context();
    let shown = [
        Shown::FileTree,
        Shown::Tab("diff"),
        Shown::FileSource,
        Shown::Tab("browser"),
        Shown::FileTable,
        Shown::Tab("device"),
        #[cfg(feature = "panel-database")]
        Shown::DatabaseRows,
        Shown::Tab("mission-control"),
        #[cfg(feature = "panel-web-toolbar")]
        Shown::DockedPage,
    ];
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
                app.select_thread("thread-selected", cx);
            });
        });
        for shown in shown {
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.add_right_panel_tab(shown.tab(), cx);
                    lay_out(app, (true, true, false), cx);
                });
            });
            ctx.run_until_parked();
            ctx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("the window is open");
            ctx.update(|cx| app.update(cx, |app, cx| shown.fill(app, cx)));
            for width in [560.0, 433.3] {
                ctx.update(|cx| {
                    app.update(cx, |app, cx| app.set_right_panel_width_for_test(width, cx));
                });
                ctx.run_until_parked();
                for right_corner in [false, true] {
                    let at = format!("{theme_id} {shown:?} {width} {right_corner}");
                    let (places, scale) = ctx
                        .update_window(window, |_, window, cx| {
                            window.render_frame(cx);
                            let tokens = app.read(cx).tokens_for_test().clone();
                            let places: Vec<_> =
                                cards(window, &tokens).into_iter().map(|c| c.0).collect();
                            assert_eq!(places.len(), 3, "{at}");
                            if let Some(id) = shown.content() {
                                assert!(window.try_find(id).is_some(), "{at}: no {id}");
                            }
                            // A row under the pointer has its hover fill.
                            let panel = places[2];
                            let x = if right_corner {
                                panel.right() - px(12.0)
                            } else {
                                panel.left() + px(12.0)
                            };
                            let pointer = point(x, panel.bottom() - px(12.0));
                            window.pointer_move(pointer, None, cx);
                            window.render_frame(cx);
                            window.render_frame(cx);
                            (places, window.scale_factor())
                        })
                        .expect("the window is open");
                    let image = ctx.capture_screenshot(window).expect("a screenshot");
                    if let Some(dir) = std::env::var_os("CONN_SHELL_SHOTS_DIR") {
                        let name = format!("{}.png", at.replace([' ', '(', ')', '"'], "-"));
                        image
                            .save(std::path::Path::new(&dir).join(name))
                            .expect("a saved PNG");
                    }
                    assert_corners_are_the_shells(&image, &places, scale, &at);
                }
            }
        }
    }
}

/// Every pixel in a corner of `cards` that is a device pixel or more outside the curve has the
/// outer shell's colour.
#[cfg(target_os = "macos")]
fn assert_corners_are_the_shells(
    image: &image::RgbaImage,
    cards: &[Bounds<Pixels>],
    scale: f32,
    at: &str,
) {
    let device = |v: Pixels| (f32::from(v) * scale).round();
    let gap = cards[0].right() + px(PANEL_GAP_PX / 2.0);
    let shell = *image.get_pixel(device(gap) as u32, device(cards[0].center().y) as u32);
    let radius = 14.0 * scale;
    for (index, card) in cards.iter().enumerate() {
        let (left, right) = (device(card.left()), device(card.right()));
        let (top, bottom) = (device(card.top()), device(card.bottom()));
        for down in 0..radius as u32 {
            for across in 0..radius as u32 {
                let (dx, dy) = (across as f32 + 0.5, down as f32 + 0.5);
                if (radius - dx).hypot(radius - dy) < radius + 1.0 {
                    continue;
                }
                for (x, y) in [
                    (left + dx, top + dy),
                    (right - dx, top + dy),
                    (left + dx, bottom - dy),
                    (right - dx, bottom - dy),
                ] {
                    let pixel = *image.get_pixel(x as u32, y as u32);
                    // The composer's shadow may tint a corner by a shade; a fill is far off.
                    assert!(
                        (0..4).all(|c| pixel.0[c].abs_diff(shell.0[c]) <= 2),
                        "{at}: card {index} at {x}, {y} of {card:?}: {pixel:?}, {shell:?}"
                    );
                }
            }
        }
    }
}
