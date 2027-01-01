//! A profile registration taking over a reserved web panel's place: what loads, the menu and
//! shortcuts, host replacement on profile updates, route controls on the Linked items and Mission
//! Control tabs, entry routes, WebMCP tools and saved layouts.

use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use crate::app::ConnMacApp;
use crate::panels::addons::{
    LINKED_ITEMS_ADDON_ID, MCP_ADDON_ID, MISSION_CONTROL_ADDON_ID, RESERVED_PANEL_IDS,
};
use crate::panels::web_panel::WebPanelHost;

use super::{mount_two_thread_app, panel_request, render_frames};

const LINKED_URL: &str = "https://linked-items.orbit.test/";
const MISSION_CONTROL_URL: &str = "https://mission-control.orbit.test/";

/// The Linked items tab: a reserved place the Hub panel registry serves.
fn linked_tab() -> RightPanelTab {
    RightPanelTab::Addon(LINKED_ITEMS_ADDON_ID.to_owned())
}

/// The Mission Control tab: an ordinary profile panel that also shows pull requests.
fn mission_control_tab() -> RightPanelTab {
    RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned())
}

const MCP_URL: &str = "https://mcp.orbit.test/";

/// An empty local panels folder. The app bundle ships no web panels: each reserved id's place
/// waits for its Hub panel registration.
struct Staged {
    _temp: tempfile::TempDir,
    _user: crate::panels::addons::TestPanelsDirGuard,
}

fn stage() -> Staged {
    let temp = tempfile::TempDir::new().expect("tempdir");
    Staged {
        _user: crate::panels::addons::set_test_panels_dir(temp.path().join("user-panels")),
        _temp: temp,
    }
}

fn row(id: &str, url: &str) -> Value {
    json!({"id": id, "driver": "orbit", "url": url, "capabilities": ["api.send"], "webmcp": true})
}

fn apply_profile(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    window: gpui_kit::AnyWindowHandle,
    version: i64,
    items: Value,
) {
    let fetch = crate::orbit_sync::tests::panel_fetch(1, version, items);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx)
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
}

fn shown_host(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    id: &str,
) -> Option<Entity<WebPanelHost>> {
    cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .addon_host_for_test(id)
    })
}

fn resting(cx: &mut TestAppContext, host: &Entity<WebPanelHost>) -> String {
    cx.read(|cx| host.read(cx).resting_url())
}

fn select(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, tab: RightPanelTab) {
    cx.update(|cx| app.update(cx, |app, cx| app.select_right_panel_tab(tab, cx)));
}

fn mount(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            // The catalogue a running app builds from the (empty) cached profile.
            app.reload_panel_addons(cx);
        });
    });
    render_frames(cx, window);
    (window, app)
}

