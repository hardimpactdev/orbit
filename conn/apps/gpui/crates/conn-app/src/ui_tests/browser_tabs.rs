//! Right panel and browser tab tests: the launcher, tab lifetimes and parked browsers.

use conn_client::ClientEvent;
use conn_contract::from_json;
use conn_state::ThreadShell;
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Focusable as _, TestAppContext};
use serde_json::json;

use super::{mount_app, mount_two_thread_app, open_thread_browser, press, render_frames};

/// Closing a browser tab releases its browser (and with it the last frame and the Chromium
/// view): no handle keeps the closed panel alive.
#[gpui_kit::test]
fn closing_a_browser_tab_releases_its_browser(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let frames = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
    };
    for _ in 0..2 {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
            });
        });
        frames(cx);
    }
    let first = cx.update(|cx| app.read(cx).right_panel_tabs().tabs()[0].clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(first.clone(), cx)
        })
    });
    frames(cx);
    let conn_state::PanelSurface::Browser(id) = first else {
        panic!("the add menu opens browser tabs");
    };
    let Some(weak) = cx.update(|cx| app.read(cx).browser_weak_for_test(id, cx)) else {
        panic!("the shown tab has a browser");
    };
    cx.update(|cx| app.update(cx, |app, cx| app.close_right_panel_tab(&first, cx)));
    frames(cx);
    assert!(
        weak.upgrade().is_none(),
        "the closed tab's browser is released"
    );
}

/// A link opened in background tab B keeps its address when its opener A closes before B was
/// ever shown: B loads the link, not a blank page.
#[gpui_kit::test]
fn closing_the_opener_keeps_a_background_tabs_link(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let frames = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        });
    });
    frames(cx);
    let opener = cx.update(|cx| app.read(cx).right_panel_tabs().tabs()[0].clone());
    const LINK: &str = "http://localhost:3000/docs";
    cx.update(|cx| app.update(cx, |app, cx| app.open_browser_tab(LINK.into(), true, cx)));
    frames(cx);
    let background = cx.update(|cx| app.read(cx).right_panel_tabs().tabs()[1].clone());
    assert_eq!(
        cx.update(|cx| app.read(cx).right_panel_tabs().active().cloned()),
        Some(opener.clone()),
        "a background tab leaves the opener showing"
    );
    cx.update(|cx| app.update(cx, |app, cx| app.close_right_panel_tab(&opener, cx)));
    frames(cx);
    let conn_state::PanelSurface::Browser(id) = background else {
        panic!("the link opens a browser tab");
    };
    let target = cx.update(|cx| app.read(cx).browser_target_for_test(id, cx));
    assert_eq!(target.as_deref(), Some(LINK));
}

/// A link on a page of a thread that is not shown (its agent clicked it) opens its tab in that
/// thread's panel, where the agent can drive it. The shown thread's panel does not change.
#[gpui_kit::test]
fn a_parked_pages_link_opens_its_tab_in_the_pages_thread(cx: &mut TestAppContext) {
    use conn_state::PanelSurface;
    const LINK: &str = "https://docs.example/";
    let (window, app) = mount_two_thread_app(cx);
    let (opener, _) = open_thread_browser(cx, window, &app, "thread-selected");
    let (shown, _) = open_thread_browser(cx, window, &app, "thread-other");
    let shown_tabs =
        |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).right_panel_tabs().tabs().to_vec());
    let before = shown_tabs(cx);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_browser_tab_from(LINK.into(), false, Some(opener), cx)
        })
    });
    render_frames(cx, window);
    assert_eq!(shown_tabs(cx), before, "the shown thread keeps its tabs");
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Browser(shown))
        );
    });

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    let (tabs, active) = cx.update(|cx| {
        let app = app.read(cx);
        (
            app.right_panel_tabs().browser_ids().collect::<Vec<_>>(),
            app.right_panel_tabs().active().cloned(),
        )
    });
    assert_eq!(tabs.len(), 2, "the link's tab joined the opener's thread");
    let link_tab = tabs[1];
    assert_eq!(active, Some(PanelSurface::Browser(link_tab)));
    let target = cx.update(|cx| app.read(cx).browser_target_for_test(link_tab, cx));
    assert_eq!(target.as_deref(), Some(LINK));
}

