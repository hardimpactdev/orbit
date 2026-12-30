//! A web panel's `--background` is the colour of the native cards beside it, and open, parked and
//! late pages all get the current one.

use std::sync::Arc;

use conn_state::RightPanelTab;
use gpui_kit::{AppContext as _, Entity, TestAppContext, px, size};
use serde_json::Value;

use crate::app::ConnMacApp;
use crate::panels::addons::{API_CLIENT_ADDON_ID, MISSION_CONTROL_ADDON_ID, set_test_panels_dir};
use crate::panels::web_panel::{TestPanelPages, WebPanelHost};

use super::{
    TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, hosted_panels_fetch, mount_two_thread_app,
    panels_load_errors::AnsweringPage, render_frames,
};

fn background(payload: &Value) -> String {
    payload["vars"]["--background"]
        .as_str()
        .expect("a --background")
        .to_owned()
}

fn page_of(
    app: &ConnMacApp,
    thread: &str,
    addon: &str,
    cx: &gpui_kit::App,
) -> Entity<WebPanelHost> {
    let owner = app.panel_owner_for_test(thread);
    app.right_panel_for_test()
        .read(cx)
        .owner_addon_host_for_test(&owner, addon)
        .expect("the web panel is mounted")
}

/// How often the page got the theme since the last call, and the `--background` it has.
fn themes(cx: &mut TestAppContext, page: &Entity<WebPanelHost>) -> (usize, String) {
    cx.run_until_parked();
    cx.read(|cx| {
        let page = page.read(cx);
        let delivered = page.take_deliveries_for_test();
        let pushes = delivered.iter().filter(|what| **what == "theme").count();
        (pushes, background(&page.theme_payload_for_test()))
    })
}

#[gpui_kit::test]
fn open_parked_and_late_web_panels_get_the_current_card_background(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let temp = tempfile::tempdir().expect("temp dir");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(AnsweringPage),
            loaded: false,
        });
    });
    let (window, app) = mount_two_thread_app(cx);
    let update =
        |cx: &mut TestAppContext,
         change: &dyn Fn(&mut ConnMacApp, &mut gpui_kit::Context<'_, ConnMacApp>)| {
            cx.update(|cx| app.update(cx, |app, cx| change(app, cx)));
            render_frames(cx, window);
        };
    let open = |cx: &mut TestAppContext, thread: &str, addon: &str| {
        update(cx, &|app, cx| {
            app.select_thread(thread, cx);
            app.add_right_panel_tab(RightPanelTab::Addon(addon.to_owned()), cx);
        });
        let page = cx.read(|cx| page_of(app.read(cx), thread, addon, cx));
        assert_eq!(themes(cx, &page).0, 0, "{addon}: nothing before it loads");
        cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
        page
    };
    let set_theme = |cx: &mut TestAppContext, id: &str| {
        update(cx, &|app, cx| assert!(app.set_theme(id, cx), "{id}"));
    };
    let reduce = |cx: &mut TestAppContext, on: bool| {
        update(cx, &|app, cx| app.set_reduce_transparency_for_test(on, cx));
    };
    let got = |pushes: usize, color: &str| (pushes, color.to_owned());

    update(cx, &|app, cx| {
        app.learn_primary_environment_for_test("env-a", cx);
        app.apply_orbit_profile_fetch_for_test(
            hosted_panels_fetch(&[API_CLIENT_ADDON_ID, MISSION_CONTROL_ADDON_ID]),
            cx,
        );
    });
    set_theme(cx, "dark-ocean");
    let api = open(cx, "thread-selected", API_CLIENT_ADDON_ID);
    assert_eq!(themes(cx, &api), got(1, "#1a1e21"), "on load");

    // Each change of the colours reaches the open page once.
    reduce(cx, true);
    assert_eq!(themes(cx, &api), got(1, "#161a1e"), "transparency reduced");
    reduce(cx, true);
    assert_eq!(themes(cx, &api), got(0, "#161a1e"), "no change");
    reduce(cx, false);
    assert_eq!(themes(cx, &api), got(1, "#1a1e21"), "translucent again");
    set_theme(cx, "grove");
    assert_eq!(themes(cx, &api), got(1, "#eaf2ed"), "another theme");

    // A new layout is no new theme.
    for maximized in [true, false] {
        update(cx, &|app, cx| app.toggle_right_panel_maximized(cx));
        let state = cx.read(|cx| app.read(cx).right_panel_state_for_test().0);
        assert_eq!(state, maximized);
        assert_eq!(themes(cx, &api), got(0, "#eaf2ed"), "{maximized}");
    }
    update(cx, &|app, cx| app.toggle_sidebar(cx));
    update(cx, &|app, cx| app.set_right_panel_width_for_test(433.3, cx));
    for width in [1000.0, TEST_WINDOW_WIDTH] {
        cx.simulate_window_resize(window, size(px(width), px(TEST_WINDOW_HEIGHT)));
        render_frames(cx, window);
    }
    assert_eq!(themes(cx, &api), got(0, "#eaf2ed"), "layout");

    // A page parked with its thread gets what changed meanwhile when it is back, and a page
    // opened after the change starts with it.
    update(cx, &|app, cx| app.select_thread("thread-other", cx));
    themes(cx, &api);
    set_theme(cx, "dark-ocean");
    reduce(cx, true);
    let late = open(cx, "thread-other", MISSION_CONTROL_ADDON_ID);
    assert_eq!(themes(cx, &late), got(1, "#161a1e"), "opened late");
    update(cx, &|app, cx| app.select_thread("thread-selected", cx));
    assert_eq!(themes(cx, &api), got(1, "#161a1e"), "back from parking");
}

