//! Menus the window opens over the Orbit toolbar's pinned sheet: what they paint, and who takes
//! the pointer and Escape.

use std::sync::{Arc, Mutex};

use conn_panel_web_toolbar::PanelId;
use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, Bounds, MouseButton, Pixels, Point, RenderImage, SharedString, TestAppContext,
    Window, point, px,
};
use image::RgbaImage;

use crate::app::ConnMacApp;
use crate::panels::header::panel_tab_label;
use crate::panels::{set_test_declarative_browser_enabled, shots};

const PAGE: &str = "https://bridged.test/";
const ADD_MENU: &str = "right-panel-add-menu";
const PAGE_MENU: &str = "browser-context-menu";
const SHEET: &str = "laravel-toolbar-sheet";
const VAULT: &str = "browser-vault-popover";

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
    let mut over_page = Vec::new();
    for menu in [ADD_MENU, PAGE_MENU] {
        let at = open!(menu);
        let scale = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.scale_factor());
        let shot = ctx.capture_screenshot(window).expect("a screenshot");
        over_page.push((menu, at, inside(&shot, at, scale)));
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

    for (menu, before, pixels) in &over_page {
        let (menu, before) = (*menu, *before);
        let at = open!(menu);
        assert_eq!(at, before, "{case}: {menu}");
        assert!(
            at.bottom() > sheet.top() + px(100.0),
            "{case}: {menu} is over the sheet"
        );
        let scale = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.scale_factor());
        let shot = ctx.capture_screenshot(window).expect("a screenshot");
        assert!(
            inside(&shot, at, scale) == *pixels,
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

    // The add menu opened over the Vault logins, which stay open under it.
    let (_, _, add_pixels) = &over_page[0];
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.click("browser-vault-logins-btn", cx));
    let vault = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.find(VAULT).bounds());
    let at = open!(ADD_MENU);
    assert!(
        at.intersects(&vault) || width > 360.0,
        "{case}: they overlap"
    );
    let scale = draw!(|w: &mut Window, _: &mut gpui_kit::App| w.scale_factor());
    let shot = ctx.capture_screenshot(window).expect("a screenshot");
    assert!(
        inside(&shot, at, scale) == *add_pixels,
        "{case}: every choice of the add menu paints over the Vault logins"
    );
    escape!();
    draw!(|w: &mut Window, cx: &mut gpui_kit::App| w.click("browser-vault-logins-btn", cx));
    assert_eq!(
        draw!(|w: &mut Window, _: &mut gpui_kit::App| bounds(w, VAULT)),
        None
    );
    sheet_stays!("after the Vault logins");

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