/// Each thread has its own browser tabs (`rightPanelStore.byThreadKey`). A tab that does not
/// show keeps its browser, so its page (scroll, form values) is still there when it shows
/// again, after a thread switch or a sibling tab's close. A deleted thread's browsers go.
#[gpui_kit::test]
fn browser_tabs_keep_their_pages_per_thread(cx: &mut TestAppContext) {
    use conn_state::PanelSurface;
    const ONE: &str = "https://one.example/";
    const TWO: &str = "https://two.example/";
    let (window, app) = mount_two_thread_app(cx);
    let frames = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
    };
    let tabs =
        |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).right_panel_tabs().tabs().to_vec());
    let browser_id = |surface: &PanelSurface| match surface {
        PanelSurface::Browser(id) => *id,
        other => panic!("{other:?} is not a browser tab"),
    };

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    for url in [ONE, TWO] {
        cx.update(|cx| app.update(cx, |app, cx| app.open_browser_tab(url.into(), false, cx)));
        frames(cx);
    }
    let a_tabs = tabs(cx);
    let [one, two] = [browser_id(&a_tabs[0]), browser_id(&a_tabs[1])];
    let page_one = cx
        .update(|cx| app.read(cx).browser_weak_for_test(one, cx))
        .expect("the first tab was shown, so it has a browser");

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    frames(cx);
    assert!(tabs(cx).is_empty(), "another thread starts with no tabs");
    assert!(!cx.update(|cx| app.read(cx).layout().right_panel_open));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx)
        })
    });
    frames(cx);
    let b_tab = browser_id(&tabs(cx)[0]);
    assert!(
        ![one, two].contains(&b_tab),
        "browser ids differ across threads"
    );
    let page_b = cx
        .update(|cx| app.read(cx).browser_weak_for_test(b_tab, cx))
        .expect("the shown tab has a browser");

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    frames(cx);
    assert_eq!(tabs(cx), a_tabs, "thread A gets its tabs back");
    assert!(cx.update(|cx| app.read(cx).layout().right_panel_open));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(&PanelSurface::Browser(two), cx)
        })
    });
    frames(cx);
    assert_eq!(
        cx.update(|cx| app.read(cx).browser_weak_for_test(one, cx))
            .and_then(|weak| weak.upgrade())
            .map(|page| page.entity_id()),
        page_one.upgrade().map(|page| page.entity_id()),
        "the first page is the same browser after the switch and the close"
    );
    assert_eq!(
        cx.update(|cx| app.read(cx).browser_target_for_test(one, cx))
            .as_deref(),
        Some(ONE)
    );
    assert!(page_b.upgrade().is_some(), "a hidden thread keeps its page");

    // What a delete made here does once the server took it.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let owner = app.panel_owner_for_test("thread-other");
            app.release_thread_panel(&owner, cx)
        })
    });
    frames(cx);
    assert!(
        page_b.upgrade().is_none(),
        "a deleted thread's browser is released"
    );
}

/// `thread.removed` as the TypeScript server sends it for both a delete and an archive.
fn thread_removed(id: &str) -> ClientEvent {
    match from_json(json!({
        "kind": "thread.removed",
        "sequence": 10_000,
        "location": "active",
        "threadId": id,
    })) {
        Ok(item) => ClientEvent::Shell(item),
        Err(err) => panic!("thread.removed failed: {err}"),
    }
}

/// The server's word that `thread` moved to the archive.
fn thread_archived(thread: &ThreadShell) -> ClientEvent {
    thread_updated(thread, "archive")
}

/// `thread.updated` placing `thread` in `location` (`active` brings an archived thread back).
fn thread_updated(thread: &ThreadShell, location: &str) -> ClientEvent {
    let thread = match serde_json::to_value(thread) {
        Ok(value) => value,
        Err(err) => panic!("ThreadShell did not serialize: {err}"),
    };
    match from_json(json!({
        "kind": "thread.updated",
        "sequence": 10_001,
        "location": location,
        "thread": thread,
    })) {
        Ok(item) => ClientEvent::Shell(item),
        Err(err) => panic!("thread.updated failed: {err}"),
    }
}

