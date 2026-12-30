//! The right panel's tab bar: the open tab lies whole between the bar's edges after everything that
//! changes the open tab, the tabs or the bar's width, and a bar scrolled by hand stays there until
//! one of them does.

use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, ScrollDelta,
    TestAppContext, point, px, size,
};
use serde_json::json;

use super::{mount_two_thread_app, panel_request, press, render_frames};
use crate::app::ConnMacApp;
use crate::panels::header::{surface_ax_slug, surface_label};

const TABS: [RightPanelTab; 7] = [
    RightPanelTab::Files,
    RightPanelTab::Diff,
    RightPanelTab::PullRequests,
    RightPanelTab::Database,
    RightPanelTab::Device,
    RightPanelTab::Browser,
    RightPanelTab::Terminal,
];

struct Bar {
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
}

impl Bar {
    fn update(
        &self,
        cx: &mut TestAppContext,
        f: impl FnOnce(&mut ConnMacApp, &mut gpui_kit::Context<'_, ConnMacApp>),
    ) {
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                f(app, cx);
                cx.notify();
            })
        });
        render_frames(cx, self.window);
    }

    fn set_width(&self, cx: &mut TestAppContext, width: f32) {
        self.update(cx, |app, _| app.set_drawer_and_width_for_test(false, width));
    }

    /// The bar's edges and every tab's.
    fn strip(&self, cx: &mut TestAppContext) -> (Bounds<Pixels>, Vec<Bounds<Pixels>>) {
        let names: Vec<String> = cx.read(|cx| {
            let tabs = self.app.read(cx).right_panel_tabs();
            let slugs = tabs
                .identified()
                .map(|(id, tab)| surface_ax_slug(id, tab, &surface_label(tab, &[])));
            slugs
                .enumerate()
                .map(|(place, slug)| format!("right-panel-tab-{place}-{slug}"))
                .collect()
        });
        cx.update_window(self.window, |_, window, _| {
            let tabs = names.into_iter().map(|name| window.find(name).bounds());
            (
                window.find("right-panel-tab-strip").bounds(),
                tabs.collect(),
            )
        })
        .expect("the window is open")
    }

    /// The bar, and the open tab with its place among the tabs.
    fn measure(&self, cx: &mut TestAppContext) -> (Bounds<Pixels>, Bounds<Pixels>, usize) {
        let place = cx.read(|cx| {
            let tabs = self.app.read(cx).right_panel_tabs();
            let open = tabs.active_id().expect("an open tab");
            tabs.ids().position(|id| id == open).expect("its place")
        });
        let (bar, tabs) = self.strip(cx);
        (bar, tabs[place], place)
    }

    fn assert_open_tab_is_whole(&self, cx: &mut TestAppContext, case: &str) {
        let (bar, tab, place) = self.measure(cx);
        let slack = px(0.02);
        assert!(
            tab.left() >= bar.left() - slack && tab.right() <= bar.right() + slack,
            "{case}: tab {place} at {:?} to {:?} in a bar from {:?} to {:?}",
            tab.left(),
            tab.right(),
            bar.left(),
            bar.right(),
        );
    }

    fn scroll(&self, cx: &mut TestAppContext, by: f32) {
        cx.update_window(self.window, |_, window, cx| {
            let delta = ScrollDelta::Pixels(point(px(by), px(0.0)));
            window.scroll("right-panel-tab-strip", delta, cx);
        })
        .expect("the window is open");
        render_frames(cx, self.window);
    }

    /// Scrolls to the bar's start by hand. The open tab is out of view then.
    fn scroll_away(&self, cx: &mut TestAppContext) -> Bounds<Pixels> {
        self.scroll(cx, 2_000.0);
        let (bar, tab, _) = self.measure(cx);
        assert!(
            tab.right() > bar.right(),
            "scrolled away: {tab:?} in {bar:?}"
        );
        tab
    }

    fn browser(
        &self,
        cx: &mut TestAppContext,
    ) -> gpui_kit::WeakEntity<crate::panels::BrowserPanelHandle> {
        cx.update(|cx| {
            let app = self.app.read(cx);
            let id = app
                .right_panel_tabs()
                .browser_ids()
                .last()
                .expect("a browser");
            app.browser_weak_for_test(id, cx).expect("it is mounted")
        })
    }
}

