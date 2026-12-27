//! The Browser panel's history and "Recently used" new-tab page, through a real `BrowserPanel` in
//! the mounted app. The history is the app's own store, shared by the whole test process, so every
//! test names its project with a repository key of its own.

use gpui_kit::Context;

use super::panels_load_errors::{BROWSER_RETRY, BROWSER_VIEW, shown_error};
use super::*;
use crate::panels::BrowserPanelHandle;

type Page = gpui_kit::WeakEntity<BrowserPanelHandle>;

/// The shell of `mount_two_thread_app`, with both projects clones of the repository `key`.
fn mount_cloned_app(cx: &mut TestAppContext, key: &str) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_app(cx);
    let mut shell = two_project_shell();
    for project in &mut shell.projects {
        let mut value = serde_json::to_value(&*project).expect("a project encodes");
        value["repositoryIdentity"] = json!({
            "canonicalKey": key,
            "locator": {
                "source": "git-remote",
                "remoteName": "origin",
                "remoteUrl": format!("git@github.com:{key}.git"),
            },
            "displayName": key,
            "name": "history",
        });
        *project = from_json(value).expect("a project with a repository decodes");
    }
    shell.threads.push(make_thread_shell(ThreadSeedSpec {
        id: "thread-other",
        project_id: "proj-other",
        title: "Other project thread",
        status: "completed",
        activity_run_status: None,
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    }));
    shell.synchronized = true;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    (window, app)
}

/// A browser tab on `url` for `thread`.
fn open_page(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    thread: &str,
    url: &str,
) -> Page {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread(thread, cx);
            app.open_browser_tab(url.into(), false, cx);
        })
    });
    render_frames(cx, window);
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("a browser tab is open");
    cx.update(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser")
}