/// Shell events close no browser tabs. `thread.removed` is what the TypeScript server sends for
/// an archive as well as a delete, and the thread can come back; an archive, a workspace filter
/// and a server switch only change what the shell lists. The browser cap bounds what is left.
#[gpui_kit::test]
fn shell_events_close_no_browser_tabs(cx: &mut TestAppContext) {
    const PAGE: &str = "https://docs.example/";
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab(PAGE.into(), false, cx);
        })
    });
    render_frames(cx, window);
    let tabs = cx.update(|cx| app.read(cx).right_panel_tabs().tabs().to_vec());
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("a browser tab is open");
    let removed = cx
        .update(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser");
    let (_, archived) = open_thread_browser(cx, window, &app, "thread-pinned");
    let (_, filtered) = open_thread_browser(cx, window, &app, "thread-other");
    let (_, shown) = open_thread_browser(cx, window, &app, "thread-waiting");
    let shell_thread = |cx: &mut TestAppContext, id: &str| {
        cx.update(|cx| app.read(cx).shell().find_thread(id).cloned())
            .expect("the thread is listed")
    };
    let (selected, pinned) = (
        shell_thread(cx, "thread-selected"),
        shell_thread(cx, "thread-pinned"),
    );

    // The TypeScript server archives with `thread.removed` (location active), then a restore
    // brings the thread back with `thread.updated`.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_event_for_test(thread_removed("thread-selected"), cx);
            app.apply_event_for_test(thread_updated(&selected, "active"), cx);
            app.apply_event_for_test(thread_archived(&pinned), cx);
            // The filter hides thread-other's project from the sidebar.
            app.select_workspace(Some("proj-parity".to_owned()), cx);
        })
    });
    render_frames(cx, window);
    assert!(removed.upgrade().is_some(), "thread.removed closes nothing");
    assert!(archived.upgrade().is_some(), "an archive closes nothing");
    assert!(
        filtered.upgrade().is_some(),
        "a workspace filter closes nothing"
    );
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    assert_eq!(
        cx.update(|cx| app.read(cx).right_panel_tabs().tabs().to_vec()),
        tabs,
        "the restored thread has its tabs"
    );
    assert_eq!(
        cx.update(|cx| app.read(cx).browser_target_for_test(id, cx))
            .as_deref(),
        Some(PAGE),
        "and its page"
    );

    // A server switch empties the shell and the selection.
    cx.update(|cx| app.update(cx, |app, cx| app.switch_server_state_for_test(cx)));
    render_frames(cx, window);
    for (page, what) in [
        (&removed, "restored"),
        (&archived, "archived"),
        (&filtered, "filtered"),
        (&shown, "shown"),
    ] {
        assert!(
            page.upgrade().is_some(),
            "a server switch closes nothing ({what})"
        );
    }
}

/// `Cmd+T` opens the `+` menu, but not while a dialog such as Settings is open: the shortcut
/// leaves the keyboard where it is (`LAUNCHER_SHORTCUT_BLOCKING_LAYERS`).
#[gpui_kit::test]
fn cmd_t_does_nothing_while_settings_is_open(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let _ = open_thread_browser(cx, window, &app, "thread-selected");
    let menu_open =
        |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).right_panel_add_menu_open_for_test());
    let focused = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| window.focused(cx))
            .ok()
            .flatten()
    };
    let _ = cx.update_window(window, |_, window, cx| {
        let shell = app.read(cx).focus_handle(cx);
        window.focus(&shell, cx);
        window.render_frame(cx);
    });
    let focused_outside = focused(cx);
    assert!(focused_outside.is_some());
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.open_settings(window, cx));
        window.render_frame(cx);
    });
    let focused_before = focused(cx);
    press(cx, window, "cmd-t");
    assert!(!menu_open(cx), "the + menu stays shut behind Settings");
    assert_eq!(focused(cx), focused_before, "Settings keeps the keyboard");

    // A choice made once is there after a filter and when Settings opens again.
    let switch = "conn-settings-auto-reload-when-idle";
    let checked = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.click(("conn-settings-nav", 0_usize), cx);
            window.find(switch).checked()
        })
        .expect("the window is open")
    };
    assert_eq!(checked(cx), Some(false));
    let _ = cx.update_window(window, |_, window, cx| {
        window.click(switch, cx);
        window.click("conn-settings-search", cx);
        window.input("zzzz", cx);
        window.render_frame(cx);
        assert!(window.try_find(switch).is_none(), "filtered out");
    });
    // The search has the keyboard now.
    let in_search = focused(cx);
    assert_ne!(in_search, focused_before);
    press(cx, window, "cmd-t");
    assert!(!menu_open(cx), "nor from the search");
    assert_eq!(focused(cx), in_search);
    assert_eq!(checked(cx), Some(true), "the choice outlives the filter");
    press(cx, window, "escape");
    let shown = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            window.try_find("conn-settings-modal").is_some()
        })
        .expect("the window is open")
    };
    assert!(!shown(cx), "Escape closes Settings");
    assert_eq!(focused(cx), focused_outside, "the keyboard is back");

    press(cx, window, "cmd-,");
    assert!(shown(cx), "Cmd+, opens Settings");
    assert_eq!(checked(cx), Some(true), "the choice is saved");
    let _ = cx.update_window(window, |_, window, cx| {
        window.click("conn-settings-search", cx);
        window.input("theme", cx);
    });
    press(cx, window, "cmd-,");
    assert!(!shown(cx), "and closes it, also from the search");
    assert_eq!(focused(cx), focused_outside, "the keyboard is back again");
    press(cx, window, "cmd-t");
    assert!(
        menu_open(cx),
        "with Settings closed, Cmd+T opens the + menu"
    );
}