/// Seven panels at 900px with the last one open.
fn seven_panels(cx: &mut TestAppContext) -> Bar {
    let (window, app) = mount_two_thread_app(cx);
    let bar = Bar { window, app };
    bar.update(cx, |app, cx| {
        app.run_terminals_on_servers_for_test();
        app.learn_primary_environment_for_test("nick", cx);
        app.select_thread("thread-selected", cx);
    });
    for tab in TABS {
        bar.update(cx, |app, cx| app.add_right_panel_tab(tab, cx));
    }
    bar.set_width(cx, 900.0);
    bar
}

#[gpui_kit::test]
fn the_open_panel_tab_stays_whole_in_view(cx: &mut TestAppContext) {
    let bar = seven_panels(cx);
    bar.assert_open_tab_is_whole(cx, "at 900px");
    bar.set_width(cx, 360.0);
    bar.assert_open_tab_is_whole(cx, "narrowed to 360px");
    for width in [420.0, 900.0, 500.0, 360.0] {
        bar.set_width(cx, width);
        bar.assert_open_tab_is_whole(cx, &format!("{width}px"));
    }

    // Selected with the pointer: the tab that shows in part at the bar's start.
    let (strip, tabs) = bar.strip(cx);
    let part = tabs
        .iter()
        .position(|tab| tab.left() < strip.left() && tab.right() > strip.left() + px(4.0))
        .expect("a tab that shows in part");
    cx.update_window(bar.window, |_, window, cx| {
        let at = point(strip.left() + px(2.0), strip.center().y);
        window.pointer_move(at, None, cx);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
    })
    .expect("the window is open");
    render_frames(cx, bar.window);
    assert_eq!(bar.measure(cx).2, part);
    bar.assert_open_tab_is_whole(cx, "selected with the pointer");

    // Selected with the keyboard: the + menu's letters.
    for (key, tab) in [("f", RightPanelTab::Files), ("t", RightPanelTab::Terminal)] {
        let root = cx.read(|cx| bar.app.read(cx).root_focus_for_test());
        cx.update_window(bar.window, |_, window, cx| window.focus(&root, cx))
            .expect("the window is open");
        press(cx, bar.window, "cmd-t");
        render_frames(cx, bar.window);
        press(cx, bar.window, key);
        render_frames(cx, bar.window);
        let open = cx.read(|cx| bar.app.read(cx).right_panel_tabs().active().cloned());
        assert_eq!(open, Some(PanelSurface::Kind(tab)));
        bar.assert_open_tab_is_whole(cx, &format!("the {key} key"));
    }

    // Selected by an agent.
    for panel in ["files", "terminal"] {
        let request = panel_request(json!({
            "requestId": format!("req-{panel}"),
            "threadId": "thread-selected",
            "panel": panel,
            "focusWindow": false,
        }));
        bar.update(cx, |app, cx| {
            drop(app.dispatch_agent_panel_request_for_test(request, None, cx));
        });
        bar.assert_open_tab_is_whole(cx, &format!("an agent's {panel}"));
    }

    // A tab before it closes, one opens, and it closes itself.
    bar.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Kind(RightPanelTab::Diff), cx);
    });
    bar.assert_open_tab_is_whole(cx, "a tab before it closed");
    bar.update(cx, |app, cx| {
        app.add_right_panel_tab(RightPanelTab::Browser, cx);
    });
    bar.assert_open_tab_is_whole(cx, "a new tab");
    let page = bar.browser(cx);
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.title_changed_for_test("A page with a much longer title", cx);
        })
    })
    .expect("the browser is there");
    render_frames(cx, bar.window);
    assert_eq!(
        bar.measure(cx).1.size.width,
        px(160.0),
        "the title is longer"
    );
    bar.assert_open_tab_is_whole(cx, "a longer title");
    bar.update(cx, |app, cx| {
        let open = app.right_panel_tabs().active().cloned().expect("a tab");
        app.close_right_panel_tab(&open, cx);
    });
    bar.assert_open_tab_is_whole(cx, "the open tab closed");

    // Another thread's tabs, and back.
    for thread in ["thread-other", "thread-selected"] {
        bar.update(cx, |app, cx| {
            app.select_thread(thread, cx);
            if thread == "thread-other" {
                app.add_right_panel_tab(RightPanelTab::Files, cx);
            }
        });
        bar.set_width(cx, 360.0);
        bar.assert_open_tab_is_whole(cx, thread);
    }
}