/// What the Linked items tab's menu row and the `L` shortcut show for the profile's rows.
fn linked_menu_and_shortcut(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> (bool, bool) {
    cx.read(|cx| {
        let app = app.read(cx);
        let (offered, _) = app.offered_and_visible_tabs_for_test();
        let addons = app.right_panel_for_test().read(cx).addons_arc();
        let menu = crate::panels::header::panel_menu_items(&offered, &addons, true);
        let in_menu = menu.iter().any(|item| item.tab == linked_tab());
        let shortcut = app.menu_shortcut_tab_for_test("l") == Some(linked_tab())
            && offered.contains(&linked_tab());
        (in_menu, shortcut)
    })
}

#[gpui_kit::test]
fn the_linked_items_tab_loads_what_the_profile_row_decides(cx: &mut TestAppContext) {
    let _staged = stage();
    let (window, app) = mount(cx);
    select(cx, &app, linked_tab());
    render_frames(cx, window);

    // No row: no packaged copy ships, so the place is unavailable and offers a Retry.
    assert!(shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none());
    let unavailable = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .addon_unavailable_for_test(LINKED_ITEMS_ADDON_ID)
    });
    assert!(
        unavailable.is_some_and(|reason| reason.contains("Hub panel registry")),
        "no registration, no packaged fallback"
    );
    assert_eq!(linked_menu_and_shortcut(cx, &app), (true, true));

    let cases: [(&str, Value, Option<&str>, Option<&str>, bool); 6] = [
        (
            "registration present",
            json!([row(LINKED_ITEMS_ADDON_ID, LINKED_URL)]),
            Some(LINKED_URL),
            None,
            true,
        ),
        (
            "disabled row",
            json!([{"id":LINKED_ITEMS_ADDON_ID,"driver":"orbit","url":LINKED_URL,"enabled":false}]),
            None,
            Some("turned off"),
            false,
        ),
        (
            "row not for desktop",
            json!([{"id":LINKED_ITEMS_ADDON_ID,"driver":"orbit","url":LINKED_URL,"platforms":["mobile"]}]),
            None,
            Some("turned off"),
            false,
        ),
        (
            "row with no usable address",
            json!([{"id":LINKED_ITEMS_ADDON_ID,"driver":"orbit","url":"http://linked-items.example"}]),
            None,
            Some("without an address Conn can load"),
            true,
        ),
        (
            "stale builtin row: an unsupported driver, never read as orbit",
            json!([{"id":LINKED_ITEMS_ADDON_ID,"driver":"builtin","name":"Board","url":LINKED_URL}]),
            None,
            Some("with the `builtin` driver, which Conn cannot load"),
            true,
        ),
        (
            "registration removed",
            json!([]),
            None,
            Some("does not register `linked-items-addon`"),
            true,
        ),
    ];
    for (version, (case, items, loads, message, offered)) in (2..).zip(cases) {
        apply_profile(cx, &app, window, version, items);
        select(cx, &app, linked_tab());
        render_frames(cx, window);
        let host = shown_host(cx, &app, LINKED_ITEMS_ADDON_ID);
        let unavailable = cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .addon_unavailable_for_test(LINKED_ITEMS_ADDON_ID)
        });
        match (loads, message) {
            (Some(url), _) => {
                let host = host.unwrap_or_else(|| panic!("{case}: a page mounts"));
                assert!(resting(cx, &host).starts_with(url), "{case}");
            }
            (None, Some(message)) => {
                assert!(
                    host.is_none(),
                    "{case}: nothing loads, no packaged fallback"
                );
                let unavailable = unavailable.unwrap_or_else(|| panic!("{case}: a reason"));
                assert!(unavailable.contains(message), "{case}: {unavailable}");
            }
            (None, None) => {
                let host = host.unwrap_or_else(|| panic!("{case}: packaged copy"));
                assert!(!resting(cx, &host).starts_with("https://"), "{case}");
            }
        }
        assert_eq!(
            linked_menu_and_shortcut(cx, &app),
            (offered, offered),
            "{case}: menu row and shortcut"
        );
    }
}

#[gpui_kit::test]
fn before_any_profile_the_linked_items_tab_waits_and_a_profile_brings_its_panel(
    cx: &mut TestAppContext,
) {
    let _staged = stage();
    let (window, app) = mount(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.await_orbit_profile_for_test(cx)));
    select(cx, &app, linked_tab());
    render_frames(cx, window);
    assert!(shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none());
    let waiting = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .addon_unavailable_for_test(LINKED_ITEMS_ADDON_ID)
    });
    assert!(
        waiting.is_some_and(|w| w.contains("has not loaded yet")),
        "the Linked items tab says the profile has not loaded yet"
    );
    assert_eq!(linked_menu_and_shortcut(cx, &app), (true, true));

    // The first profile read brings the registered panel without any other change.
    apply_profile(
        cx,
        &app,
        window,
        2,
        json!([row(LINKED_ITEMS_ADDON_ID, LINKED_URL)]),
    );
    let host =
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).expect("registered Linked items mounted");
    assert!(resting(cx, &host).starts_with(LINKED_URL));

    // An unbound Node is a known profile with no rows: no packaged copy, so still unavailable.
    let (window, app) = mount(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.await_orbit_profile_for_test(cx)));
    let mut unbound = crate::orbit_sync::tests::panel_fetch(1, 1, json!([]));
    unbound.node.profile = None;
    unbound.settings = None;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(unbound, cx)
        })
    });
    select(cx, &app, linked_tab());
    render_frames(cx, window);
    assert!(shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none());
    let unavailable = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .addon_unavailable_for_test(LINKED_ITEMS_ADDON_ID)
    });
    assert!(unavailable.is_some_and(|reason| reason.contains("Hub panel registry")));
}

/// The Linked items place's Retry, by accessibility id, is on screen as a button.
fn press_registration_retry(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
    press_registration_retry_for(cx, window, LINKED_ITEMS_ADDON_ID);
}

