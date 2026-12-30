//! Menus the window opens over the Orbit toolbar's pinned sheet: what they paint, and who takes
//! the pointer and Escape.

use std::sync::{Arc, Mutex};

use conn_panel_web_toolbar::PanelId;
use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{Bounds, MouseButton, Pixels, Point, RenderImage, SharedString, Window, point, px};
use image::RgbaImage;

use crate::app::ConnMacApp;
use crate::panels::header::panel_tab_label;
use crate::panels::{set_test_declarative_browser_enabled, shots};

const PAGE: &str = "https://bridged.test/";
const ADD_MENU: &str = "right-panel-add-menu";
const PAGE_MENU: &str = "browser-context-menu";
const SHEET: &str = "laravel-toolbar-sheet";

fn press(window: &mut Window, at: Point<Pixels>, cx: &mut gpui_kit::App) {
    window.pointer_move(at, None, cx);
    window.pointer_down(at, MouseButton::Left, cx);
    window.pointer_up(at, MouseButton::Left, cx);
}

/// Pulls down what is at `from`, and holds on. The sheet's header makes the sheet lower this way.
fn pull_down(window: &mut Window, from: Point<Pixels>, cx: &mut gpui_kit::App) {
    window.pointer_move(from, None, cx);
    window.pointer_down(from, MouseButton::Left, cx);
    window.render_frame(cx);
    window.pointer_move(from + point(px(0.0), px(60.0)), Some(MouseButton::Left), cx);
    window.render_frame(cx);
}

/// The menu's own surface in `image`, inside its rounded corners.
fn inside(image: &RgbaImage, menu: Bounds<Pixels>, scale: f32) -> RgbaImage {
    let edge = |at: Pixels| (f32::from(at) * scale).round() as u32;
    let inset = px(12.0);
    let (x, y) = (edge(menu.left() + inset), edge(menu.top() + inset));
    let (right, bottom) = (edge(menu.right() - inset), edge(menu.bottom() - inset));
    image::imageops::crop_imm(image, x, y, right - x, bottom - y).to_image()
}

/// The add menu and the Browser tab's page menu lie above the pinned sheet at its full height, take
/// their own clicks and Escape, and a press on the sheet beside them only closes them.
#[test]
fn window_menus_lie_above_a_pinned_orbit_sheet() {
    for declarative in [true, false] {
        let _mode = set_test_declarative_browser_enabled(Some(declarative));
        for (theme, width) in [
            ("dark-ocean", 360.0),
            ("conn-light", 360.0),
            ("dark-ocean", 900.0),
            ("conn-light", 900.0),
        ] {
            check(
                theme,
                width,
                &format!("declarative {declarative}, {theme}, {width}"),
            );
        }
    }
}