/// In the smallest window with the thread list open the panel is 264px wide. The widest tab still
/// fits whole beside the header's controls, also beside a route in words, and nothing overlaps.
#[gpui_kit::test]
fn the_widest_open_tab_fits_the_narrowest_panel(cx: &mut TestAppContext) {
    const ROUTED: &str = "routed-addon";
    let bar = seven_panels(cx);
    let resize = |cx: &mut TestAppContext, width: f32| {
        let height = crate::MIN_WINDOW_HEIGHT_PX;
        cx.simulate_window_resize(bar.window, size(px(width), px(height)));
        // The first frame of the new width already has it right.
        cx.update_window(bar.window, |_, window, cx| window.render_frame(cx))
            .expect("the window is open");
        bar.assert_open_tab_is_whole(cx, &format!("the first frame at {width}px"));
        render_frames(cx, bar.window);
    };
    let assert_header = |cx: &mut TestAppContext, routed: bool, case: &str| {
        bar.assert_open_tab_is_whole(cx, case);
        let (strip, tab, _) = bar.measure(cx);
        assert_eq!(tab.size.width, px(160.0), "{case}");
        let window = bar.window;
        let controls = cx
            .update_window(window, |_, window, _| {
                let mut controls = vec![strip, window.find("right-panel-add-btn").bounds()];
                if routed {
                    let id = format!("right-panel-route-btn-{ROUTED}");
                    controls.push(window.find(id).bounds());
                }
                for label in ["Maximize right panel", "Toggle right panel"] {
                    controls.push(window.find_by_label(label).bounds());
                }
                controls
            })
            .expect("the window is open");
        for pair in controls.windows(2) {
            assert!(
                pair[0].right() <= pair[1].left() + px(0.02),
                "{case}: {pair:?}"
            );
        }
        let last = controls.last().expect("a control");
        let viewport = cx
            .update_window(window, |_, window, _| window.viewport_size().width)
            .expect("the window is open");
        assert!(last.right() <= viewport - px(4.0), "{case}: {last:?}");
        assert!(controls.iter().all(|c| c.size.width >= px(24.0)), "{case}");
        controls
    };

    // A page with a long title, between other tabs.
    bar.update(cx, |app, cx| {
        assert!(app.layout().sidebar_open);
        let browser = app.right_panel_tabs().browser_ids().last();
        app.select_right_panel_surface(PanelSurface::Browser(browser.expect("a browser")), cx);
    });
    let page = bar.browser(cx);
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.title_changed_for_test("A page with a much longer title", cx);
        })
    })
    .expect("the browser is there");
    render_frames(cx, bar.window);
    let roomy = assert_header(cx, false, "a page, wide");
    resize(cx, crate::MIN_WINDOW_WIDTH_PX);
    assert_header(cx, false, "a page, smallest window");
    // Scrolling by hand works there too, and stays.
    let away = bar.scroll_away(cx);
    render_frames(cx, bar.window);
    assert_eq!(bar.measure(cx).1, away);
    // A page that retitles itself changes how close the controls stand, and still moves nothing.
    for title in ["Short", "A page with a much longer title"] {
        cx.update(|cx| page.update(cx, |page, cx| page.title_changed_for_test(title, cx)))
            .expect("the browser is there");
        render_frames(cx, bar.window);
        let (strip, tab, _) = bar.measure(cx);
        assert!(tab.right() > strip.right(), "{title}: {tab:?}");
    }
    resize(cx, super::TEST_WINDOW_WIDTH);
    let again = assert_header(cx, false, "wide again");
    assert_eq!(again, roomy, "with room everything stands as designed");

    // A panel with a route in words and a long name.
    let mut addon = super::panels::registered_mission_control_addon();
    ROUTED.clone_into(&mut addon.manifest.id);
    "A panel with a long name".clone_into(&mut addon.manifest.name);
    addon.manifest.url = Some("https://a-long-instance-name.panel.example.test/".to_owned());
    bar.update(cx, |app, cx| {
        app.set_panel_addons_for_test(vec![addon], cx);
        app.select_right_panel_tab(RightPanelTab::Addon(ROUTED.to_owned()), cx);
    });
    let mut strip_at_420 = px(0.0);
    for (window, panel) in [
        (super::TEST_WINDOW_WIDTH, 900.0),
        (super::TEST_WINDOW_WIDTH, 420.0),
        (super::TEST_WINDOW_WIDTH, 360.0),
        (crate::MIN_WINDOW_WIDTH_PX, 360.0),
    ] {
        resize(cx, window);
        bar.set_width(cx, panel);
        let controls = assert_header(
            cx,
            true,
            &format!("a route, {panel}px in a {window}px window"),
        );
        if panel == 420.0 {
            strip_at_420 = controls[0].size.width;
        }
    }

    // Scrolled away by hand, then narrower. The route takes up the whole change, so the strip is
    // as wide as before, and the tab is back in the first frame all the same.
    resize(cx, super::TEST_WINDOW_WIDTH);
    for (from, to) in [(420.0, 360.0), (360.0, 420.0), (420.0, 400.0)] {
        bar.set_width(cx, from);
        let away = bar.scroll_away(cx);
        for _ in 0..3 {
            bar.update(cx, |_, _| {});
        }
        assert_eq!(bar.measure(cx).1, away, "a repaint at {from}px");
        cx.update(|cx| {
            bar.app.update(cx, |app, cx| {
                app.set_drawer_and_width_for_test(false, to);
                cx.notify();
            })
        });
        cx.update_window(bar.window, |_, window, cx| window.render_frame(cx))
            .expect("the window is open");
        bar.assert_open_tab_is_whole(cx, &format!("{from}px to {to}px, the first frame"));
        assert_eq!(bar.measure(cx).0.size.width, strip_at_420, "{to}px");
    }
}