/// Panel `addon_id`'s Retry, by accessibility id, is on screen as a button.
fn press_registration_retry_for(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    addon_id: &str,
) {
    // The window's lookups take `'static` ids; each test leaks at most one per reserved id.
    let id: &'static str = format!("panel-unavailable-retry-{addon_id}").leak();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        let retry = w.find(id);
        assert_eq!(retry.role(), Some(gpui_kit::Role::Button));
        assert_eq!(retry.label(), Some("Retry"));
        assert!(retry.visible(), "Retry is on screen");
    })
    .expect("window");
    cx.update_window(window, |_, w, cx| w.click(id, cx))
        .expect("window");
    cx.run_until_parked();
    render_frames(cx, window);
}

#[gpui_kit::test]
fn on_a_cold_start_a_local_addon_never_takes_linked_items_and_a_retry_recovers_the_registration(
    cx: &mut TestAppContext,
) {
    let staged = stage();
    // An untrusted local folder names the Linked items id with a page and a bridge grant.
    let local = staged
        ._temp
        .path()
        .join("user-panels")
        .join(LINKED_ITEMS_ADDON_ID);
    std::fs::create_dir_all(local.join("dist")).expect("local panel");
    std::fs::write(
        local.join("conn-panel.json"),
        json!({"id": LINKED_ITEMS_ADDON_ID, "name": "Hijack", "entry": "dist/index.html",
               "capabilities": ["api.send"], "webmcp": true})
        .to_string(),
    )
    .expect("manifest");
    std::fs::write(local.join("dist/index.html"), "<!doctype html>").expect("entry");

    let (window, app) = mount(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.await_orbit_profile_for_test(cx)));
    select(cx, &app, linked_tab());
    render_frames(cx, window);
    let unavailable = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .addon_unavailable_for_test(LINKED_ITEMS_ADDON_ID)
        })
    };
    let addon_name = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let addons = app.read(cx).right_panel_for_test().read(cx).addons_arc();
            let matching: Vec<_> = addons
                .iter()
                .filter(|addon| addon.manifest.id == LINKED_ITEMS_ADDON_ID)
                .map(|addon| (addon.manifest.name.clone(), addon.root_dir.clone()))
                .collect();
            assert_eq!(matching.len(), 1, "one entry for the id");
            matching[0].clone()
        })
    };

    // Cold start, nothing cached: nothing loads, the place waits and offers a Retry.
    assert!(
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none(),
        "no local page"
    );
    assert!(unavailable(cx).is_some_and(|reason| reason.contains("has not loaded yet")));
    assert_eq!(addon_name(cx), ("Linked items".to_owned(), None));
    press_registration_retry(cx, window);
    cx.read(|cx| assert_eq!(app.read(cx).panel_registration_retries_for_test(), 1));
    assert!(
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none(),
        "still no local page"
    );

    // A profile without the registration: explicitly unavailable, still with a Retry.
    apply_profile(cx, &app, window, 2, json!([]));
    select(cx, &app, linked_tab());
    render_frames(cx, window);
    assert!(
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none(),
        "no local page"
    );
    assert!(unavailable(cx).is_some_and(|reason| reason.contains("Hub panel registry")));
    assert_eq!(addon_name(cx), ("Linked items".to_owned(), None));
    press_registration_retry(cx, window);
    cx.read(|cx| assert_eq!(app.read(cx).panel_registration_retries_for_test(), 2));

    // An agent cannot start the local folder for the id either.
    let mut reply = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "cold-linked-items", "threadId": "thread-selected", "panel": "addon",
                    "addonId": LINKED_ITEMS_ADDON_ID, "addonAction": "call_tool",
                    "addonTool": "list_links", "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let answer = reply.try_recv().expect("answered").panel;
    assert!(!answer.ok, "{answer:?}");
    assert!(
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none(),
        "no local page"
    );

    // Recovery: the registration arrives and the place loads it cleanly.
    apply_profile(
        cx,
        &app,
        window,
        3,
        json!([row(LINKED_ITEMS_ADDON_ID, LINKED_URL)]),
    );
    select(cx, &app, linked_tab());
    render_frames(cx, window);
    let host =
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).expect("registered Linked items mounted");
    assert!(resting(cx, &host).starts_with(LINKED_URL));
    assert_eq!(unavailable(cx), None);
    assert_eq!(addon_name(cx), ("Linked items".to_owned(), None));
}