/// The window's native cards over the design lab's grey, in place of the window's material.
#[cfg(target_os = "macos")]
struct OverGrey(Entity<ConnMacApp>);

#[cfg(target_os = "macos")]
impl gpui_kit::Render for OverGrey {
    fn render(
        &mut self,
        _: &mut gpui_kit::Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::{ParentElement as _, Styled as _};
        gpui_kit::div()
            .size_full()
            .bg(gpui_kit::rgb(0x29_29_29))
            .child(self.0.clone())
    }
}

/// The pixels of a native card and the `--background` of the web panel in the same window are one
/// colour, in every bundled theme, with Reduce Transparency off and on.
#[cfg(target_os = "macos")]
#[test]
fn a_web_panel_has_the_colour_of_the_native_card_beside_it() {
    use super::shell_cards::{cards, unscaled};
    use gpui_kit::test::TestWindowExt as _;

    let temp = tempfile::tempdir().expect("temp dir");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    let mut ctx = super::headless_shot_context();
    let tokens = crate::panels::shots::tokens_for("dark-ocean");
    let (window, root) = crate::panels::shots::open(
        &mut ctx,
        &tokens.clone(),
        (1100.0, 420.0),
        move |window, cx| {
            OverGrey(cx.new(|cx| ConnMacApp::new("dark-ocean".into(), tokens, None, window, cx)))
        },
    );
    let app = ctx.update(|cx| root.read(cx).0.clone());
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(super::two_project_shell(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.apply_orbit_profile_fetch_for_test(hosted_panels_fetch(&[API_CLIENT_ADDON_ID]), cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()), cx);
        });
    });
    ctx.run_until_parked();
    ctx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("the window is open");

    let themes = conn_theme::builtin_themes();
    assert_eq!(themes.len(), 14);
    for theme in &themes {
        for reduced in [false, true] {
            let at = format!("{}, Reduce Transparency {reduced}", theme.id);
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.set_reduce_transparency_for_test(reduced, cx);
                    assert!(app.set_theme(&theme.id, cx), "{at}");
                });
            });
            ctx.run_until_parked();
            let (place, scale, css) = ctx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    window.render_frame(cx);
                    let app = app.read(cx);
                    let cards = cards(window, app.tokens_for_test());
                    assert_eq!(cards.len(), 3, "{at}");
                    // The thread list's empty end.
                    let list = cards[0].0;
                    let place = gpui_kit::point(list.center().x, list.bottom() - px(24.0));
                    let scale = window.scale_factor();
                    let under = window
                        .painted_quads()
                        .iter()
                        .filter(|quad| unscaled(quad, scale).contains(&place))
                        .count();
                    // Nothing lies on the card: the window's own fill is under the grey.
                    assert_eq!(under, 4, "{at}: window, grey, outer shell and card");
                    let page = page_of(app, "thread-selected", API_CLIENT_ADDON_ID, cx);
                    (
                        place,
                        scale,
                        background(&page.read(cx).theme_payload_for_test()),
                    )
                })
                .expect("the window is open");
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            let device = |v: gpui_kit::Pixels| (f32::from(v) * scale).round() as u32;
            let pixel = image.get_pixel(device(place.x), device(place.y)).0;
            let hex = css.strip_prefix('#').expect("an opaque colour");
            let sent = u32::from_str_radix(hex, 16).expect("#rrggbb").to_be_bytes();
            assert!(
                (0..3).all(|c| pixel[c].abs_diff(sent[c + 1]) <= 1),
                "{at}: the card is {pixel:?}, --background {css}"
            );
        }
    }
}