/// The shown thread's Browser tabs, and its active tab.
fn open_browser_tabs(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnMacApp>,
) -> (
    Vec<conn_state::BrowserTabId>,
    Option<conn_state::PanelSurface>,
) {
    cx.read(|cx| {
        let tabs = app.read(cx).right_panel_tabs();
        (tabs.browser_ids().collect(), tabs.active().cloned())
    })
}

/// `Cmd+L` in a page selects that tab's address: what is typed next completes there, and the page
/// gets none of it. Where no Browser tab has the keyboard the key does nothing.
#[gpui_kit::test]
fn cmd_l_moves_from_the_page_to_its_address(cx: &mut TestAppContext) {
    const PAGE: &str = "https://focus.cmd-l.test/page";
    for declarative in [true, false] {
        let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
        let (window, app) = super::browser_history::mount_cloned_app(cx, "history-test/cmd-l");
        let (_, page) = open_thread_browser(cx, window, &app, "thread-selected");
        let page = page.upgrade().expect("the page is alive");
        cx.update(|cx| {
            page.update(cx, |page, cx| {
                page.navigate(PAGE, cx);
                page.load_for_test(PAGE, 200);
            });
        });
        render_frames(cx, window);
        let tabs = open_browser_tabs(cx, &app);
        let input = super::browser_history::address_input(cx, &app, &page.downgrade());
        for from_address in [false, true] {
            let case = format!("declarative {declarative}, address {from_address}");
            cx.update_window(window, |_, window, cx| {
                if !from_address {
                    page.update(cx, |page, cx| page.focus_for_test(window, cx));
                    window.render_frame(cx);
                    window.key_down("x", false, cx);
                    assert_eq!(page.read(cx).sent_keys_for_test(), ["x"], "{case}");
                    assert!(!input.focus_handle(cx).is_focused(window), "{case}");
                }
                // The next keys come with no frame drawn in between.
                window.key_down("cmd-l", false, cx);
                assert!(input.focus_handle(cx).is_focused(window), "{case}");
                window.input("focus.cmd", cx);
            })
            .expect("window");
            render_frames(cx, window);
            cx.update_window(window, |_, window, cx| {
                assert_eq!(
                    input.read(cx).value().as_ref(),
                    "focus.cmd-l.test/page",
                    "{case}: typed over the address, and completed"
                );
                assert!(window.try_find("browser-completions").is_some(), "{case}");
                assert_eq!(page.read(cx).sent_keys_for_test(), ["x"], "{case}");
            })
            .expect("window");
            assert_eq!(open_browser_tabs(cx, &app), tabs, "{case}: the same tabs");
        }

        // From elsewhere the keyboard stays where it is.
        cx.update_window(window, |_, window, cx| {
            window.blur(cx);
            window.render_frame(cx);
            window.key_down("cmd-l", false, cx);
            assert!(!input.focus_handle(cx).is_focused(window));
        })
        .expect("window");
    }
}