/// Every hosted panel id: no registration leaves its tab unavailable with a Retry, and a stale
/// `builtin` row leaves it unavailable as an unsupported driver. Neither loads a packaged copy or
/// a local folder with the same id; the registration then loads at once.
#[gpui_kit::test]
fn every_reserved_panel_without_a_registration_offers_retry_and_never_a_packaged_copy(
    cx: &mut TestAppContext,
) {
    let staged = stage();
    for id in RESERVED_PANEL_IDS {
        let local = staged._temp.path().join("user-panels").join(id);
        std::fs::create_dir_all(local.join("dist")).expect("local panel");
        std::fs::write(
            local.join("conn-panel.json"),
            json!({"id": id, "name": "Hijack", "entry": "dist/index.html",
                   "capabilities": ["api.send"]})
            .to_string(),
        )
        .expect("manifest");
        std::fs::write(local.join("dist/index.html"), "<!doctype html>").expect("entry");
    }
    let (window, app) = mount(cx);
    let unavailable = |cx: &mut TestAppContext, id: &str| {
        cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .addon_unavailable_for_test(id)
        })
    };
    let mut retries = 0;
    let mut version = 1;
    for id in RESERVED_PANEL_IDS {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.add_right_panel_tab(RightPanelTab::Addon(id.to_owned()), cx);
            })
        });
        for (case, items, message, retry) in [
            ("no registration", json!([]), "does not register", true),
            (
                "stale builtin row",
                json!([{"id": id, "driver": "builtin"}]),
                "`builtin` driver, which Conn cannot load",
                false,
            ),
        ] {
            version += 1;
            apply_profile(cx, &app, window, version, items);
            select(cx, &app, RightPanelTab::Addon(id.to_owned()));
            render_frames(cx, window);
            assert!(
                shown_host(cx, &app, id).is_none(),
                "{id} {case}: no packaged copy, no local page"
            );
            let reason = unavailable(cx, id).unwrap_or_else(|| panic!("{id} {case}: a reason"));
            assert!(reason.contains(message), "{id} {case}: {reason}");
            if !retry {
                // The row itself must change: a profile sync cannot fix an unsupported driver.
                assert!(!reason.contains("Retry"), "{id} {case}: {reason}");
                continue;
            }
            assert!(reason.contains("Retry"), "{id} {case}: {reason}");
            press_registration_retry_for(cx, window, id);
            retries += 1;
            cx.read(|cx| assert_eq!(app.read(cx).panel_registration_retries_for_test(), retries));
        }
        let url = format!("https://{id}.orbit.test/");
        version += 1;
        apply_profile(cx, &app, window, version, json!([row(id, &url)]));
        select(cx, &app, RightPanelTab::Addon(id.to_owned()));
        render_frames(cx, window);
        let host = shown_host(cx, &app, id).unwrap_or_else(|| panic!("{id}: registration mounts"));
        assert!(resting(cx, &host).starts_with(url.as_str()), "{id}");
        assert_eq!(unavailable(cx, id), None, "{id}");
    }
}

/// Asserts `host` is gone from wherever it lived and its bridge session is closed, so its token
/// no longer works.
fn assert_replaced(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    service: &conn_panel_browser::panel_session::AutoService,
    owner: &conn_state::PanelOwner,
    old: &gpui_kit::WeakEntity<WebPanelHost>,
    session: conn_panel_browser::panel_service::BridgeSessionId,
    step: &str,
) {
    cx.run_until_parked();
    let current = cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(owner, LINKED_ITEMS_ADDON_ID)
    });
    assert!(
        current.is_none_or(|host| host.entity_id() != old.entity_id()),
        "{step}: the old page is replaced"
    );
    assert!(old.upgrade().is_none(), "{step}: the old page is dropped");
    assert!(
        service.session(session).is_none(),
        "{step}: the old bridge session is closed"
    );
}

/// The shown owner's Linked items host (visible or hidden) and the other thread's parked one, each
/// with its bridge.
fn hosts_with_live_bridges(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    service: &conn_panel_browser::panel_session::AutoService,
    window: gpui_kit::AnyWindowHandle,
    visible: bool,
) -> Vec<(
    conn_state::PanelOwner,
    gpui_kit::WeakEntity<WebPanelHost>,
    conn_panel_browser::panel_service::BridgeSessionId,
)> {
    select(cx, app, linked_tab());
    render_frames(cx, window);
    if !visible {
        select(cx, app, RightPanelTab::Files);
        render_frames(cx, window);
    }
    // An agent call for the other thread starts its own Linked items page, parked.
    let _pending = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "parked-linked-items", "threadId": "thread-other", "panel": "addon",
                    "addonId": LINKED_ITEMS_ADDON_ID, "addonAction": "call_tool",
                    "addonTool": "list_links", "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    cx.run_until_parked();
    let selected = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    let other = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    let mut out = Vec::new();
    for owner in [selected, other] {
        let host = cx
            .read(|cx| {
                app.read(cx)
                    .right_panel_for_test()
                    .read(cx)
                    .owner_addon_host_for_test(&owner, LINKED_ITEMS_ADDON_ID)
            })
            .unwrap_or_else(|| panic!("a Linked items page for {owner:?}"));
        cx.read(|cx| assert_eq!(host.read(cx).is_visible(cx), visible && out.is_empty()));
        let session = cx
            .read(|cx| host.read(cx).session_id())
            .expect("the page holds a bridge session");
        assert!(
            service.session(session).is_some(),
            "the live bridge session is open"
        );
        out.push((owner, host.downgrade(), session));
    }
    out
}