fn with_page<R>(
    cx: &mut TestAppContext,
    page: &Page,
    f: impl FnOnce(&mut BrowserPanelHandle, &mut Context<'_, BrowserPanelHandle>) -> R,
) -> R {
    cx.update(|cx| page.upgrade().expect("the page is alive").update(cx, f))
}

fn context(cx: &mut TestAppContext, page: &Page) -> Option<String> {
    with_page(cx, page, |panel, _| panel.history_context_for_test())
}

fn urls(key: &str) -> Vec<String> {
    BrowserPanelHandle::history_for_test(key)
        .into_iter()
        .map(|(url, _)| url)
        .collect()
}

fn exists(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
    cx.update_window(window, |_, window, _| {
        window.try_find(id.to_owned()).is_some()
    })
    .expect("the window is open")
}

fn open_row(url: &str) -> String {
    format!("browser-recent-open:{url}")
}

fn remove_row(url: &str) -> String {
    format!("browser-recent-remove:{url}")
}

#[gpui_kit::test]
fn an_opened_address_is_remembered_and_a_revisit_moves_it_up(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/opened";
    let (window, app) = mount_cloned_app(cx, KEY);
    let page = open_page(
        cx,
        window,
        &app,
        "thread-selected",
        "https://one.opened.test/",
    );
    assert_eq!(urls(KEY), ["https://one.opened.test/"]);

    with_page(cx, &page, |panel, cx| {
        panel.navigate("https://two.opened.test/", cx)
    });
    assert_eq!(
        urls(KEY),
        ["https://two.opened.test/", "https://one.opened.test/"]
    );
    with_page(cx, &page, |panel, cx| {
        panel.navigate("https://one.opened.test/", cx)
    });
    assert_eq!(
        urls(KEY),
        ["https://one.opened.test/", "https://two.opened.test/"]
    );
    // A blank page is not a page to come back to.
    with_page(cx, &page, |panel, cx| panel.navigate("about:blank", cx));
    assert_eq!(urls(KEY).len(), 2);
}

#[gpui_kit::test]
fn clones_of_one_repository_share_a_history(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/clones";
    let (window, app) = mount_cloned_app(cx, KEY);
    let first = open_page(
        cx,
        window,
        &app,
        "thread-selected",
        "https://shared.clones.test/",
    );
    let second = open_page(
        cx,
        window,
        &app,
        "thread-other",
        "https://other.clones.test/",
    );
    assert_eq!(context(cx, &first).as_deref(), Some(KEY));
    assert_eq!(
        context(cx, &first),
        context(cx, &second),
        "two checkouts of one repository are one project"
    );
    assert_eq!(
        urls(KEY),
        ["https://other.clones.test/", "https://shared.clones.test/"]
    );
}

#[gpui_kit::test]
fn addresses_opened_before_the_project_is_known_are_recorded_once_it_is(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/late";
    let (window, app) = mount_cloned_app(cx, KEY);
    let page = open_page(
        cx,
        window,
        &app,
        "thread-selected",
        "https://first.late.test/",
    );
    with_page(cx, &page, |panel, cx| {
        panel.set_history_context(None, None, cx)
    });
    assert_eq!(context(cx, &page), None);
    with_page(cx, &page, |panel, cx| {
        panel.navigate("https://waiting.late.test/", cx)
    });
    assert_eq!(
        urls(KEY),
        ["https://first.late.test/"],
        "no project, nothing recorded yet"
    );
    with_page(cx, &page, |panel, cx| {
        panel.set_history_context(Some(KEY.to_owned()), None, cx);
    });
    assert_eq!(
        urls(KEY),
        ["https://waiting.late.test/", "https://first.late.test/"]
    );
}

#[gpui_kit::test]
fn the_new_tab_page_lists_the_recent_pages_and_a_row_opens_or_removes_its_page(
    cx: &mut TestAppContext,
) {
    const KEY: &str = "history-test/page";
    const ONE: &str = "https://one.page.test/";
    const TWO: &str = "https://two.page.test/docs";
    let (window, app) = mount_cloned_app(cx, KEY);
    let page = open_page(cx, window, &app, "thread-selected", ONE);
    with_page(cx, &page, |panel, cx| panel.navigate(TWO, cx));
    with_page(cx, &page, |panel, cx| panel.navigate("about:blank", cx));
    render_frames(cx, window);

    assert!(exists(cx, window, &open_row(ONE)));
    assert!(exists(cx, window, &open_row(TWO)));

    // A row opens its page the way the address bar does, so it moves to the top.
    let clicked = cx.update_window(window, |_, window, cx| window.click(open_row(ONE), cx));
    assert!(clicked.is_ok());
    assert_eq!(
        with_page(cx, &page, |panel, _| panel.target_url().to_owned()),
        ONE
    );
    assert_eq!(urls(KEY), [ONE, TWO]);

    // Back on the blank page, the remove button forgets one page and the row goes.
    with_page(cx, &page, |panel, cx| panel.navigate("about:blank", cx));
    render_frames(cx, window);
    let clicked = cx.update_window(window, |_, window, cx| window.click(remove_row(TWO), cx));
    assert!(clicked.is_ok());
    render_frames(cx, window);
    assert_eq!(urls(KEY), [ONE]);
    assert!(!exists(cx, window, &open_row(TWO)));
    assert!(exists(cx, window, &open_row(ONE)));
}

#[gpui_kit::test]
fn a_change_made_in_another_tab_shows_on_this_tabs_new_tab_page(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/other-tab";
    const SEEN: &str = "https://seen.other-tab.test/";
    let (window, app) = mount_cloned_app(cx, KEY);
    let blank = open_page(cx, window, &app, "thread-selected", "about:blank");
    render_frames(cx, window);
    assert!(!exists(cx, window, &open_row(SEEN)));

    let other = open_page(cx, window, &app, "thread-selected", SEEN);
    with_page(cx, &other, |panel, cx| panel.navigate("about:blank", cx));
    // Show the first tab again: its page draws what the other tab recorded.
    let id = cx
        .update(|cx| app.read(cx).right_panel_tabs().browser_ids().next())
        .expect("the first tab is open");
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(conn_state::PanelSurface::Browser(id), cx);
        });
    });
    render_frames(cx, window);
    assert_eq!(context(cx, &blank).as_deref(), Some(KEY));
    assert!(exists(cx, window, &open_row(SEEN)));
}

#[gpui_kit::test]
fn a_blank_tab_with_no_history_shows_the_empty_page(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/empty";
    let (window, app) = mount_cloned_app(cx, KEY);
    open_page(cx, window, &app, "thread-selected", "about:blank");
    render_frames(cx, window);
    assert!(urls(KEY).is_empty());
    assert!(exists(cx, window, "browser-recent-page"));
    assert!(!exists(cx, window, "browser-recent-list"));
}