/// `Cmd+T` in a page or its address field adds one Browser tab on Recently used, with its address
/// field ready for typing. The tab it was pressed in keeps its page.
#[gpui_kit::test]
fn cmd_t_opens_focused_browser_from_page_and_address(cx: &mut TestAppContext) {
    use conn_state::PanelSurface;
    const PAGE: &str = "https://source.cmd-t.test/";
    for declarative in [true, false] {
        let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
        let (window, app) = super::browser_history::mount_cloned_app(cx, "history-test/cmd-t");
        let (source, page) = open_thread_browser(cx, window, &app, "thread-selected");
        let key = cx.update(|cx| {
            let page = page.upgrade().expect("the page is alive");
            page.update(cx, |page, cx| {
                page.navigate(PAGE, cx);
                page.load_for_test(PAGE, 200);
                page.history_context_for_test().expect("a project")
            })
        });
        render_frames(cx, window);
        let history = || crate::panels::BrowserPanelHandle::history_for_test(&key);
        let visits = history();

        for from_address in [false, true] {
            let case = format!("declarative {declarative}, address {from_address}");
            let (before, _) = open_browser_tabs(cx, &app);
            let input = super::browser_history::address_input(cx, &app, &page);
            cx.update_window(window, |_, window, cx| {
                if from_address {
                    input.update(cx, |input, cx| {
                        input.focus(window, cx);
                        input.select_all(window, cx);
                    });
                    window.input("source", cx);
                } else {
                    let page = page.upgrade().expect("the page is alive");
                    page.update(cx, |page, cx| page.focus_for_test(window, cx));
                }
                window.render_frame(cx);
            })
            .expect("window");
            render_frames(cx, window);
            cx.update_window(window, |_, window, cx| {
                let offered = window.try_find("browser-completions").is_some();
                assert_eq!(offered, from_address, "{case}");
                // The next keys come with no frame drawn in between.
                window.key_down("cmd-t", false, cx);
                window.input("new", cx);
                window.render_frame(cx);
            })
            .expect("window");
            render_frames(cx, window);

            let (tabs, active) = open_browser_tabs(cx, &app);
            assert_eq!(tabs.len(), before.len() + 1, "{case}: one tab");
            let fresh = *tabs.last().expect("the new tab");
            assert!(!before.contains(&fresh), "{case}");
            assert_eq!(active, Some(PanelSurface::Browser(fresh)), "{case}");
            assert!(
                !cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test()),
                "{case}: no add menu"
            );
            let fresh_page = cx
                .read(|cx| app.read(cx).browser_weak_for_test(fresh, cx))
                .expect("the new tab has a browser");
            let input = super::browser_history::address_input(cx, &app, &fresh_page);
            assert_eq!(cx.read(|cx| input.read(cx).value().to_string()), "new");
            cx.update_window(window, |_, window, cx| {
                assert!(input.focus_handle(cx).is_focused(window), "{case}");
                assert!(window.try_find("browser-completions").is_none(), "{case}");
                assert!(window.try_find("browser-recent-page").is_some(), "{case}");
            })
            .expect("window");
            let shown = |cx: &mut TestAppContext, tab| {
                cx.read(|cx| app.read(cx).browser_target_for_test(tab, cx))
            };
            assert_eq!(shown(cx, fresh).as_deref(), Some("about:blank"), "{case}");
            assert_eq!(history(), visits, "{case}: no visit");

            // Back in the tab it was pressed in.
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.select_right_panel_surface(PanelSurface::Browser(source), cx)
                })
            });
            render_frames(cx, window);
            assert_eq!(shown(cx, source).as_deref(), Some(PAGE), "{case}");
            assert_eq!(
                cx.read(|cx| app.read(cx).browser_weak_for_test(source, cx))
                    .and_then(|page| page.upgrade())
                    .map(|page| page.entity_id()),
                page.upgrade().map(|page| page.entity_id()),
                "{case}: the same page"
            );
        }
    }
}

/// `Cmd+T` does what it did wherever a Browser tab does not have the keyboard.
#[gpui_kit::test]
fn cmd_t_preserves_other_contexts(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let (_, page) = open_thread_browser(cx, window, &app, "thread-selected");
    let menu_open =
        |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test());
    let focus_page = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            let page = page.upgrade().expect("the page is alive");
            page.update(cx, |page, cx| page.focus_for_test(window, cx));
            window.render_frame(cx);
        })
        .expect("window");
    };
    let before = open_browser_tabs(cx, &app);

    // The chat beside a shown Browser tab: the + menu.
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update_window(window, |_, window, cx| {
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
    })
    .expect("window");
    press(cx, window, "cmd-t");
    assert!(menu_open(cx), "from the chat");
    // With the menu open the shortcut changes nothing.
    press(cx, window, "cmd-t");
    assert!(menu_open(cx));
    assert_eq!(open_browser_tabs(cx, &app), before);
    press(cx, window, "escape");
    assert!(!menu_open(cx));

    // An overlay over a page that had the keyboard.
    focus_page(cx);
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.open_settings(window, cx));
        window.render_frame(cx);
    })
    .expect("window");
    press(cx, window, "cmd-t");
    assert!(!menu_open(cx), "behind Settings");
    assert_eq!(open_browser_tabs(cx, &app), before);
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.open_settings(window, cx));
        window.render_frame(cx);
    })
    .expect("window");

    // A closed panel whose page had the keyboard.
    focus_page(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    press(cx, window, "cmd-t");
    assert!(!menu_open(cx), "with the panel closed");
    assert_eq!(open_browser_tabs(cx, &app), before);
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    render_frames(cx, window);

    // The terminal keeps the key. It has a session already: showing the tab without one starts a
    // real shell, whose reader thread wakes GPUI's deterministic scheduler from outside.
    let terminal = cx.read(|cx| {
        let right = app.read(cx).right_panel_for_test().read(cx);
        right.terminal_entity()
    });
    cx.update(|cx| {
        terminal.update(cx, |panel, cx| {
            let key = panel.target_for_test().key.clone();
            panel.insert_session_for_test(key, false, cx);
        });
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Terminal, cx)
        });
    });
    render_frames(cx, window);
    cx.update_window(window, |_, window, cx| {
        assert!(terminal.read(cx).launched_in_for_test().is_none());
        window.focus(&terminal.focus_handle(cx), cx);
        window.render_frame(cx);
        assert!(terminal.focus_handle(cx).contains_focused(window, cx));
    })
    .expect("window");
    press(cx, window, "cmd-t");
    assert!(!menu_open(cx), "in the terminal");
    assert_eq!(open_browser_tabs(cx, &app).0, before.0);
}