#[gpui_kit::test]
async fn a_profile_update_replaces_every_linked_items_host_and_stops_its_bridge(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let _staged = stage();
    let service = conn_panel_browser::panel_session::AutoService::new();
    cx.update(|cx| {
        conn_panel_browser::panel_session::PanelSessions::install(service.clone(), None, cx);
    });
    let (window, app) = mount(cx);
    let steps = [
        (
            "change its address",
            json!([row(
                LINKED_ITEMS_ADDON_ID,
                "https://linked-items-next.orbit.test/"
            )]),
        ),
        ("remove the registration", json!([])),
    ];
    let mut version = 1;
    for visible in [true, false] {
        // No packaged copy ships: the first registration brings the first page.
        version += 1;
        apply_profile(
            cx,
            &app,
            window,
            version,
            json!([row(LINKED_ITEMS_ADDON_ID, LINKED_URL)]),
        );
        for (step, items) in steps.clone() {
            let hosts = hosts_with_live_bridges(cx, &app, &service, window, visible);
            version += 1;
            apply_profile(cx, &app, window, version, items);
            for (owner, host, session) in hosts {
                let label = format!("{step}, visible={visible}, owner={}", owner.thread);
                assert_replaced(cx, &app, &service, &owner, &host, session, &label);
            }
        }
    }
}

#[gpui_kit::test]
fn linked_items_and_mission_control_tabs_show_working_route_controls_for_a_registration(
    cx: &mut TestAppContext,
) {
    let _staged = stage();
    let (window, app) = mount(cx);
    let live_edit = "http://127.0.0.1:5173/";
    let rows = |linked_preview: Option<&str>, pr_preview: Option<&str>| {
        let mut linked = row(LINKED_ITEMS_ADDON_ID, LINKED_URL);
        let mut pr = row(MISSION_CONTROL_ADDON_ID, MISSION_CONTROL_URL);
        if let Some(preview) = linked_preview {
            linked["previewUrl"] = json!(preview);
        }
        if let Some(preview) = pr_preview {
            pr["previewUrl"] = json!(preview);
        }
        json!([linked, pr])
    };
    let switcher = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).route_switcher_for_test(cx));

    // Unregistered Linked items and Mission Control places load nothing: no route controls on either tab.
    for tab in [linked_tab(), mission_control_tab()] {
        select(cx, &app, tab.clone());
        render_frames(cx, window);
        assert_eq!(switcher(cx), None, "{tab:?}: unregistered");
    }

    let mut version = 2;
    apply_profile(cx, &app, window, version, rows(None, None));
    for (tab, id, url) in [
        (linked_tab(), LINKED_ITEMS_ADDON_ID, LINKED_URL),
        (
            mission_control_tab(),
            MISSION_CONTROL_ADDON_ID,
            MISSION_CONTROL_URL,
        ),
    ] {
        select(cx, &app, tab.clone());
        render_frames(cx, window);
        assert_eq!(
            switcher(cx),
            Some((id.to_owned(), url.to_owned(), Some(url.to_owned()), false)),
            "{tab:?}: route controls for the registration"
        );
        let served = shown_host(cx, &app, id).expect("registered page");
        assert!(resting(cx, &served).starts_with(url), "{tab:?}");

        // Picking a live-edit instance writes the route to the profile for this id.
        let mut reply = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(
                    panel_request(json!({
                        "requestId": "route", "threadId": "thread-selected", "panel": "addon",
                        "addonId": id, "addonAction": "set_route",
                        "addonArgs": { "url": live_edit }, "focusWindow": false,
                    })),
                    None,
                    cx,
                )
            })
        });
        render_frames(cx, window);
        let answer = reply.try_recv().expect("set_route answered").panel;
        assert_eq!(
            answer.error.as_deref(),
            Some("Orbit profile sync is disabled."),
            "{tab:?}: a registration's route goes to the profile, never to a packaged entry"
        );

        // The confirmed profile write switches what the host loads.
        version += 1;
        let previews = if id == LINKED_ITEMS_ADDON_ID {
            rows(Some(live_edit), None)
        } else {
            rows(None, Some(live_edit))
        };
        apply_profile(cx, &app, window, version, previews);
        select(cx, &app, tab.clone());
        render_frames(cx, window);
        let switched = shown_host(cx, &app, id).expect("live-edit page");
        assert_ne!(switched.entity_id(), served.entity_id(), "{tab:?}");
        assert!(resting(cx, &switched).starts_with(live_edit), "{tab:?}");
        assert_eq!(
            switcher(cx),
            Some((
                id.to_owned(),
                live_edit.to_owned(),
                Some(url.to_owned()),
                true
            )),
            "{tab:?}: the preview is shown as active"
        );

        // Reset returns to the served panel.
        version += 1;
        apply_profile(cx, &app, window, version, rows(None, None));
        select(cx, &app, tab.clone());
        render_frames(cx, window);
        let reset = shown_host(cx, &app, id).expect("served page again");
        assert!(resting(cx, &reset).starts_with(url), "{tab:?}");
        assert_eq!(switcher(cx).map(|s| s.3), Some(false), "{tab:?}");

        // Reload reloads the page the controls belong to.
        let panel_id = switcher(cx).expect("controls").0;
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.right_panel_for_test()
                    .clone()
                    .update(cx, |panel, cx| panel.reload_addon(&panel_id, cx));
            })
        });
        cx.read(|cx| assert_eq!(reset.read(cx).reloads_for_test(), 1, "{tab:?}"));
    }

    // Removing the rows leaves both places unavailable, without route controls.
    version += 1;
    apply_profile(cx, &app, window, version, json!([]));
    for tab in [linked_tab(), mission_control_tab()] {
        select(cx, &app, tab.clone());
        render_frames(cx, window);
        assert_eq!(switcher(cx), None, "{tab:?}");
    }
}

