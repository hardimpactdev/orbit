//! A web panel's page has the colour of the native card beside it, and hears of a new one once.

use conn_state::RightPanelTab;
use gpui_kit::TestAppContext;
use serde_json::{Value, json};

use crate::panels::addons::{API_CLIENT_ADDON_ID, MCP_ADDON_ID, set_test_panels_dir};
use crate::panels::web_panel::TestPanelPages;

use super::{hosted_panels_fetch, mount_two_thread_app, render_frames};

fn page_of(theme: &Value) -> &str {
    theme["vars"]["--background"].as_str().expect("a colour")
}

/// The pixels of a native card, drawn over the lab's grey in place of the window's material, are
/// the colour sent to a web panel: in every theme, with and without transparency.
#[cfg(target_os = "macos")]
#[test]
fn web_panel_background_is_the_pixel_of_a_native_card_in_every_theme() {
    use crate::app::ConnMacApp;
    use crate::panels::{shots, web_panel::theme_payload};
    use gpui_kit::{Styled as _, px, rgb, test::TestWindowExt as _};

    let mut ctx = super::headless_shot_context();
    ctx.update(|cx| {
        cx.observe_new::<gpui_kit::base::Root>(|root, _, _| {
            root.style().background = Some(rgb(0x29_29_29).into());
        })
        .detach();
    });
    let tokens = shots::tokens_for("dark-ocean");
    let (window, app) = shots::open(&mut ctx, &tokens.clone(), (1100.0, 420.0), move |w, cx| {
        ConnMacApp::new("dark-ocean".into(), tokens, None, w, cx)
    });
    for reduced in [false, true] {
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_reduce_transparency_for_test(reduced, cx)
            });
        });
        for theme in conn_theme::builtin_themes() {
            let tokens = conn_theme::Tokens::derive(&theme);
            ctx.update(|cx| app.update(cx, |app, cx| app.set_tokens(tokens, cx)));
            ctx.run_until_parked();
            let (at, sent) = ctx
                .update_window(window, |_, w, cx| {
                    w.render_frame(cx);
                    let tokens = app.read(cx).tokens_for_test().clone();
                    let (list, _) = super::shell_cards::cards(w, &tokens).remove(0);
                    // Between the card's side and its rows there is only the card.
                    let at = gpui_kit::point(list.left() + px(2.0), list.center().y);
                    (at.scale(w.scale_factor()), theme_payload(&tokens))
                })
                .expect("a frame");
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            let shown = image
                .get_pixel(at.x.as_f32() as u32, at.y.as_f32() as u32)
                .0;
            let page = conn_theme::parse_color(page_of(&sent)).expect("a colour");
            let page = conn_ui::color::to_rgb8(page);
            println!(
                "{} reduced={reduced} card {shown:?} sent {page:?}",
                theme.id
            );
            for (shown, sent) in shown.into_iter().zip([page.0, page.1, page.2]) {
                assert!(
                    shown.abs_diff(sent) <= 1,
                    "{} reduced={reduced}: card {shown:?}, sent {page:?}",
                    theme.id
                );
            }
        }
    }
}

/// An open panel gets a new theme and a change of transparency once each, and nothing when only
/// the window's layout changes. A panel that waits behind another thread, and one that opens
/// later, get the colours of that moment.
#[cfg(all(feature = "panel-api", feature = "panel-mcp"))]
#[gpui_kit::test]
fn web_panels_get_a_new_card_colour_once_and_late_ones_get_the_current(cx: &mut TestAppContext) {
    use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};

    struct IdlePage;
    impl Cdp for IdlePage {
        fn send(&self, _: &str, _: Value) -> CdpFuture {
            Box::pin(async { Ok(json!({"result":{"value":true}})) })
        }
        fn on_event(&self, _: EventListener) -> Subscription {
            Subscription::new(|| {})
        }
    }

    cx.executor().allow_parking();
    let temp = tempfile::tempdir().expect("a directory");
    let _user = set_test_panels_dir(temp.path().join("user-panels"));
    let (window, app) = mount_two_thread_app(cx);
    let open = |id: &str, cx: &mut TestAppContext| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_right_panel_tab(RightPanelTab::Addon(id.into()), cx);
            });
        });
        render_frames(cx, window);
        cx.read(|cx| {
            let panel = app.read(cx).right_panel_for_test().read(cx);
            panel.addon_host_for_test(id).expect("the open tab's page")
        })
    };
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| std::sync::Arc::new(IdlePage),
            loaded: true,
        });
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(
                hosted_panels_fetch(&[API_CLIENT_ADDON_ID, MCP_ADDON_ID]),
                cx,
            );
            app.select_thread("thread-selected", cx);
            app.set_theme("dark-ocean", cx);
        });
    });
    let page = open(API_CLIENT_ADDON_ID, cx);
    let themes_since = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.read(|cx| {
            let page = page.read(cx);
            let sent = page.take_deliveries_for_test();
            let themes = sent.iter().filter(|what| **what == "theme").count();
            (themes, page_of(&page.theme_for_test()).to_owned())
        })
    };
    assert_eq!(themes_since(cx).1, "#1a1e21");

    cx.update(|cx| app.update(cx, |app, cx| app.set_theme("conn-light", cx)));
    assert_eq!(themes_since(cx), (1, "#fbfbfb".to_owned()));
    cx.update(|cx| app.update(cx, |app, cx| app.set_theme("dark-ocean", cx)));
    assert_eq!(themes_since(cx), (1, "#1a1e21".to_owned()));
    let reduce = |reduced: bool, cx: &mut TestAppContext| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_reduce_transparency_for_test(reduced, cx)
            });
        });
    };
    reduce(true, cx);
    assert_eq!(themes_since(cx), (1, "#161a1e".to_owned()));
    reduce(false, cx);
    assert_eq!(themes_since(cx), (1, "#1a1e21".to_owned()));

    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel_maximized(cx)));
    render_frames(cx, window);
    assert_eq!(themes_since(cx), (0, "#1a1e21".to_owned()), "maximized");
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel_maximized(cx)));

    // Behind another thread while the transparency goes.
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    reduce(true, cx);
    let late = open(MCP_ADDON_ID, cx);
    cx.read(|cx| assert_eq!(page_of(&late.read(cx).theme_for_test()), "#161a1e"));
    themes_since(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    assert_eq!(themes_since(cx), (1, "#161a1e".to_owned()), "shown again");
}