#[gpui_kit::test]
fn a_tab_bar_scrolled_by_hand_stays_until_something_changes(cx: &mut TestAppContext) {
    let bar = seven_panels(cx);
    bar.set_width(cx, 360.0);
    let away = bar.scroll_away(cx);
    render_frames(cx, bar.window);
    let terminal = cx.read(|cx| {
        bar.app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .terminal_entity()
    });
    for _ in 0..5 {
        // Output repaints the terminal, and everything that shows it.
        cx.update(|cx| terminal.update(cx, |_, cx| cx.notify()));
        bar.update(cx, |_, _| {});
    }
    assert_eq!(bar.measure(cx).1, away, "a repaint moves nothing");
    // A page behind it that changes its title moves nothing either.
    let page = bar.browser(cx);
    for title in ["Inbox (1)", "Inbox (2) and a longer title"] {
        cx.update(|cx| page.update(cx, |page, cx| page.title_changed_for_test(title, cx)))
            .expect("the browser is there");
        render_frames(cx, bar.window);
        let (strip, tab, _) = bar.measure(cx);
        assert!(tab.right() > strip.right(), "{title}: {tab:?}");
    }

    bar.set_width(cx, 380.0);
    bar.assert_open_tab_is_whole(cx, "a new width");
    bar.scroll_away(cx);
    bar.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Kind(RightPanelTab::Files), cx);
    });
    bar.assert_open_tab_is_whole(cx, "a closed tab");
}

/// The first frames of a new window: its tabs come from the saved file.
#[gpui_kit::test]
fn the_open_panel_tab_is_in_view_after_a_relaunch(cx: &mut TestAppContext) {
    let dir =
        std::env::temp_dir().join(format!("conn-tab-bar-{}", crate::commands::new_thread_id()));
    let path = dir.join("thread-panels.json");
    let first = seven_panels(cx);
    first.update(cx, |app, cx| {
        app.set_thread_panels_path_for_test(path.clone(), cx);
        app.set_drawer_and_width_for_test(false, 360.0);
        app.save_thread_panels_for_test(cx);
    });
    assert!(path.exists());

    let (window, app) = mount_two_thread_app(cx);
    let bar = Bar { window, app };
    bar.update(cx, |app, cx| {
        app.run_terminals_on_servers_for_test();
        app.set_thread_panels_path_for_test(path.clone(), cx);
        app.learn_primary_environment_for_test("nick", cx);
        app.select_thread("thread-selected", cx);
    });
    assert_eq!(bar.measure(cx).2, TABS.len() - 1);
    bar.assert_open_tab_is_whole(cx, "relaunched");
    let _ = std::fs::remove_dir_all(dir);
}