fn check(theme: &'static str, width: f32, case: &str) {
    let mut ctx = shots::context();
    let tokens = shots::tokens_for(theme);
    let (window, app) = shots::open(&mut ctx, &tokens.clone(), (1500.0, 900.0), move |w, cx| {
        crate::app::register_keybindings(cx);
        ConnMacApp::new(theme.into(), tokens, None, w, cx)
    });
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(super::two_project_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(RightPanelTab::Browser, cx);
            app.set_right_panel_width_for_test(width, cx);
        });
    });
    macro_rules! draw {
        ($then:expr) => {{
            for _ in 0..3 {
                ctx.update_window(window, |_, w, cx| w.render_frame(cx))
                    .expect("the window is open");
                ctx.run_until_parked();
            }
            ctx.update_window(window, |_, w, cx| $then(w, cx))
                .expect("the window is open")
        }};
    }
    draw!(|_: &mut Window, _: &mut gpui_kit::App| ());
    let (page, tab) = ctx.update(|cx| {
        let app = app.read(cx);
        let id = app.right_panel_tabs().browser_ids().last().expect("a tab");
        let page = app
            .browser_weak_for_test(id, cx)
            .and_then(|page| page.upgrade())
            .expect("Browser");
        (page, PanelSurface::Browser(id))
    });
    let bar = ctx.update(|cx| page.read(cx).laravel_toolbar());
    ctx.update(|cx| {
        page.update(cx, |page, cx| {
            page.restore(PAGE, cx);
            let frame = RgbaImage::from_pixel(8, 8, image::Rgba([255, 0, 255, 255]));
            page.set_frame_for_test(
                Arc::new(RenderImage::new(vec![image::Frame::new(frame)])),
                cx,
            );
            cx.notify();
        });
        bar.update(cx, |bar, cx| {
            let data = serde_json::json!({ "request_id": "r1", "profiler": {} });
            bar.on_page_data(serde_json::from_value(data).ok(), PAGE, cx);
        });
    });

    let chosen = Arc::new(Mutex::new(None));
    let request = || {
        let sink = chosen.clone();
        let item = |id: i32| conn_web::MenuEntry::Item {
            command_id: id,
            label: format!("Choice {id}"),
            enabled: true,
            checked: None,
            depth: 0,
        };
        conn_web::ContextMenuRequest {
            x: 40,
            y: 40,
            entries: (0..8).map(item).collect(),
            reply: conn_web::ContextMenuReply::new(move |answer| {
                *sink.lock().expect("the answer") = Some(answer);
            }),
        }
    };
    let bounds = |w: &Window, id: &'static str| w.try_find(id).map(|found| found.bounds());
    // Opens a menu as the user does, or as Chromium asks after a right click.
    macro_rules! open {
        ($menu:expr) => {{
            if $menu == ADD_MENU {
                draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.click("right-panel-add-btn", cx));
            } else {
                draw!(|w: &mut Window, cx: &mut gpui_kit::App| {
                    page.update(cx, |page, cx| {
                        page.focus_for_test(w, cx);
                        page.open_context_menu_for_test(request(), cx);
                    });
                });
            }
            // Off the rows: a hovered one is lit.
            draw!(|w: &mut Window, cx: &mut gpui_kit::App| {
                w.pointer_move(point(px(2.0), px(2.0)), None, cx);
            });
            draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, $menu))
                .unwrap_or_else(|| panic!("{case}: {} is open", $menu))
        }};
    }
    macro_rules! escape {
        () => {
            draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.key_down("escape", false, cx))
        };
    }

    // Each menu over the bare page.
    let mut bare = Vec::new();
    for menu in [ADD_MENU, PAGE_MENU] {
        let at = open!(menu);
        let scale = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.scale_factor());
        let shot = ctx.capture_screenshot(window).expect("a screenshot");
        bare.push((menu, at, inside(&shot, at, scale)));
        escape!();
        assert_eq!(
            draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, menu)),
            None
        );
    }

    draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.click("laravel-toolbar-item-orbit", cx));
    ctx.update(|cx| bar.update(cx, |bar, cx| bar.fill_page_for_test(cx)));
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| {
        w.pointer_move(point(px(2.0), px(2.0)), None, cx);
    });
    let (sheet, view) = draw!(|w: &mut Window, _: &mut gpui_kit::App| (
        w.find(SHEET).bounds(),
        w.find("browser-page-viewport").bounds(),
    ));
    let header = sheet.origin + point(px(20.0), px(16.0));
    assert_eq!(sheet.top(), view.top() + px(4.0), "{case}: its full height");
    macro_rules! sheet_stays {
        ($when:expr) => {
            let now = draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, SHEET));
            assert_eq!(now, Some(sheet), "{case}: {}", $when);
            let pinned = ctx.update(|cx| bar.read(cx).pinned_for_test());
            assert_eq!(pinned, Some(PanelId::Orbit), "{case}: {}", $when);
        };
    }

    for (menu, before, pixels) in bare {
        let at = open!(menu);
        assert_eq!(at, before, "{case}: {menu}");
        assert!(
            at.bottom() > sheet.top() + px(100.0),
            "{case}: {menu} is over the sheet"
        );
        let scale = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.scale_factor());
        let shot = ctx.capture_screenshot(window).expect("a screenshot");
        assert!(
            inside(&shot, at, scale) == pixels,
            "{case}: every choice of {menu} paints as over the bare page"
        );
        sheet_stays!("under an open menu");

        escape!();
        assert_eq!(
            draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, menu)),
            None
        );
        sheet_stays!("after Escape");

        // On the sheet's header, beside the menu.
        open!(menu);
        assert!(!at.contains(&header), "{case}: {menu}");
        draw!(|w: &mut Window, cx: &mut gpui_kit::App| {
            pull_down(w, header, cx);
            w.pointer_up(header, MouseButton::Left, cx);
        });
        assert_eq!(
            draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, menu)),
            None,
            "{case}: a press beside {menu} closes it"
        );
        sheet_stays!("after a press beside a menu");
    }

    // The lowest choice of each takes its click through the sheet.
    open!(PAGE_MENU);
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.click("browser-context-menu-7", cx));
    assert_eq!(
        *chosen.lock().expect("the answer"),
        Some(conn_web::MenuAnswer::Choose(7)),
        "{case}"
    );
    sheet_stays!("after a choice");
    open!(ADD_MENU);
    let rows = draw!(|w: &mut Window, _: &mut gpui_kit::App| {
        RightPanelTab::MENU_ORDER.map(|tab| {
            let label = panel_tab_label(&tab, &[]).to_owned();
            let row = SharedString::from(format!("right-panel-add-{label}"));
            (tab, w.find(row).bounds())
        })
    });
    let (lowest, at) = rows
        .into_iter()
        .max_by(|(_, a), (_, b)| f32::from(a.top()).total_cmp(&f32::from(b.top())))
        .expect("the choices");
    assert_eq!(lowest, RightPanelTab::Device, "{case}");
    assert!(
        sheet.contains(&at.center()),
        "{case}: {lowest:?} is over the sheet"
    );
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| press(w, at.center(), cx));
    ctx.run_until_parked();
    ctx.update(|cx| {
        let tabs = app.read(cx).right_panel_tabs();
        assert_eq!(
            tabs.active().map(PanelSurface::kind),
            Some(lowest),
            "{case}"
        );
    });
    // The Browser tab still has its sheet, which takes the same press once no menu is open.
    ctx.update(|cx| app.update(cx, |app, cx| app.select_right_panel_surface(tab, cx)));
    sheet_stays!("back in its tab");
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| pull_down(w, header, cx));
    let lower = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.find(SHEET).bounds());
    assert_eq!(lower.top(), sheet.top() + px(60.0), "{case}: its header");
}