/// Browsers parked in tabs that do not show stay live up to a cap; past it the least recently
/// shown one closes. Its tab stays with address and title, and loads the page again when shown.
#[gpui_kit::test]
fn parked_browsers_beyond_the_cap_close_least_recently_shown_first(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    // One shown and six parked fill the cap; the eighth tab pushes the first one out.
    let urls: Vec<String> = (1..=8)
        .map(|n| format!("https://page{n}.example/"))
        .collect();
    let mut pages = Vec::new();
    for url in &urls {
        cx.update(|cx| app.update(cx, |app, cx| app.open_browser_tab(url.clone(), false, cx)));
        render_frames(cx, window);
        let id = cx
            .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
            .expect("a browser tab is open");
        let page = cx
            .update(|cx| app.read(cx).browser_weak_for_test(id, cx))
            .expect("the shown tab has a browser");
        pages.push((id, page));
    }
    assert!(
        pages[0].1.upgrade().is_none(),
        "the least recently shown browser closed"
    );
    assert!(pages[1..].iter().all(|(_, page)| page.upgrade().is_some()));
    assert_eq!(
        cx.update(|cx| app.read(cx).right_panel_tabs().browser_ids().count()),
        8,
        "every tab stays"
    );
    let (first, _) = pages[0];
    let title = cx.update(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .browser_tab_title(first, cx)
    });
    assert_eq!(title, "page1.example", "the closed tab keeps its title");

    // Shown again, it loads its address in a new browser, and the next oldest closes.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(conn_state::PanelSurface::Browser(first), cx)
        })
    });
    render_frames(cx, window);
    assert_eq!(
        cx.update(|cx| app.read(cx).browser_target_for_test(first, cx))
            .as_deref(),
        Some(urls[0].as_str())
    );
    assert!(
        pages[1].1.upgrade().is_none(),
        "now the second tab is the oldest"
    );
    assert!(pages[2..].iter().all(|(_, page)| page.upgrade().is_some()));
}

// ---------------------------------------------------------------------------------------------
// Orbit task previews: opened only from Hub's fresh `GET /tasks/{id}`.
// ---------------------------------------------------------------------------------------------

/// The interactive task the preview tests open.
pub(super) const PREVIEW_TASK: i64 = 629;
/// The preview Hub named when the user last looked: cached, so never opened as such.
pub(super) const CACHED_PREVIEW: &str = "https://task-629.orbit.test";
/// The primary environment every preview test learns, so agent rows can name it.
pub(super) const PREVIEW_ENV: &str = "env-a";

/// A Hub that answers `GET /tasks/{id}` from a queue and records each read.
pub(super) struct HubTasks {
    replies: std::sync::Mutex<std::collections::VecDeque<(u16, serde_json::Value)>>,
    reads: std::sync::Mutex<Vec<String>>,
}

impl HubTasks {
    pub(super) fn new(replies: Vec<(u16, serde_json::Value)>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into()),
            reads: std::sync::Mutex::default(),
        })
    }

    pub(super) fn reads(&self) -> Vec<String> {
        self.reads.lock().expect("reads").clone()
    }
}