#[gpui_kit::test]
fn a_restored_load_records_nothing_and_a_user_navigation_does(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/restore-live";
    const OPENED: &str = "https://opened.restore-live.test/";
    const FINAL: &str = "https://final.restore-live.test/auth/callback";
    const TYPED: &str = "https://typed.restore-live.test/";
    let (window, app) = mount_cloned_app(cx, KEY);
    let page = open_page(cx, window, &app, "thread-selected", OPENED);
    assert_eq!(urls(KEY), [OPENED]);

    // A tab that comes back on where its page ended up: not a visit, so the order stays.
    with_page(cx, &page, |panel, cx| panel.restore(FINAL, cx));
    assert_eq!(
        with_page(cx, &page, |panel, _| panel.target_url().to_owned()),
        FINAL,
        "the restored address still loads"
    );
    assert_eq!(urls(KEY), [OPENED]);

    with_page(cx, &page, |panel, cx| panel.navigate(TYPED, cx));
    assert_eq!(urls(KEY), [TYPED, OPENED]);
}

/// Tabs restored at startup (and, through the same pending load, tabs made again after their
/// browser was closed) load their saved address without touching Recently used.
#[gpui_kit::test]
fn restored_tabs_do_not_move_up_recently_used_at_startup(cx: &mut TestAppContext) {
    const KEY: &str = "history-test/restore-startup";
    const FIRST: &str = "https://first.restore-startup.test/";
    const SECOND: &str = "https://second.restore-startup.test/auth/callback";
    const TYPED: &str = "https://typed.restore-startup.test/";
    let dir = std::env::temp_dir().join(format!(
        "conn-restore-history-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");

    let (window, app) = mount_cloned_app(cx, KEY);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
        })
    });
    open_page(cx, window, &app, "thread-selected", FIRST);
    open_page(cx, window, &app, "thread-selected", SECOND);
    assert_eq!(urls(KEY), [SECOND, FIRST]);
    cx.update(|cx| app.update(cx, |app, cx| app.save_thread_panels_for_test(cx)));
    cx.run_until_parked();
    assert!(path.exists());

    // A restart: a new window reads the saved tabs and shows them.
    let (window, restarted) = mount_cloned_app(cx, KEY);
    cx.update(|cx| {
        restarted.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let id = cx
        .update(|cx| restarted.read(cx).right_panel_tabs().browser_ids().last())
        .expect("the saved tab came back");
    let page = cx
        .update(|cx| restarted.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser");
    assert_eq!(
        with_page(cx, &page, |panel, _| panel.target_url().to_owned()),
        SECOND,
        "the saved address loads"
    );
    assert_eq!(
        urls(KEY),
        [SECOND, FIRST],
        "restoring recorded nothing and moved nothing"
    );

    // The user then opens something: that is recorded.
    with_page(cx, &page, |panel, cx| panel.navigate(TYPED, cx));
    assert_eq!(urls(KEY), [TYPED, SECOND, FIRST]);
    let _ = std::fs::remove_dir_all(dir);
}

/// An app whose project has visited `parked` and then `recent`, restarted with a saved Browser tab
/// on `parked` in `thread-selected`. `thread-other` shows and nothing drew a Browser yet, unless
/// `browser_first` opens a blank one there before the saved tabs are read.
fn restart_with_parked_tab(
    cx: &mut TestAppContext,
    key: &str,
    parked: &str,
    recent: &str,
    browser_first: bool,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let dir = std::env::temp_dir().join(format!(
        "conn-parked-restore-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");
    let (window, app) = mount_cloned_app(cx, key);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
        })
    });
    let page = open_page(cx, window, &app, "thread-selected", parked);
    cx.update(|cx| app.update(cx, |app, cx| app.save_thread_panels_for_test(cx)));
    cx.run_until_parked();
    with_page(cx, &page, |panel, cx| panel.navigate(recent, cx));
    assert_eq!(urls(key), [recent, parked]);

    let (window, restarted) = mount_cloned_app(cx, key);
    let read_saved = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            restarted.update(cx, |app, cx| {
                app.set_thread_panels_path_for_test(path.clone(), cx);
            })
        });
    };
    if !browser_first {
        read_saved(cx);
    }
    cx.update(|cx| {
        restarted.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-other", cx);
        })
    });
    if browser_first {
        open_thread_browser(cx, window, &restarted, "thread-other");
        read_saved(cx);
    }
    let _ = std::fs::remove_dir_all(dir);
    (window, restarted)
}