/// A left press on the sheet beside any other menu of the window closes that menu and nothing
/// more: it starts no resize, saves no height and presses no button. With the menu gone the sheet
/// takes the same press. The Thread Actions menu reaches over a maximized Browser's sheet, and its
/// submenu stays its own.
#[gpui_kit::test]
fn a_press_on_the_sheet_only_closes_the_windows_other_menus(cx: &mut TestAppContext) {
    let _mode = set_test_declarative_browser_enabled(Some(true));
    let (window, app) = super::mount_two_thread_app(cx);
    let (_, page) = super::open_thread_browser(cx, window, &app, "thread-selected");
    let page = page.upgrade().expect("the page is alive");
    let bar = cx.read(|cx| page.read(cx).laravel_toolbar());
    let dir = tempfile::tempdir().expect("a directory");
    let saved = dir.path().join("height.json");
    cx.update(|cx| {
        app.update(cx, |app, cx| app.toggle_right_panel_maximized(cx));
        page.update(cx, |page, cx| page.restore(PAGE, cx));
        bar.update(cx, |bar, cx| {
            bar.save_height_in_for_test(saved.clone());
            let data = serde_json::json!({ "request_id": "r1", "profiler": {} });
            bar.on_page_data(serde_json::from_value(data).ok(), PAGE, cx);
        });
        page.update(cx, |_, cx| cx.notify());
    });
    super::render_frames(cx, window);
    let act = |cx: &mut TestAppContext, act: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            act(w, cx);
            w.render_frame(cx);
        })
        .expect("the window is open");
        super::render_frames(cx, window);
    };
    act(cx, &mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
    cx.update(|cx| bar.update(cx, |bar, cx| bar.fill_page_for_test(cx)));
    act(cx, &mut |w, cx| {
        w.pointer_move(point(px(2.0), px(2.0)), None, cx)
    });
    // The sheet's place, and its button's: what it says changes once it acts.
    let look = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let load = w.find("laravel-toolbar-orbit-load");
            let says = load.label().map(ToOwned::to_owned);
            (w.find(SHEET).bounds(), load.bounds().center(), says)
        })
        .expect("the window is open")
    };
    let untouched = look(cx);
    let (sheet, load, says) = untouched.clone();
    assert_eq!(says.as_deref(), Some("Load Orbit controls"));
    let header = point(sheet.right() - px(60.0), sheet.top() + px(16.0));
    let labelled = |cx: &mut TestAppContext, label: &str| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.find_by_label(label).bounds()
        })
        .expect("the window is open")
    };
    let open = |cx: &mut TestAppContext, menu: &str| match menu {
        // Right-clicked near the sidebar's edge, so it reaches over the sheet.
        "thread" | "submenu" => {
            let row = labelled(cx, "Selected kitchen-sink thread").center();
            let at = point(sheet.left() - px(24.0), row.y);
            act(cx, &mut |w, cx| {
                w.pointer_move(at, None, cx);
                w.pointer_down(at, MouseButton::Right, cx);
                w.pointer_up(at, MouseButton::Right, cx);
            });
            act(cx, &mut |w, _| {
                assert!(
                    w.find("thread-menu-0").bounds().intersects(&sheet),
                    "{menu}"
                );
            });
            if menu == "submenu" {
                let copy = labelled(cx, "Copy").center();
                act(cx, &mut |w, cx| w.pointer_move(copy, None, cx));
                assert!(cx.read(|cx| app.read(cx).thread_menu_copy_open_for_test()));
            }
        }
        _ => cx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar_filter_menu(cx))),
    };
    let is_open = |cx: &mut TestAppContext, menu: &str| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            match menu {
                "filter" => w.try_find("sidebar-project-filter-menu").is_some(),
                _ => app.read(cx).thread_menu_open_for_test(),
            }
        })
        .expect("the window is open")
    };

    for menu in ["thread", "submenu", "filter"] {
        for at in [header, load] {
            open(cx, menu);
            assert!(is_open(cx, menu), "{menu}");
            act(cx, &mut |w, cx| {
                pull_down(w, at, cx);
                w.pointer_up(at + point(px(0.0), px(60.0)), MouseButton::Left, cx);
            });
            assert!(!is_open(cx, menu), "{menu}: the press closes it");
            assert_eq!(look(cx), untouched, "{menu}: the sheet did not act");
            // A click, which a button takes where a drag does not.
            open(cx, menu);
            act(cx, &mut |w, cx| press(w, at, cx));
            assert!(!is_open(cx, menu), "{menu}: the click closes it");
            assert_eq!(look(cx), untouched, "{menu}: the sheet did not act");
            let pinned = cx.read(|cx| bar.read(cx).pinned_for_test());
            assert_eq!(pinned, Some(PanelId::Orbit), "{menu}");
            assert!(!saved.exists(), "{menu}: no height is saved");
        }
    }

    // A choice in the submenu is not a press outside, also over the sheet.
    open(cx, "submenu");
    let path = labelled(cx, "Path").center();
    assert!(sheet.contains(&path), "the submenu is over the sheet");
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new())));
    act(cx, &mut |w, cx| press(w, path, cx));
    assert!(!is_open(cx, "submenu"));
    let copied = cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert!(
        copied.is_some_and(|path| path.starts_with('/')),
        "its choice ran"
    );
    assert_eq!(look(cx), untouched);

    // No menu is open: the header resizes the sheet and saves it, and the button acts.
    act(cx, &mut |w, cx| {
        pull_down(w, header, cx);
        w.pointer_up(header + point(px(0.0), px(60.0)), MouseButton::Left, cx);
    });
    let (lower, load, _) = look(cx);
    assert_eq!(lower.top(), sheet.top() + px(60.0));
    assert!(saved.exists(), "the chosen height is saved");
    act(cx, &mut |w, cx| press(w, load, cx));
    assert_ne!(look(cx).2, untouched.2, "the button acts");
}