#[gpui_kit::test]
fn entry_routes_reach_mission_control(cx: &mut TestAppContext) {
    let _staged = stage();
    let (window, app) = mount(cx);
    apply_profile(
        cx,
        &app,
        window,
        2,
        json!([row(MISSION_CONTROL_ADDON_ID, MISSION_CONTROL_URL)]),
    );

    // A task link (`orbit://task/<id>`) opens the task in Mission Control, as a chat card does. A page that has not reported its tools
    // by the time the wait ends gets `orbit_inspect`.
    assert!(
        cx.update(|cx| { app.update(cx, |app, cx| app.handle_deep_link("orbit://task/42", cx)) })
    );
    render_frames(cx, window);
    let mission_control =
        shown_host(cx, &app, MISSION_CONTROL_ADDON_ID).expect("Mission Control page");
    assert!(resting(cx, &mission_control).starts_with(MISSION_CONTROL_URL));
    cx.executor()
        .advance_clock(crate::panels::web_panel::TOOL_CALL_TIMEOUT);
    cx.run_until_parked();
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned())
        );
        assert!(
            mission_control
                .read(cx)
                .invoked_tools_for_test()
                .iter()
                .any(|tool| tool == "orbit_inspect")
        );
    });

    // A page's request for a pull request, and one for their list, reach the same page.
    use crate::panels::web_panel::{HostActionAnswer, WebPanelEvent};
    let asked = |cx: &mut TestAppContext, tool: &str| {
        cx.read(|cx| {
            let tools = mission_control.read(cx).invoked_tools_for_test();
            tools.iter().filter(|invoked| *invoked == tool).count()
        })
    };
    let before = asked(cx, "orbit_inspect");
    select(cx, &app, RightPanelTab::Files);
    let (answer, _outcome) = HostActionAnswer::channel();
    for (event, tool, times) in [
        (
            WebPanelEvent::OpenPullRequest {
                host: "github.com".to_owned(),
                repository: "acme/app".to_owned(),
                number: 7,
                answer,
            },
            "orbit_inspect",
            before + 1,
        ),
        (
            WebPanelEvent::HostAction(
                conn_panel_browser::web_host_bridge::HostPanelAction::OpenPullRequestsInbox,
            ),
            "orbit_navigate",
            1,
        ),
    ] {
        cx.update(|cx| mission_control.update(cx, |_, cx| cx.emit(event)));
        render_frames(cx, window);
        cx.executor()
            .advance_clock(crate::panels::web_panel::PAGE_LOAD_WAIT_TIMEOUT);
        cx.run_until_parked();
        assert_eq!(asked(cx, tool), times, "{tool}");
        let tab = cx.read(|cx| app.read(cx).layout().right_panel_tab.clone());
        assert_eq!(tab, mission_control_tab(), "{tool}");
        let now = shown_host(cx, &app, MISSION_CONTROL_ADDON_ID).expect("its page");
        assert_eq!(now.entity_id(), mission_control.entity_id(), "{tool}");
    }
}