/// The one Browser tab of `thread`, shown and drawn.
fn show_only_tab(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    thread: &str,
) -> (conn_state::BrowserTabId, Page) {
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(thread, cx)));
    render_frames(cx, window);
    let tabs: Vec<_> = cx.read(|cx| app.read(cx).right_panel_tabs().browser_ids().collect());
    let [id] = tabs[..] else {
        panic!("{thread} has one Browser tab, not {tabs:?}");
    };
    let page = cx
        .read(|cx| app.read(cx).browser_weak_for_test(id, cx))
        .expect("the shown tab has a browser");
    (id, page)
}

fn target(cx: &mut TestAppContext, page: &Page) -> String {
    with_page(cx, page, |panel, _| panel.target_url().to_owned())
}

/// Opening Browser without an address shows Recently used, whatever other threads' restored tabs
/// still wait to load. Their addresses load in their own tabs, once, and as restores.
#[gpui_kit::test]
fn declarative_browser_blank_open_preserves_parked_restore(cx: &mut TestAppContext) {
    let _mode = crate::panels::set_test_declarative_browser_enabled(Some(true));
    const PARKED: &str = "https://parked.blank-open.test/";
    const RECENT: &str = "https://recent.blank-open.test/";
    const MOVED: &str = "https://moved.blank-open.test/";
    for (key, browser_first) in [
        ("history-test/blank-open", false),
        ("history-test/blank-open-mounted", true),
    ] {
        let (window, app) = restart_with_parked_tab(cx, key, PARKED, RECENT, browser_first);
        if !browser_first {
            let mounted = cx.read(|cx| {
                let right = app.read(cx).right_panel_for_test().read(cx);
                right.declarative_browser_for_test().is_some()
            });
            assert!(!mounted, "the saved address waits before the first Browser");
            open_thread_browser(cx, window, &app, "thread-other");
        }

        let (fresh_id, fresh) = show_only_tab(cx, window, &app, "thread-other");
        assert_eq!(target(cx, &fresh), "about:blank", "{key}: nothing loads");
        assert!(exists(cx, window, &open_row(RECENT)), "{key}");
        assert!(exists(cx, window, &open_row(PARKED)), "{key}");
        assert_eq!(urls(key), [RECENT, PARKED], "{key}: no visit is recorded");

        // The parked tab loads its own address, as a restore, under its own thread.
        let (parked_id, parked) = show_only_tab(cx, window, &app, "thread-selected");
        assert_ne!(parked_id, fresh_id);
        assert_eq!(target(cx, &parked), PARKED, "{key}");
        assert_eq!(urls(key), [RECENT, PARKED], "{key}: a restore is no visit");
        let surface = cx.read(|cx| {
            let right = app.read(cx).right_panel_for_test().read(cx);
            let browser = right.declarative_browser_for_test()?;
            browser.read(cx).bound_surface_for_test(parked_id)
        });
        assert_eq!(surface.as_deref(), Some("thread:thread-selected:tab-1"));

        // Once: switching threads replays it in neither tab.
        with_page(cx, &parked, |panel, cx| {
            panel.commit_url_for_test(MOVED, cx)
        });
        let (_, fresh) = show_only_tab(cx, window, &app, "thread-other");
        assert_eq!(target(cx, &fresh), "about:blank", "{key}");
        assert!(exists(cx, window, &open_row(RECENT)), "{key}");
        let (_, parked) = show_only_tab(cx, window, &app, "thread-selected");
        assert_eq!(target(cx, &parked), MOVED, "{key}: restored once");
        assert_eq!(urls(key), [RECENT, PARKED], "{key}");
    }
}