/// A chat menu that hangs into a narrow panel's sheet follows the same rule.
#[gpui_kit::test]
fn a_press_on_the_sheet_only_closes_a_composer_menu(cx: &mut TestAppContext) {
    let _mode = set_test_declarative_browser_enabled(Some(true));
    let (window, app) = super::mount_two_thread_app(cx);
    let (_, page) = super::open_thread_browser(cx, window, &app, "thread-selected");
    let page = page.upgrade().expect("the page is alive");
    let bar = cx.read(|cx| page.read(cx).laravel_toolbar());
    let dir = tempfile::tempdir().expect("a directory");
    let saved = dir.path().join("height.json");
    cx.update(|cx| {
        page.update(cx, |page, cx| page.restore(PAGE, cx));
        bar.update(cx, |bar, cx| {
            bar.save_height_in_for_test(saved.clone());
            let data = serde_json::json!({ "request_id": "r1", "profiler": {} });
            bar.on_page_data(serde_json::from_value(data).ok(), PAGE, cx);
        });
        page.update(cx, |_, cx| cx.notify());
    });
    super::render_frames(cx, window);
    let mut step = |then: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            then(w, cx);
            w.render_frame(cx);
        })
        .expect("the window is open");
        super::render_frames(cx, window);
    };
    step(&mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
    step(&mut |w, cx| w.pointer_move(point(px(2.0), px(2.0)), None, cx));
    let mut sheet = Bounds::default();
    step(&mut |w, _| sheet = w.find(SHEET).bounds());
    let header = sheet.origin + point(px(60.0), px(16.0));
    let popup = "composer-permissions-popup";
    step(&mut |w, cx| w.click("composer-permissions-chip", cx));
    step(&mut |w, _| assert!(w.try_find(popup).is_some(), "the menu is open"));
    step(&mut |w, cx| {
        pull_down(w, header, cx);
        w.pointer_up(header + point(px(0.0), px(60.0)), MouseButton::Left, cx);
    });
    step(&mut |w, _| {
        assert!(w.try_find(popup).is_none(), "the press closes it");
        assert_eq!(w.find(SHEET).bounds(), sheet, "the sheet did not act");
    });
    assert!(!saved.exists(), "no height is saved");
    // Its own chip still closes it, and does not open it again.
    step(&mut |w, cx| w.click("composer-permissions-chip", cx));
    step(&mut |w, cx| w.click("composer-permissions-chip", cx));
    step(&mut |w, _| assert!(w.try_find(popup).is_none(), "closed by its chip"));
}