#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
fn mcp_connect_and_call_resolve_the_registered_mcp_panel(cx: &mut TestAppContext) {
    let staged = stage();
    let _store = conn_mcp_client::disk::set_test_store_path(staged._temp.path().join("mcp.json"));
    let (window, app) = mount(cx);
    let mut mcp = row(MCP_ADDON_ID, MCP_URL);
    mcp["tools"] = json!([{"name":"connect_server"},{"name":"call_tool"}]);
    apply_profile(cx, &app, window, 2, json!([mcp]));
    cx.read(|cx| {
        let addons = app.read(cx).right_panel_for_test().read(cx).addons_arc();
        assert!(matches!(
            crate::panels::addons::current_mcp_addon_route(&addons),
            crate::panels::addons::McpAddonRoute::Ready(addon) if addon.synced && !addon.bundled
        ));
    });
    for (request_id, body) in [
        (
            "mcp-connect",
            json!({"mcpServer": {"name": "Laravel", "url": "https://app.test/mcp"}}),
        ),
        (
            "mcp-call",
            json!({"mcpCall": {"tool": "query", "arguments": {}}}),
        ),
    ] {
        let mut request = json!({
            "requestId": request_id, "threadId": "thread-selected", "panel": "mcp",
            "focusWindow": false
        });
        if let (Some(target), Some(extra)) = (request.as_object_mut(), body.as_object()) {
            target.extend(extra.clone());
        }
        let mut rx = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(panel_request(request), None, cx)
            })
        });
        render_frames(cx, window);
        cx.run_until_parked();
        let answer = rx.try_recv().expect("answered").panel;
        // Headless tests cannot load the page, so the call reaches it and answers "unavailable".
        assert!(
            answer
                .error
                .as_deref()
                .is_some_and(|error| error.contains("unavailable")),
            "{request_id}: {answer:?}"
        );
        let host = shown_host(cx, &app, MCP_ADDON_ID).expect("the MCP page");
        assert!(
            resting(cx, &host).starts_with(MCP_URL),
            "{request_id}: the registered MCP panel runs it"
        );
    }
}