impl conn_desktop::orbit::HubTransport for HubTasks {
    fn send(
        &self,
        request: conn_desktop::orbit::HubRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<conn_desktop::orbit::HubResponse, conn_desktop::orbit::HubError>,
    > {
        self.reads.lock().expect("reads").push(request.path);
        let (status, body) = self
            .replies
            .lock()
            .expect("replies")
            .pop_front()
            .unwrap_or((
                404,
                json!({ "error": { "code": "http.404", "message": "gone" } }),
            ));
        Box::pin(async move {
            Ok(conn_desktop::orbit::HubResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

/// `GET /tasks/{id}` of the interactive task, its agent running in `agent_thread` on
/// [`PREVIEW_ENV`], with `preview` as Hub's `interactive.preview` (or none).
pub(super) fn task_reply(
    agent_thread: &str,
    preview: Option<(&str, &str)>,
) -> (u16, serde_json::Value) {
    let mut task = json!({
        "id": PREVIEW_TASK, "title": "Preview task", "status": "running",
        "project": { "id": 7, "slug": "conn", "name": "Conn", "code": "CON" },
        "agents": [{
            "id": 1, "role": "implementer", "current": true,
            "conn": { "environment_id": PREVIEW_ENV, "thread_id": agent_thread }
        }]
    });
    if let Some((url, node)) = preview {
        task["interactive"] = json!({ "preview": { "url": url, "node": node } });
    }
    (200, json!({ "data": task }))
}

/// Hub's refusal of a Node without access.
pub(super) fn denied_reply() -> (u16, serde_json::Value) {
    (
        403,
        json!({ "error": { "code": "node_access.required", "message": "No access to this task." } }),
    )
}

/// The cached preview the user chose.
pub(super) fn cached_preview() -> conn_desktop::orbit::tasks::TaskPreview {
    conn_desktop::orbit::tasks::TaskPreview {
        url: CACHED_PREVIEW.to_owned(),
        node: "nick".to_owned(),
    }
}

/// Mounts two threads on [`PREVIEW_ENV`], reading tasks from `hub`.
pub(super) fn mount_preview_app(
    cx: &mut TestAppContext,
    hub: &std::sync::Arc<HubTasks>,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<crate::app::ConnMacApp>,
) {
    // The Hub read runs on the shared runtime's threads.
    cx.executor().allow_parking();
    let (window, app) = mount_two_thread_app(cx);
    let client = conn_desktop::orbit::OrbitTasksClient::new(hub.clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test(PREVIEW_ENV, cx);
            app.set_task_preview_client_for_test(client);
        })
    });
    (window, app)
}

/// Pumps until the last preview request settled. One that never settles reads as an error no
/// test expects.
pub(super) fn settle_preview(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    app: &gpui_kit::Entity<crate::app::ConnMacApp>,
) -> Result<String, String> {
    (0..200)
        .find_map(|_| {
            render_frames(cx, window);
            let outcome = cx.update(|cx| app.read(cx).last_task_preview_for_test());
            if outcome.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            outcome
        })
        .unwrap_or_else(|| Err("the task preview request never settled".to_owned()))
}

/// The address each browser tab of the shown thread loads.
pub(super) fn shown_targets(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnMacApp>,
) -> Vec<Option<String>> {
    cx.update(|cx| {
        let app = app.read(cx);
        app.right_panel_tabs()
            .browser_ids()
            .map(|id| app.browser_target_for_test(id, cx))
            .collect()
    })
}

/// The task's own thread opens Hub's preview in a new Browser tab, from a read made just then:
/// each request reads the task again, nothing cached answers it.
#[gpui_kit::test]
fn browser_tabs_open_a_task_preview_only_from_a_fresh_hub_read(cx: &mut TestAppContext) {
    const THREAD: &str = "thread-selected";
    let preview = Some((CACHED_PREVIEW, "nick"));
    let hub = HubTasks::new(vec![
        task_reply(THREAD, preview),
        task_reply(THREAD, preview),
    ]);
    let (window, app) = mount_preview_app(cx, &hub);
    let (tab, _) = open_thread_browser(cx, window, &app, THREAD);

    for round in 1..=2 {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.open_task_preview_from(Some(tab), PREVIEW_TASK, Some(cached_preview()), cx);
            })
        });
        assert_eq!(
            settle_preview(cx, window, &app),
            Ok(CACHED_PREVIEW.to_owned())
        );
        assert_eq!(
            hub.reads(),
            vec![format!("/tasks/{PREVIEW_TASK}"); round],
            "every open reads the task from Hub again"
        );
    }
    let targets = shown_targets(cx, &app);
    assert_eq!(targets.len(), 3, "each open made its own tab");
    let opened = targets
        .iter()
        .filter(|t| t.as_deref() == Some(CACHED_PREVIEW));
    assert_eq!(opened.count(), 2);

    // Without an earlier read the fresh preview still opens: it is the only address used.
    let hub = HubTasks::new(vec![task_reply(
        THREAD,
        Some(("https://fresh.orbit.test", "nick")),
    )]);
    let client = conn_desktop::orbit::OrbitTasksClient::new(hub);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_task_preview_client_for_test(client);
            app.open_task_preview_from(Some(tab), PREVIEW_TASK, None, cx);
        })
    });
    assert_eq!(
        settle_preview(cx, window, &app),
        Ok("https://fresh.orbit.test".to_owned())
    );
}