/// The add menu opened while the Vault logins are open takes the clicks on its rows, those over the
/// logins too, with the sheet pinned under both and without it. The logins take their own while no
/// menu lies on them.
#[gpui_kit::test]
fn the_add_menu_takes_its_clicks_over_open_vault_logins(cx: &mut TestAppContext) {
    for (declarative, pinned) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("declarative {declarative}, pinned {pinned}");
        let _mode = set_test_declarative_browser_enabled(Some(declarative));
        let (window, app) = super::mount_two_thread_app(cx);
        let (_, page) = super::open_thread_browser(cx, window, &app, "thread-selected");
        let page = page.upgrade().expect("the page is alive");
        let bar = cx.read(|cx| page.read(cx).laravel_toolbar());
        cx.update(|cx| {
            app.update(cx, |app, cx| app.set_right_panel_width_for_test(360.0, cx));
            page.update(cx, |page, cx| page.restore(PAGE, cx));
            bar.update(cx, |bar, cx| {
                let data = serde_json::json!({ "request_id": "r1", "profiler": {} });
                bar.on_page_data(serde_json::from_value(data).ok(), PAGE, cx);
            });
            page.update(cx, |_, cx| cx.notify());
        });
        super::render_frames(cx, window);
        let mut step = |then: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
            cx.update_window(window, |_, w, cx| {
                w.render_frame(cx);
                then(w, cx);
                w.render_frame(cx);
            })
            .expect("the window is open");
            super::render_frames(cx, window);
        };
        let away = point(px(2.0), px(2.0));
        if pinned {
            step(&mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
            step(&mut |_, cx| bar.update(cx, |bar, cx| bar.fill_page_for_test(cx)));
            step(&mut |w, cx| w.pointer_move(away, None, cx));
        }
        let mut sheet = None;
        step(&mut |w, _| sheet = w.try_find(SHEET).map(|sheet| sheet.bounds()));
        assert_eq!(sheet.is_some(), pinned, "{case}");

        // Alone, the logins take a press where they lie on the sheet's header.
        step(&mut |w, cx| w.click("browser-vault-logins-btn", cx));
        let mut vault = Bounds::default();
        step(&mut |w, _| vault = w.find(VAULT).bounds());
        step(&mut |w, cx| {
            let on_logins = point(vault.center().x, vault.top() + px(12.0));
            pull_down(w, on_logins, cx);
            w.pointer_up(on_logins, MouseButton::Left, cx);
        });
        step(&mut |w, _| {
            assert!(w.try_find(VAULT).is_some(), "{case}: they stay open");
            assert_eq!(w.try_find(SHEET).map(|s| s.bounds()), sheet, "{case}");
        });

        step(&mut |w, cx| w.click("right-panel-add-btn", cx));
        let mut covered = None;
        step(&mut |w, _| {
            covered = RightPanelTab::MENU_ORDER.into_iter().find_map(|tab| {
                let label = panel_tab_label(&tab, &[]).to_owned();
                let row = w.find(SharedString::from(format!("right-panel-add-{label}")));
                let at = row.bounds().center();
                (tab != RightPanelTab::Browser && vault.contains(&at)).then_some((tab, at))
            });
        });
        let (tab, at) = covered.expect("a choice over the logins");
        step(&mut |w, cx| press(w, at, cx));
        step(&mut |_, cx| {
            let active = app
                .read(cx)
                .right_panel_tabs()
                .active()
                .map(PanelSurface::kind);
            assert_eq!(active, Some(tab.clone()), "{case}: its panel opens");
        });
        // Back in the Browser tab the sheet is as it was.
        step(&mut |_, cx| {
            app.update(cx, |app, cx| {
                let id = app.right_panel_tabs().browser_ids().last().expect("a tab");
                app.select_right_panel_surface(PanelSurface::Browser(id), cx);
            });
        });
        step(&mut |w, _| {
            assert_eq!(w.try_find(SHEET).map(|s| s.bounds()), sheet, "{case}");
        });
        let kept = cx.read(|cx| bar.read(cx).pinned_for_test());
        assert_eq!(kept, pinned.then_some(PanelId::Orbit), "{case}");
    }
}