/// A chosen recent page and an explicit address load in the tab they were opened in, and a real
/// certificate error stays there with a Retry of its address. What a parked tab does late reaches
/// no other tab.
#[gpui_kit::test]
fn declarative_browser_explicit_open_keeps_certificate_error(cx: &mut TestAppContext) {
    let _mode = crate::panels::set_test_declarative_browser_enabled(Some(true));
    const KEY: &str = "history-test/explicit-open";
    const PARKED: &str = "https://parked.explicit-open.test/";
    const RECENT: &str = "https://recent.explicit-open.test/";
    const EXPIRED: &str = "https://expired.explicit-open.test/";
    const LATE: &str = "https://late.explicit-open.test/";
    let date_invalid = |url: &str| conn_web::LoadError {
        url: url.to_owned(),
        code: -201,
        text: "ERR_CERT_DATE_INVALID".to_owned(),
    };
    let (window, app) = restart_with_parked_tab(cx, KEY, PARKED, RECENT, false);

    // A row of the fresh tab opens its page in that tab.
    let (chosen_id, chosen) = open_thread_browser(cx, window, &app, "thread-other");
    cx.update_window(window, |_, window, cx| window.click(open_row(PARKED), cx))
        .expect("the row is on screen");
    assert_eq!(target(cx, &chosen), PARKED);
    assert_eq!(urls(KEY), [PARKED, RECENT], "choosing a row is a visit");

    // An explicit address loads in its own tab, and its certificate error shows there.
    let expired = open_page(cx, window, &app, "thread-other", EXPIRED);
    let expired_id = cx
        .read(|cx| app.read(cx).right_panel_tabs().browser_ids().last())
        .expect("the explicit address has a tab");
    assert_ne!(expired_id, chosen_id);
    assert_eq!(target(cx, &expired), EXPIRED);
    assert_eq!(target(cx, &chosen), PARKED);
    assert_eq!(urls(KEY), [EXPIRED, PARKED, RECENT]);
    with_page(cx, &expired, |panel, cx| {
        panel.set_load_error_for_test(Some(date_invalid(EXPIRED)), cx)
    });
    let (_, description) = shown_error(cx, window, BROWSER_VIEW).expect("the warning shows");
    assert_eq!(
        description,
        "The certificate of expired.explicit-open.test is not valid. (ERR_CERT_DATE_INVALID)"
    );
    cx.update_window(window, |_, window, cx| window.click(BROWSER_RETRY, cx))
        .expect("Retry is on screen");
    assert_eq!(
        with_page(cx, &expired, |panel, _| panel.retries_for_test().to_vec()),
        [EXPIRED]
    );

    // An agent drives the parked tab while a fresh tab shows; it navigates and fails late.
    let (fresh_id, fresh) = open_thread_browser(cx, window, &app, "thread-other");
    let right = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    let parked_owner = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    let parked_id = cx
        .read(|cx| app.read(cx).browser_tabs_of_for_test(&parked_owner))
        .into_iter()
        .next()
        .expect("the saved tab is parked");
    cx.update_window(window, |_, window, cx| {
        right.update(cx, |right, cx| {
            let owner = Some("thread:thread-selected".to_owned());
            right.host_preview_tab(parked_id, owner, window, cx);
        });
    })
    .expect("window");
    let parked = cx
        .read(|cx| app.read(cx).browser_weak_for_test(parked_id, cx))
        .expect("the agent's tab has a browser");
    assert_eq!(
        target(cx, &parked),
        PARKED,
        "the parked tab kept its address"
    );
    let sync = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            right.update(cx, |right, cx| {
                right.sync_preview_tab(parked_id, Some(LATE.to_owned()), cx);
            });
        });
    };
    sync(cx);
    with_page(cx, &parked, |panel, cx| {
        panel.set_load_error_for_test(Some(date_invalid(LATE)), cx)
    });
    let assert_fresh = |cx: &mut TestAppContext, when: &str| {
        render_frames(cx, window);
        assert_eq!(
            cx.read(|cx| app.read(cx).right_panel_tabs().active().cloned()),
            Some(conn_state::PanelSurface::Browser(fresh_id)),
            "{when}"
        );
        assert_eq!(target(cx, &fresh), "about:blank", "{when}");
        assert_eq!(shown_error(cx, window, BROWSER_VIEW), None, "{when}");
        assert!(exists(cx, window, &open_row(RECENT)), "{when}");
    };
    assert_fresh(cx, "the parked tab navigated and failed");
    assert_eq!(target(cx, &parked), LATE);

    // The agent's last report can come after its tab closed.
    cx.update(|cx| app.update(cx, |app, cx| app.release_thread_panel(&parked_owner, cx)));
    sync(cx);
    assert_fresh(cx, "the closed tab reported a navigation");
    assert_eq!(urls(KEY), [EXPIRED, PARKED, RECENT]);

    // The certificate error is still where it happened.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(conn_state::PanelSurface::Browser(expired_id), cx);
        });
    });
    render_frames(cx, window);
    assert!(shown_error(cx, window, BROWSER_VIEW).is_some());
}