/// When the fresh read names another preview, none, or is refused, nothing opens: the cached
/// preview is never loaded in any tab.
#[gpui_kit::test]
fn browser_tabs_refuse_a_changed_missing_or_denied_task_preview(cx: &mut TestAppContext) {
    const THREAD: &str = "thread-selected";
    let hub = HubTasks::new(vec![
        task_reply(THREAD, Some(("https://task-630.orbit.test", "nick"))),
        task_reply(THREAD, Some((CACHED_PREVIEW, "beast"))),
        task_reply(THREAD, None),
        task_reply(
            THREAD,
            Some(("https://task-629.orbit.test/admin?x=1", "nick")),
        ),
        denied_reply(),
    ]);
    let (window, app) = mount_preview_app(cx, &hub);
    let (tab, _) = open_thread_browser(cx, window, &app, THREAD);
    let before = shown_targets(cx, &app);

    for expected in [
        "changed",
        "changed",
        "no longer offers a preview",
        "no longer offers a preview",
        "No access to this task.",
    ] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.open_task_preview_from(Some(tab), PREVIEW_TASK, Some(cached_preview()), cx);
            })
        });
        let outcome = settle_preview(cx, window, &app);
        let Err(error) = outcome else {
            panic!("expected a refusal naming {expected:?}, got {outcome:?}");
        };
        assert!(error.contains(expected), "{error:?} names {expected:?}");
        assert_eq!(shown_targets(cx, &app), before, "no tab opened or moved");
    }
    assert_eq!(hub.reads().len(), 5, "each attempt read the task afresh");
    let chat_error = cx.update(|cx| app.read(cx).chat_for_test().read(cx).error_for_test());
    assert!(
        chat_error.is_some_and(|error| error.contains("No access")),
        "the shown thread's chat says why"
    );
}

/// A preview opens only in the panel of the thread Hub names as the task's (or the thread that
/// made it), and stays in that thread: another thread's panel never gets it.
#[gpui_kit::test]
fn browser_tabs_keep_a_task_preview_in_its_own_thread(cx: &mut TestAppContext) {
    use conn_state::PanelSurface;
    let preview = Some((CACHED_PREVIEW, "nick"));
    let hub = HubTasks::new(vec![
        // Hub names thread-selected's agent, but thread-other asks.
        task_reply("thread-selected", preview),
        // thread-selected asks from its parked panel while thread-other shows.
        task_reply("thread-selected", preview),
    ]);
    let (window, app) = mount_preview_app(cx, &hub);
    let (parked, _) = open_thread_browser(cx, window, &app, "thread-selected");
    let (shown, _) = open_thread_browser(cx, window, &app, "thread-other");
    let shown_before = shown_targets(cx, &app);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_task_preview_from(Some(shown), PREVIEW_TASK, Some(cached_preview()), cx);
        })
    });
    let outcome = settle_preview(cx, window, &app);
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("another thread")),
        "{outcome:?}"
    );
    assert_eq!(shown_targets(cx, &app), shown_before);

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_task_preview_from(Some(parked), PREVIEW_TASK, Some(cached_preview()), cx);
        })
    });
    assert_eq!(
        settle_preview(cx, window, &app),
        Ok(CACHED_PREVIEW.to_owned())
    );
    assert_eq!(
        shown_targets(cx, &app),
        shown_before,
        "the shown thread's panel does not change"
    );
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Browser(shown))
        );
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    let targets = shown_targets(cx, &app);
    assert_eq!(
        targets.len(),
        2,
        "the preview joined the task thread's panel"
    );
    assert_eq!(targets[1].as_deref(), Some(CACHED_PREVIEW));
}