/// A page's `prompt()` shares the panel with the menus: the add menu opened over it takes the
/// clicks on its rows, and a press on the prompt beside an open menu closes the menu and leaves
/// the prompt, the sheet and the page as they are.
#[gpui_kit::test]
fn the_windows_menus_work_over_and_beside_a_page_prompt(cx: &mut TestAppContext) {
    let message = "Which name goes on the order? ".repeat(12);
    for declarative in [true, false] {
        let _mode = set_test_declarative_browser_enabled(Some(declarative));
        let (window, app) = super::mount_two_thread_app(cx);
        let (_, page) = super::open_thread_browser(cx, window, &app, "thread-selected");
        let page = page.upgrade().expect("the page is alive");
        let bar = cx.read(|cx| page.read(cx).laravel_toolbar());
        cx.update(|cx| {
            app.update(cx, |app, cx| app.set_right_panel_width_for_test(360.0, cx));
            page.update(cx, |page, cx| page.restore(PAGE, cx));
            bar.update(cx, |bar, cx| {
                let data = serde_json::json!({ "request_id": "r1", "profiler": {} });
                bar.on_page_data(serde_json::from_value(data).ok(), PAGE, cx);
            });
            page.update(cx, |_, cx| cx.notify());
        });
        // Low, so the prompt at the page's centre reaches the add menu.
        cx.simulate_window_resize(window, gpui_kit::size(px(1440.0), px(520.0)));
        super::render_frames(cx, window);
        let step = |cx: &mut TestAppContext,
                    then: &mut dyn FnMut(&mut Window, &mut gpui_kit::App)| {
            cx.update_window(window, |_, w, cx| {
                w.render_frame(cx);
                then(w, cx);
                w.render_frame(cx);
            })
            .expect("the window is open");
            super::render_frames(cx, window);
        };
        step(cx, &mut |w, cx| w.click("laravel-toolbar-item-orbit", cx));
        step(cx, &mut |_, cx| {
            bar.update(cx, |bar, cx| bar.fill_page_for_test(cx));
        });
        step(cx, &mut |w, cx| {
            page.update(cx, |page, cx| page.open_prompt_for_test(&message, w, cx));
        });
        let mut places = None;
        step(cx, &mut |w, _| {
            places = Some((w.find(SHEET).bounds(), w.find("browser.prompt").bounds()));
        });
        let (sheet, prompt) = places.expect("both are shown");
        let as_before = |cx: &mut TestAppContext, when: &str| {
            step(cx, &mut |w, cx| {
                assert_eq!(w.find(SHEET).bounds(), sheet, "{declarative}: {when}");
                assert_eq!(w.find("browser.prompt").bounds(), prompt, "{when}");
                assert_eq!(page.read(cx).prompt_text_for_test(cx).as_deref(), Some(""));
                let sent = page.read(cx).sent_pointer_for_test();
                assert!(sent.iter().all(|(kind, ..)| *kind != "down"), "{when}");
            });
        };

        // Beside each menu, on the prompt's padding.
        let padding = prompt.origin + point(px(6.0), prompt.size.height - px(6.0));
        step(cx, &mut |w, cx| w.click("right-panel-add-btn", cx));
        step(cx, &mut |w, cx| {
            let menu = w.find(ADD_MENU).bounds();
            assert!(menu.intersects(&prompt) && !menu.contains(&padding));
            press(w, padding, cx);
        });
        step(cx, &mut |w, _| {
            assert!(w.try_find(ADD_MENU).is_none(), "the press closes +")
        });
        as_before(cx, "beside +");
        step(cx, &mut |_, cx| {
            app.update(cx, |app, cx| {
                app.open_thread_menu("thread-selected".to_owned(), point(px(40.0), px(200.0)), cx);
            });
        });
        assert!(cx.read(|cx| app.read(cx).thread_menu_open_for_test()));
        step(cx, &mut |w, cx| press(w, padding, cx));
        assert!(
            !cx.read(|cx| app.read(cx).thread_menu_open_for_test()),
            "{declarative}: the press closes Thread Actions"
        );
        as_before(cx, "beside Thread Actions");

        // A row of + over the prompt.
        step(cx, &mut |w, cx| w.click("right-panel-add-btn", cx));
        let mut over = None;
        step(cx, &mut |w, _| {
            over = RightPanelTab::MENU_ORDER.into_iter().find_map(|tab| {
                let label = panel_tab_label(&tab, &[]).to_owned();
                let row = w.find(SharedString::from(format!("right-panel-add-{label}")));
                let at = row.bounds().center();
                (tab != RightPanelTab::Browser && prompt.contains(&at)).then_some((tab, at))
            });
        });
        let (tab, at) = over.expect("a choice over the prompt");
        step(cx, &mut |w, cx| press(w, at, cx));
        let active = cx.read(|cx| {
            let tabs = app.read(cx).right_panel_tabs();
            tabs.active().map(PanelSurface::kind)
        });
        assert_eq!(active, Some(tab), "{declarative}: its panel opens");
    }
}