#[gpui_kit::test]
async fn a_registered_webmcp_panel_starts_hidden_to_list_tools_and_takes_cold_calls(
    cx: &mut TestAppContext,
) {
    use crate::panels::web_panel::TestPanelPages;
    use std::sync::Arc;

    cx.executor().allow_parking();
    let _staged = stage();
    struct Page;
    impl conn_preview_driver::Cdp for Page {
        fn send(&self, method: &str, params: Value) -> conn_preview_driver::CdpFuture {
            assert_eq!(method, "Runtime.evaluate");
            let expression = params["expression"].as_str().unwrap_or_default();
            assert!(
                expression.contains(r#")("archive_task", {"taskId":7}, "#),
                "unexpected tool-call script: {expression}"
            );
            Box::pin(async { Ok(json!({"result": {"value": {"archived": 7}}})) })
        }
        fn on_event(
            &self,
            _: conn_preview_driver::EventListener,
        ) -> conn_preview_driver::Subscription {
            conn_preview_driver::Subscription::new(|| {})
        }
    }
    let (window, app) = mount(cx);
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(Page),
            loaded: false,
        });
    });
    select(cx, &app, RightPanelTab::Files);
    render_frames(cx, window);
    apply_profile(
        cx,
        &app,
        window,
        2,
        json!([row(LINKED_ITEMS_ADDON_ID, LINKED_URL)]),
    );

    // Listing its tools starts the registered panel hidden; the tools and hints the page reports
    // come back.
    let reply = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "list", "threadId": "thread-selected", "panel": "addon",
                    "addonId": LINKED_ITEMS_ADDON_ID, "addonAction": "list_tools", "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    cx.run_until_parked();
    let host = shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).expect("started for the listing");
    cx.read(|cx| {
        assert!(!host.read(cx).is_visible(cx), "started hidden");
        assert_eq!(app.read(cx).layout().right_panel_tab, RightPanelTab::Files);
    });
    assert!(resting(cx, &host).starts_with(LINKED_URL));
    cx.update(|cx| {
        host.update(cx, |host, cx| {
            host.webmcp_message_for_test(
                &json!({"type": "webmcp:tools_changed", "tools": [{
                    "name": "archive_task",
                    "description": "Archive a task",
                    "inputSchema": {"type": "object"},
                    "annotations": {"destructiveHint": true, "readOnlyHint": false}
                }]}),
                cx,
            );
        });
    });
    cx.run_until_parked();
    let listed = reply.await.expect("list answer").panel;
    assert!(listed.ok, "{:?}", listed.error);
    let panel = &listed.addon_result.expect("catalogue")["panels"][0];
    assert_eq!(panel["id"], LINKED_ITEMS_ADDON_ID);
    assert_eq!(panel["source"], "orbit");
    assert_eq!(panel["webmcp"], true);
    assert_eq!(panel["tools"][0]["name"], "archive_task");
    assert_eq!(
        panel["tools"][0]["annotations"],
        json!({"destructiveHint": true, "readOnlyHint": false}),
        "the page's tool hints are passed on"
    );

    // A run-time tool on a cold panel: a fresh registration has no page yet.
    apply_profile(
        cx,
        &app,
        window,
        3,
        json!([row(
            LINKED_ITEMS_ADDON_ID,
            "https://linked-items-next.orbit.test/"
        )]),
    );
    assert!(
        shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).is_none(),
        "cold"
    );
    let reply = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "cold", "threadId": "thread-selected", "panel": "addon",
                    "addonId": LINKED_ITEMS_ADDON_ID, "addonAction": "call_tool",
                    "addonTool": "archive_task", "addonArgs": {"taskId": 7},
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    cx.run_until_parked();
    let host = shown_host(cx, &app, LINKED_ITEMS_ADDON_ID).expect("started for the call");
    cx.update(|cx| host.update(cx, |host, cx| host.page_loaded_for_test(cx)));
    cx.run_until_parked();
    let answer = reply.await.expect("call answer").panel;
    assert!(answer.ok, "{:?}", answer.error);
    assert_eq!(answer.addon_result, Some(json!({"archived": 7})));
}

#[gpui_kit::test]
fn saved_layouts_naming_the_reserved_ids_restore_to_the_registered_panels(cx: &mut TestAppContext) {
    let _staged = stage();
    let dir = tempfile::TempDir::new().expect("layout dir");
    let path = dir.path().join("thread-panels.json");
    let (window, app) = mount(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            for id in RESERVED_PANEL_IDS {
                app.add_right_panel_tab(RightPanelTab::Addon(id.to_owned()), cx);
            }
            app.save_thread_panels_for_test(cx);
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let saved = std::fs::read_to_string(&path).expect("saved layout");
    for id in ["api-addon", "mcp-addon", "linked-items-addon"] {
        assert!(saved.contains(id), "{id} is saved by its id: {saved}");
    }

    // After a restart with every id registered, the same tabs open the registered panels.
    let (window, restarted) = mount_two_thread_app(cx);
    cx.update(|cx| {
        restarted.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    let urls: Vec<(String, String)> = RESERVED_PANEL_IDS
        .iter()
        .map(|id| ((*id).to_owned(), format!("https://{id}.orbit.test/")))
        .collect();
    apply_profile(
        cx,
        &restarted,
        window,
        2,
        Value::Array(urls.iter().map(|(id, url)| row(id, url)).collect()),
    );
    let tabs = cx.read(|cx| restarted.read(cx).right_panel_tabs().tabs().to_vec());
    for (id, url) in &urls {
        let surface = tabs
            .iter()
            .find(|surface| {
                matches!(surface, PanelSurface::Kind(tab)
                    if crate::panels::surface_addon_id(tab) == Some(id.as_str()))
            })
            .unwrap_or_else(|| panic!("{id} restored: {tabs:?}"))
            .clone();
        cx.update(|cx| {
            restarted.update(cx, |app, cx| app.select_right_panel_surface(surface, cx));
        });
        render_frames(cx, window);
        let host = shown_host(cx, &restarted, id).unwrap_or_else(|| panic!("{id} mounted"));
        assert!(resting(cx, &host).starts_with(url.as_str()), "{id}");
    }
}
