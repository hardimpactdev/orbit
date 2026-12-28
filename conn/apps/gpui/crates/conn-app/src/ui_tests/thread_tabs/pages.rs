//! What happens to the pages behind shared tabs: who drives them, what they may start, and what a
//! restart, another profile or a lost answer leaves of them.

use conn_contract::PreviewAutomationOperation;
use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};

use super::*;
use crate::panels::web_host_bridge::HostPanelAction;
use crate::panels::web_panel::{TestPanelPages, WebPanelEvent, WebPanelHost};
use crate::preview_host::tests::FakeServer;
use crate::preview_host::{EnvConnection, panel_tab_id};

const PULLS: &str = crate::panels::addons::PULL_REQUEST_ADDON_ID;

/// `mac` hosts its tabs for the agents of the shared thread's server.
fn host_for_agents(cx: &mut TestAppContext, mac: &Mac) -> Arc<FakeServer> {
    cx.executor().allow_parking();
    let server = Arc::new(FakeServer::default());
    let link = EnvConnection {
        environment: NICK.to_owned(),
        api: server.clone(),
        connection: None,
        connected: true,
    };
    mac.update(cx, |app, cx| app.set_preview_envs_for_test(vec![link], cx));
    server
}

/// The server's record of `mac`'s tab `id`, once it has one.
fn record_of(cx: &mut TestAppContext, mac: &Mac, id: BrowserTabId) -> String {
    let mut record = None;
    wait_for(cx, "record", |cx| {
        let hosted = cx.read(|cx| mac.app.read(cx).preview_hosted_for_test());
        record = hosted
            .into_iter()
            .find(|(tab, _)| *tab == id)
            .and_then(|(_, r)| r);
        record.is_some()
    });
    record.expect("a record")
}

fn hosted(cx: &mut TestAppContext, mac: &Mac) -> Vec<BrowserTabId> {
    let hosted = cx.read(|cx| mac.app.read(cx).preview_hosted_for_test());
    hosted.into_iter().map(|(id, _)| id).collect()
}

/// Ends the host's streams before the test does: its scheduler refuses late wakeups.
fn stop_hosting(cx: &mut TestAppContext, mac: &Mac, server: &FakeServer) {
    mac.update(cx, |app, cx| app.set_preview_envs_for_test(Vec::new(), cx));
    wait_for(cx, "end of the streams", |_| server.live_streams() == 0);
}

fn addon_page(
    cx: &mut TestAppContext,
    mac: &Mac,
    owner: &PanelOwner,
    id: &str,
) -> Entity<WebPanelHost> {
    let page = cx.read(|cx| {
        let panel = mac.app.read(cx).right_panel_for_test().read(cx);
        panel.owner_addon_host_for_test(owner, id)
    });
    page.expect("the add-on is mounted")
}

fn addon(id: &str) -> PanelSurface {
    PanelSurface::Kind(RightPanelTab::Addon(id.to_owned()))
}

fn terminal(cx: &mut TestAppContext, mac: &Mac) -> (TerminalStart, bool) {
    cx.read(|cx| {
        let panel = mac.app.read(cx).right_panel_for_test().read(cx);
        let terminal = panel.terminal_entity().read(cx);
        let local = terminal
            .sessions_for_test()
            .iter()
            .any(|(_, kind)| *kind == "local");
        (terminal.target_for_test().start, local)
    })
}

fn type_url(cx: &mut TestAppContext, mac: &Mac, id: BrowserTabId, url: &str) {
    let page = mac.page(cx, id);
    cx.update(|cx| page.update(cx, |page, cx| page.navigate(url, cx)));
}

/// An agent closes one of two browser tabs at one address: that one goes on both Macs and stays
/// gone, whether the thread shows or not. A page with typed text stays on the Mac that has it.
#[gpui_kit::test]
fn an_agents_close_reaches_both_macs(cx: &mut TestAppContext) {
    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let server = host_for_agents(cx, &nick);
    let kept = share_a_page(cx, &nick, &studio, TRAPKAST);
    let first = nick.browser(cx, &owner, &kept);
    let mut open = || {
        nick.pick(cx, "right-panel-add-Browser");
        let id = nick.active_browser(cx);
        type_url(cx, &nick, id, TRAPKAST);
        id
    };
    let twins = [open(), open(), open()];
    settle(cx);
    studio.hear(cx);
    assert_eq!(studio.tabs(cx, &owner).len(), 4);

    let other = PanelOwner::new("studio", THREAD);
    for (twin, shown) in [(twins[0], true), (twins[1], false)] {
        let record = record_of(cx, &nick, twin);
        nick.update(cx, |app, cx| {
            if !shown {
                app.clear_thread_for_test(cx);
            }
            app.close_panel_record(&other, &record, cx);
        });
        assert!(nick.tabs(cx, &owner).contains(&PanelSurface::Browser(twin)));
        nick.update(cx, |app, cx| app.close_panel_record(&owner, &record, cx));
        assert!(!nick.tabs(cx, &owner).contains(&PanelSurface::Browser(twin)));
        settle(cx);
        studio.hear(cx);
        assert_eq!(studio.shared(cx, &owner), nick.shared(cx, &owner));
        nick.hear(cx);
        assert_eq!(
            nick.shared(cx, &owner).tabs.len(),
            if shown { 3 } else { 2 }
        );
    }

    let form = nick.page(cx, twins[2]);
    cx.update(|cx| form.update(cx, |form, _| form.type_text_for_test()));
    let record = record_of(cx, &nick, twins[2]);
    nick.update(cx, |app, cx| app.close_panel_record(&owner, &record, cx));
    settle(cx);
    studio.hear(cx);
    nick.hear(cx);
    let ids: Vec<_> = studio
        .shared(cx, &owner)
        .tabs
        .into_iter()
        .map(|tab| tab.id)
        .collect();
    assert_eq!(ids, [kept]);
    assert_eq!(nick.tabs(cx, &owner).len(), 2, "the form is still here");
    assert_eq!(nick.page(cx, twins[2]).entity_id(), form.entity_id());
    assert_eq!(hosted(cx, &nick), [first], "but no longer the agents'");
    stop_hosting(cx, &nick, &server);
}

/// Another Mac selecting a Terminal tab that this Mac already had starts no shell, nor does a
/// restart. Only asking for the terminal here does.
#[gpui_kit::test]
fn another_macs_selection_starts_no_terminal(cx: &mut TestAppContext) {
    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    // An agent prepared Terminal, then Files, for a thread studio does not show.
    for panel in ["terminal", "files"] {
        let request = json!({
            "requestId": panel, "threadId": THREAD, "panel": panel, "focusWindow": false,
        });
        assert!(agent_asks(cx, &studio, request).ok);
    }
    settle(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    nick.hear(cx);
    let surface = PanelSurface::Kind(RightPanelTab::Terminal);
    nick.update(cx, |app, cx| {
        app.select_right_panel_surface(surface.clone(), cx)
    });
    settle(cx);
    studio.hear(cx);
    render_frames(cx, studio.window);
    let active = cx.read(|cx| studio.app.read(cx).right_panel_tabs().active().cloned());
    assert_eq!(active.as_ref(), Some(&surface));
    assert_eq!(terminal(cx, &studio), (TerminalStart::Join, false));

    let folder = tempfile::tempdir().expect("a folder");
    let studio = studio.restart(cx, folder.path());
    assert_eq!(studio.tabs(cx, &owner).len(), 2);
    assert_eq!(
        terminal(cx, &studio),
        (TerminalStart::Join, false),
        "a restart asks for nothing"
    );
    studio.update(cx, |app, cx| app.select_right_panel_surface(surface, cx));
    let asked = |start| matches!(start, TerminalStart::Asked(_));
    assert!(asked(terminal(cx, &studio).0), "the user does");

    // A drawer that a restart leaves open asks for nothing either, with or without a tab.
    nick.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.close_right_panel_tab(&PanelSurface::Kind(RightPanelTab::Terminal), cx);
        app.set_drawer_and_width_for_test(true, 500.0);
        app.save_thread_panels_for_test(cx);
    });
    let nick = nick.restart(cx, folder.path());
    assert!(cx.read(|cx| nick.app.read(cx).right_panel_state_for_test().1));
    assert_eq!(terminal(cx, &nick), (TerminalStart::Join, false));
}

/// The same thread and add-on in two profiles have two pages. Neither sees where the other went,
/// and each finds its own again, typed text and all.
#[gpui_kit::test]
fn each_profile_keeps_its_addon_pages(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    nick.pick(cx, "right-panel-add-addon.radar");
    let mine = addon_page(cx, &nick, &owner, RADAR);
    let input = |typed| conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed };
    cx.update(|cx| {
        mine.update(cx, |page, cx| {
            page.surface_event_for_test(&input(true), cx);
            page.address_changed_for_test("https://radar.test/app/private", cx);
        });
    });
    settle(cx);
    let key = |cx: &mut TestAppContext, page: &Entity<WebPanelHost>| {
        cx.read(|cx| page.read(cx).owner_panel_key().to_owned())
    };

    nick.read(cx, nick.settings(8));
    nick.pick(cx, "right-panel-add-addon.radar");
    let theirs = addon_page(cx, &nick, &owner, RADAR);
    assert_ne!(theirs.entity_id(), mine.entity_id());
    assert_ne!(
        key(cx, &theirs),
        key(cx, &mine),
        "the panel service keeps them apart too"
    );
    let at = |cx: &mut TestAppContext, page: &Entity<WebPanelHost>| {
        cx.read(|cx| {
            (
                page.read(cx).current_url(),
                page.read(cx).has_unsaved_work(),
            )
        })
    };
    assert_eq!(
        at(cx, &theirs),
        ("https://radar.test/app/".to_owned(), false)
    );
    cx.update(|cx| {
        theirs.update(cx, |page, cx| {
            page.surface_event_for_test(&input(false), cx)
        })
    });
    settle(cx);
    let stored = hub.thread(8, &owner).expect("shared");
    assert_eq!(stored.tabs[0].destination, None, "it went nowhere yet");

    nick.hear(cx);
    let back = addon_page(cx, &nick, &owner, RADAR);
    assert_eq!(back.entity_id(), mine.entity_id());
    assert_eq!(
        at(cx, &back),
        ("https://radar.test/app/private".to_owned(), true)
    );
    settle(cx);
    let stored = hub.thread(7, &owner).expect("shared");
    assert_eq!(stored.tabs[0].destination, Destination::route("/private"));
    // Parked while another profile is bound, a page is just as safe. What it still does then is
    // not for that profile's tabs, and neither is where another Mac takes this one's.
    nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
    studio.hear(cx);
    studio.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.add_right_panel_tab(RightPanelTab::PullRequests, cx);
        let link = "https://github.com/acme/app/pull/7".to_owned();
        app.open_pull_request_detail(None, "acme/app".to_owned(), 7, link, cx);
    });
    settle(cx);
    nick.hear(cx);
    nick.read(cx, nick.settings(8));
    let before = nick.shared(cx, &owner);
    cx.update(|cx| {
        mine.update(cx, |_, cx| {
            cx.emit(WebPanelEvent::OpenTab {
                url: TRAPKAST.to_owned(),
                background: false,
            });
            cx.emit(WebPanelEvent::HostAction(
                HostPanelAction::OpenPullRequestsInbox,
            ));
        });
    });
    settle(cx);
    assert_eq!(nick.shared(cx, &owner), before);
    nick.hear(cx);
    let place = nick.shared(cx, &owner).tabs[1].destination.clone();
    assert_eq!(
        place,
        Destination::pull_request("github.com", "acme/app", 7)
    );
    nick.update(cx, |app, cx| app.select_thread(THREAD, cx));
    assert_eq!(
        addon_page(cx, &nick, &owner, RADAR).entity_id(),
        mine.entity_id()
    );
    let queued = cx.read(|cx| {
        let panel = nick.app.read(cx).right_panel_for_test().read(cx);
        panel
            .owner_addon_host_for_test(&owner, PULLS)
            .map(|page| page.read(cx).invoked_tools_for_test().to_vec())
    });
    assert_eq!(
        queued,
        Some(vec!["open_pull_request".to_owned()]),
        "it goes there now"
    );
}

/// Both Macs use one page, and its title changes on one of them. The other's strip follows, keeps
/// that title through reads and saves, and says nothing until its own title really changes.
#[gpui_kit::test]
fn a_title_alone_travels_and_never_echoes(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let id = share_a_page(cx, &nick, &studio, TRAPKAST);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let theirs = studio.browser(cx, &owner, &id);
    let mine = nick.browser(cx, &owner, &id);
    let (here, there) = (nick.page(cx, mine), studio.page(cx, theirs));
    cx.update(|cx| {
        there.update(cx, |page, cx| {
            page.title_changed_for_test("Inbox (1)", cx);
            page.click_for_test(cx);
        });
    });
    let later = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
    };
    let strip = |mac: &Mac, cx: &mut TestAppContext| {
        cx.read(|cx| mac.app.read(cx).strip_titles_for_test(cx))
    };
    let saved = |mac: &Mac, cx: &mut TestAppContext| {
        let title = mac
            .shared(cx, &owner)
            .tab(&id)
            .and_then(|tab| tab.title.clone());
        title.map(String::from).expect("a title")
    };
    later(cx);
    nick.hear(cx);
    cx.update(|cx| here.update(cx, |page, cx| page.title_changed_for_test("Inbox (3)", cx)));
    later(cx);
    studio.hear(cx);
    assert_eq!(strip(&studio, cx), ["Inbox (3)"]);
    assert_eq!(saved(&studio, cx), "Inbox (3)");

    let writes = hub.writes();
    for _ in 0..3 {
        for mac in [&nick, &studio] {
            mac.hear(cx);
            mac.update(cx, |app, cx| app.save_thread_panels_for_test(cx));
        }
        later(cx);
    }
    assert_eq!(hub.writes(), writes, "no title comes back");
    studio.pick(cx, "right-panel-add-Files");
    settle(cx);
    nick.hear(cx);
    assert_eq!(hub.writes(), writes + 1);
    assert_eq!(strip(&nick, cx), ["Inbox (3)"]);

    cx.update(|cx| there.update(cx, |page, cx| page.title_changed_for_test("Inbox (4)", cx)));
    later(cx);
    nick.hear(cx);
    assert_eq!(
        [strip(&nick, cx), strip(&studio, cx)],
        [["Inbox (4)"], ["Inbox (4)"]]
    );
    assert_eq!(saved(&nick, cx), "Inbox (4)");
}

/// A page that answers every tool call.
struct AnsweringPage;

impl Cdp for AnsweringPage {
    fn send(&self, method: &str, params: Value) -> CdpFuture {
        let script = params["expression"].as_str().unwrap_or_default();
        let answer = match method {
            "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "frame"}}}),
            "Page.createIsolatedWorld" => json!({"executionContextId": 7}),
            "Page.getLayoutMetrics" => json!({
                "cssLayoutViewport": {"clientWidth": 800, "clientHeight": 600},
            }),
            // The driver's own script is there, and no field holds a secret.
            "Runtime.evaluate" if script == "!!globalThis.__connInjected" => {
                json!({"result": {"value": true}})
            }
            "Runtime.evaluate" if params.get("contextId").is_some() => {
                json!({"result": {"value": []}})
            }
            "Runtime.evaluate" if script.contains("__connCredentialLocked") => {
                json!({"result": {"value": false}})
            }
            _ => json!({"result": {"value": {"ok": true}}}),
        };
        Box::pin(async { Ok(answer) })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

/// The Pull requests tab goes to a pull request and back to its inbox on both Macs, moved by the
/// page's own controls and by an agent in a thread that does not show.
#[gpui_kit::test]
fn the_pull_requests_tab_follows_both_ways(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(AnsweringPage),
            loaded: true,
        });
    });
    nick.hear(cx);
    studio.hear(cx);
    nick.update(cx, |app, cx| {
        app.add_right_panel_tab(RightPanelTab::PullRequests, cx)
    });
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let calls = |cx: &mut TestAppContext, mac: &Mac| -> Vec<String> {
        let page = addon_page(cx, mac, &owner, PULLS);
        cx.read(|cx| page.read(cx).invoked_tools_for_test().to_vec())
    };
    // What the page reports for a click on an inbox row, and on Back.
    let click = |cx: &mut TestAppContext, number: Option<i64>| {
        let page = addon_page(cx, &nick, &owner, PULLS);
        let action = match number {
            Some(number) => HostPanelAction::OpenPullRequest {
                project_id: None,
                host: "github.com".to_owned(),
                repository: "acme/app".to_owned(),
                number,
                url: format!("https://github.com/acme/app/pull/{number}"),
            },
            None => HostPanelAction::OpenPullRequestsInbox,
        };
        cx.update(|cx| page.update(cx, |_, cx| cx.emit(WebPanelEvent::HostAction(action))));
        settle(cx);
        studio.hear(cx);
    };
    let place = |cx: &mut TestAppContext, mac: &Mac| {
        let shared = mac.shared(cx, &owner);
        let tab = shared
            .tabs
            .iter()
            .find(|tab| tab.kind.name() == "pull-requests");
        tab.expect("the tab").destination.clone()
    };
    let pull = |number| Destination::pull_request("github.com", "acme/app", number);
    let before = calls(cx, &nick);
    click(cx, Some(7));
    assert_eq!([place(cx, &nick), place(cx, &studio)], [pull(7), pull(7)]);
    assert_eq!(
        calls(cx, &studio).last().map(String::as_str),
        Some("open_pull_request")
    );
    click(cx, None);
    assert_eq!([place(cx, &nick), place(cx, &studio)], [None, None]);
    assert_eq!(
        calls(cx, &studio).last().map(String::as_str),
        Some("open_inbox")
    );
    assert_eq!(
        calls(cx, &nick),
        before,
        "a page is not sent where it already is"
    );

    // Studio looks elsewhere while nick opens one and goes back: only the last counts.
    studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
    let seen = calls(cx, &studio);
    click(cx, Some(8));
    click(cx, None);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let after = calls(cx, &studio);
    assert!(
        !after[seen.len()..].contains(&"open_pull_request".to_owned()),
        "{after:?}"
    );

    // A pull request that arrives while the panel is closed is not lost with the thread.
    studio.update(cx, |app, cx| app.toggle_right_panel(cx));
    click(cx, Some(8));
    studio.update(cx, |app, cx| {
        app.select_thread(OTHER, cx);
        app.select_thread(THREAD, cx);
    });
    let seen = calls(cx, &studio);
    assert_ne!(
        seen.last().map(String::as_str),
        Some("open_pull_request"),
        "not shown yet"
    );
    studio.update(cx, |app, cx| app.toggle_right_panel(cx));
    let after = calls(cx, &studio);
    assert_eq!(after[seen.len()..], ["open_pull_request"]);

    // An agent opens one by its address, in a thread studio does not show.
    studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
    let args = json!({
        "repository": "acme/app", "number": 9, "url": "https://github.com/acme/app/pull/9",
    });
    let request = json!({
        "requestId": "agent-pr", "threadId": THREAD, "panel": "addon", "addonId": PULLS,
        "addonAction": "call_tool", "addonTool": "open_pull_request", "addonArgs": args,
        "focusWindow": false,
    });
    let reply = agent_asks(cx, &studio, request);
    assert!(reply.ok, "{:?}", reply.error);
    settle(cx);
    nick.hear(cx);
    assert_eq!([place(cx, &nick), place(cx, &studio)], [pull(9), pull(9)]);
    assert_eq!(
        calls(cx, &nick).last().map(String::as_str),
        Some("open_pull_request")
    );
    assert_eq!(studio.selected_thread(cx).as_deref(), Some(OTHER));
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// An agent moves an add-on nobody touched, through its desktop tab. The other Mac goes there too,
/// and what its own copy does on loading does not come back.
#[gpui_kit::test]
fn an_agents_route_in_an_addon_is_shared(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let server = host_for_agents(cx, &nick);
    nick.hear(cx);
    studio.hear(cx);
    nick.pick(cx, "right-panel-add-addon.radar");
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.select_right_panel_surface(addon(RADAR), cx);
    });
    let tab = panel_tab_id(&owner, RADAR);
    let record = record_of(cx, &nick, tab);
    let page = addon_page(cx, &nick, &owner, RADAR);
    let theirs = addon_page(cx, &studio, &owner, RADAR);
    for (route, shown) in [("/runs", true), ("/runs?view=failed", false)] {
        if !shown {
            nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
        }
        let handles = cx.read(|cx| nick.app.read(cx).preview_handles_for_test());
        handles
            .get_or_create(tab)
            .set_scripted_page(Some(Arc::new(AnsweringPage)));
        let answered = server.agent_answers().len();
        wait_for(cx, "request stream", |_| server.live_streams() == 1);
        server.agent_asks(
            &record,
            PreviewAutomationOperation::Press,
            json!({"key": "Enter"}),
        );
        wait_for(cx, "answer", |_| server.agent_answers().len() > answered);
        assert!(server.agent_answers()[answered], "the agent's key went in");
        cx.run_until_parked();
        let address = format!("https://radar.test/app{route}");
        cx.update(|cx| page.update(cx, |page, cx| page.address_changed_for_test(&address, cx)));
        settle(cx);
        studio.hear(cx);
        let place = studio.shared(cx, &owner).tabs[0].destination.clone();
        assert_eq!(place, Destination::route(route));
        let there = cx.read(|cx| theirs.read(cx).page_url_for_test(cx));
        assert_eq!(there, address);
    }
    let writes = hub.writes();
    cx.update(|cx| {
        theirs.update(cx, |page, cx| {
            page.address_changed_for_test("https://radar.test/app/sign-in", cx);
        });
    });
    settle(cx);
    assert_eq!(hub.writes(), writes);
    stop_hosting(cx, &nick, &server);
}

/// A form that stayed behind goes with a restart, and the tab then is where the other Mac took it:
/// also when it came back to the form's own page meanwhile, and in both browsers.
#[gpui_kit::test]
fn a_restart_goes_where_the_tab_went(cx: &mut TestAppContext) {
    const NEXT: &str = "https://trapkast.test/next";
    const LAST: &str = "https://trapkast.test/last";
    for declarative in [false, true] {
        let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
        for moves in [&[NEXT][..], &[NEXT, LAST], &[NEXT, TRAPKAST]] {
            let (hub, nick, studio) = two_macs(cx);
            let owner = thread();
            let id = share_a_page(cx, &nick, &studio, TRAPKAST);
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            let theirs = studio.browser(cx, &owner, &id);
            let form = studio.page(cx, theirs);
            cx.update(|cx| form.update(cx, |form, _| form.type_text_for_test()));
            let mine = nick.browser(cx, &owner, &id);
            for place in moves {
                type_url(cx, &nick, mine, place);
                settle(cx);
                studio.hear(cx);
                assert_eq!(studio.page(cx, theirs).entity_id(), form.entity_id());
                let shows = studio.address(cx, theirs);
                assert_eq!(shows.as_deref(), Some(TRAPKAST), "the form stays");
            }

            let folder = tempfile::tempdir().expect("a folder");
            let studio = studio.restart(cx, folder.path());
            let writes = hub.writes();
            let last = moves.last().copied().expect("a move");
            for _ in 0..2 {
                let theirs = studio.browser(cx, &owner, &id);
                let page = studio.page(cx, theirs);
                let at = cx.read(|cx| page.read(cx).target_url().to_owned());
                assert_eq!(at, last, "{moves:?}, declarative: {declarative}");
                studio.hear(cx);
                settle(cx);
            }
            assert_eq!(hub.writes(), writes);
            assert_eq!(studio.shared(cx, &owner).tabs[0].destination, url(last));
        }
    }
}

/// A page that only followed and then went to a sign-in screen by itself comes back where its tab
/// is, not on that screen, in both browsers and also in a thread that does not show.
#[gpui_kit::test]
fn a_restart_leaves_a_pages_own_detour(cx: &mut TestAppContext) {
    const DETOUR: &str = "https://sign-in.test/";
    for declarative in [false, true] {
        let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
        for shown in [THREAD, OTHER] {
            let (hub, nick, studio) = two_macs(cx);
            let owner = thread();
            let id = share_a_page(cx, &nick, &studio, TRAPKAST);
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            let theirs = studio.browser(cx, &owner, &id);
            let page = studio.page(cx, theirs);
            cx.update(|cx| page.update(cx, |page, cx| page.address_changed_for_test(DETOUR, cx)));
            settle(cx);
            assert_eq!(studio.address(cx, theirs).as_deref(), Some(DETOUR));
            studio.update(cx, |app, cx| app.select_thread(shown, cx));

            let folder = tempfile::tempdir().expect("a folder");
            let studio = studio.restart(cx, folder.path());
            let writes = hub.writes();
            studio.hear(cx);
            settle(cx);
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            let theirs = studio.browser(cx, &owner, &id);
            let page = studio.page(cx, theirs);
            let at = cx.read(|cx| page.read(cx).target_url().to_owned());
            assert_eq!(at, TRAPKAST, "{shown}, declarative: {declarative}");
            assert_eq!(hub.writes(), writes);
        }
    }
}

/// After a restart into an empty workspace, a new browser tab is empty: it takes no page that
/// waits for a thread of another profile.
#[gpui_kit::test]
fn a_new_browser_takes_no_other_profiles_page(cx: &mut TestAppContext) {
    let (hub, nick, _studio) = two_macs(cx);
    nick.hear(cx);
    nick.pick(cx, "right-panel-add-Browser");
    let id = nick.active_browser(cx);
    type_url(cx, &nick, id, TRAPKAST);
    settle(cx);
    nick.read(cx, nick.settings(8));
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join("thread-panels.json");
    nick.update(cx, |app, cx| {
        app.save_thread_panels_as_for_test(path.clone(), cx);
    });
    let (window, app) = mount_app(cx);
    let mut again = Mac::new(window, app, &hub);
    again.on_nick = true;
    again.update(cx, |app, cx| app.clear_thread_for_test(cx));
    again.start(cx, Some(path), None);
    assert_eq!(again.selected_thread(cx), None);
    again.pick(cx, "right-panel-add-Browser");
    let new = again.active_browser(cx);
    assert_eq!(again.address(cx, new), None);
}

/// With no thread or draft on screen, a page's links open beside it, in front or behind. A page
/// whose tab closed, or whose profile is not bound, opens nothing.
#[gpui_kit::test]
fn links_open_without_a_thread(cx: &mut TestAppContext) {
    let (_hub, nick, _studio) = two_macs(cx);
    nick.hear(cx);
    nick.pick(cx, "right-panel-add-Browser");
    let of_seven = nick.active_browser(cx);
    let ask = |cx: &mut TestAppContext, from: BrowserTabId, url: &str, background: bool| {
        let panel = cx.read(|cx| nick.app.read(cx).right_panel_for_test().clone());
        let event = crate::panels::RightPanelEvent::OpenBrowserTab {
            url: url.to_owned(),
            background,
            from: Some(from),
        };
        cx.update(|cx| panel.update(cx, |_, cx| cx.emit(event)));
        render_frames(cx, nick.window);
    };
    let open = |cx: &mut TestAppContext| -> Vec<BrowserTabId> {
        cx.read(|cx| nick.app.read(cx).right_panel_tabs().browser_ids().collect())
    };
    nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
    assert!(open(cx).is_empty());
    nick.pick(cx, "right-panel-add-Browser");
    let opener = nick.active_browser(cx);
    ask(cx, opener, "https://behind.test/", true);
    assert_eq!(nick.active_browser(cx), opener, "it opened behind");
    ask(cx, opener, "https://front.test/", false);
    let tabs = open(cx);
    assert_eq!(tabs.len(), 3);
    assert_eq!(nick.active_browser(cx), tabs[2]);
    let at = |cx: &mut TestAppContext, id| nick.address(cx, id);
    assert_eq!(at(cx, tabs[1]).as_deref(), Some("https://behind.test/"));
    assert_eq!(at(cx, tabs[2]).as_deref(), Some("https://front.test/"));

    nick.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Browser(tabs[1]), cx);
    });
    ask(cx, tabs[1], "https://closed.test/", false);
    assert_eq!(open(cx), [tabs[0], tabs[2]]);

    // Another profile binds: these tabs are no profile's and stay, and that profile's new tabs
    // share no id with them.
    nick.read(cx, nick.settings(8));
    assert_eq!(open(cx), [tabs[0], tabs[2]]);
    ask(cx, of_seven, "https://other-profile.test/", false);
    assert_eq!(open(cx), [tabs[0], tabs[2]]);
    ask(cx, opener, "https://again.test/", true);
    let tabs = open(cx);
    assert_eq!(tabs.len(), 3);
    nick.update(cx, |app, cx| app.select_thread(THREAD, cx));
    nick.pick(cx, "right-panel-add-Browser");
    let of_eight = nick.active_browser(cx);
    assert!(of_eight != of_seven && !tabs.contains(&of_eight));
    ask(cx, of_seven, "https://other-profile.test/", false);
    assert_eq!(open(cx), [of_eight]);
}

/// The page add-on Radar shows now, thread or none.
fn live_radar(cx: &mut TestAppContext, mac: &Mac) -> Option<Entity<WebPanelHost>> {
    render_frames(cx, mac.window);
    cx.read(|cx| {
        let panel = mac.app.read(cx).right_panel_for_test().read(cx);
        panel.addon_host_for_test(RADAR)
    })
}

/// Has `page` ask for a tab at `url`, and says whether one opened.
fn page_opens_a_tab(
    cx: &mut TestAppContext,
    mac: &Mac,
    page: &Entity<WebPanelHost>,
    url: &str,
) -> bool {
    let open = |cx: &mut TestAppContext| {
        cx.read(|cx| mac.app.read(cx).right_panel_tabs().browser_ids().count())
    };
    let before = open(cx);
    let (url, background) = (url.to_owned(), true);
    cx.update(|cx| {
        page.update(cx, |_, cx| {
            cx.emit(WebPanelEvent::OpenTab { url, background })
        })
    });
    render_frames(cx, mac.window);
    open(cx) != before
}

/// With no thread on screen, one add-on's tab stays when the profile changes, and its page does
/// not: each profile's page comes from its own registration and speaks to its own tabs only. The
/// other's is put away, typed text and all. This holds when both register it alike, too.
#[gpui_kit::test]
fn a_profile_shows_only_its_own_addon_pages_without_a_thread(cx: &mut TestAppContext) {
    const SEVENS: &str = "https://radar.test/app/";
    const EIGHTS: &str = "https://radar-eight.test/app/";
    for alike in [false, true] {
        let (hub, nick, _studio) = two_macs(cx);
        if !alike {
            let row = json!({
                "id": RADAR, "driver": "orbit", "name": "Radar", "url": EIGHTS,
                "needsProject": false, "capabilities": ["api.send"],
            });
            locked(&hub.radar).insert(8, vec![row]);
        }
        let of_eight = if alike { SEVENS } else { EIGHTS };
        let shows = |cx: &mut TestAppContext, page: &Entity<WebPanelHost>| {
            cx.read(|cx| {
                let page = page.read(cx);
                (page.current_url(), page.grants_for_test().len())
            })
        };
        nick.hear(cx);
        nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
        nick.pick(cx, "right-panel-add-Browser");
        let browser = nick.active_browser(cx);

        nick.read(cx, nick.settings(8));
        nick.pick(cx, "right-panel-add-addon.radar");
        let theirs = live_radar(cx, &nick).expect("mounted");
        let granted = usize::from(!alike);
        assert_eq!(shows(cx, &theirs), (of_eight.to_owned(), granted));
        let typed = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: true };
        cx.update(|cx| {
            theirs.update(cx, |page, cx| page.surface_event_for_test(&typed, cx));
        });

        nick.hear(cx);
        let mine = live_radar(cx, &nick).expect("mounted");
        assert_ne!(mine.entity_id(), theirs.entity_id());
        assert_eq!(shows(cx, &mine), (SEVENS.to_owned(), 0));
        assert!(!page_opens_a_tab(cx, &nick, &theirs, "https://eight.test/"));
        assert!(page_opens_a_tab(cx, &nick, &mine, "https://seven.test/"));
        cx.read(|cx| {
            let tabs = nick.app.read(cx).right_panel_tabs();
            assert_eq!(tabs.active(), Some(&addon(RADAR)), "the tab still shows");
            assert_eq!(tabs.browser_ids().next(), Some(browser));
        });

        nick.read(cx, nick.settings(8));
        let back = live_radar(cx, &nick).expect("mounted");
        assert_eq!(back.entity_id(), theirs.entity_id());
        assert!(cx.read(|cx| back.read(cx).has_unsaved_work()));
        assert!(!page_opens_a_tab(cx, &nick, &mine, "https://seven.test/"));
        assert!(page_opens_a_tab(cx, &nick, &back, "https://eight.test/"));

        // A page whose tab closed meanwhile does not come back, and one whose profile registers it
        // elsewhere by then is made anew. A profile without the add-on shows no page.
        nick.hear(cx);
        let moved = "https://radar.test/moved/";
        let row = json!({"id": RADAR, "driver": "orbit", "name": "Radar", "url": moved});
        locked(&hub.radar).insert(8, vec![row]);
        nick.read(cx, nick.settings(8));
        let fresh = live_radar(cx, &nick).expect("mounted");
        assert_eq!(shows(cx, &fresh), (moved.to_owned(), 0));
        locked(&hub.radar).insert(9, Vec::new());
        nick.read(cx, nick.settings(9));
        assert!(live_radar(cx, &nick).is_none());
        nick.update(cx, |app, cx| app.close_right_panel_tab(&addon(RADAR), cx));
        nick.read(cx, nick.settings(8));
        assert!(live_radar(cx, &nick).is_none());
        nick.pick(cx, "right-panel-add-addon.radar");
        let new = live_radar(cx, &nick).expect("mounted");
        assert_ne!(new.entity_id(), fresh.entity_id());
    }
}

/// With no thread on screen and one bridged add-on in both profiles, each profile has its own session
/// in the panel service, whether both register one address or two. Going back and forth attaches to
/// no other session and closes none, so what was typed stays where it was typed.
#[gpui_kit::test]
fn profiles_share_no_panel_session_without_a_thread(cx: &mut TestAppContext) {
    use conn_panel_browser::panel_service::ShellToService;
    use conn_panel_browser::panel_session::{AutoService, PanelSessions};

    for urls in [
        ["https://radar.test/app/", "https://radar.test/app/"],
        ["https://radar.test/app/", "https://radar-eight.test/app/"],
    ] {
        let service = AutoService::new();
        cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
        let (hub, nick, _studio) = two_macs(cx);
        for (profile, url) in [7, 8].into_iter().zip(urls) {
            let row = json!({
                "id": RADAR, "driver": "orbit", "name": "Radar", "url": url,
                "needsProject": false, "capabilities": ["api.send"],
            });
            locked(&hub.radar).insert(profile, vec![row]);
        }
        nick.hear(cx);
        nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
        nick.pick(cx, "right-panel-add-Browser");
        let browser = nick.active_browser(cx);
        nick.pick(cx, "right-panel-add-addon.radar");
        // The page that shows, loaded, with what identifies it to the service and to its scripts.
        let shown = |cx: &mut TestAppContext| {
            let page = live_radar(cx, &nick).expect("mounted");
            cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
            render_frames(cx, nick.window);
            let known = cx.read(|cx| {
                let page = page.read(cx);
                let session = page.session_id().expect("its session is open");
                let config = page.session_config_for_test(cx);
                let script = config.webmcp_console_prefix;
                (
                    session,
                    config.owner_panel_key,
                    script,
                    page.bridge_for_test(),
                )
            });
            (page, known)
        };
        let (mine, of_seven) = shown(cx);
        nick.read(cx, nick.settings(8));
        let (theirs, of_eight) = shown(cx);
        assert_ne!(of_seven.0, of_eight.0, "a session each");
        assert_ne!(of_seven.1, of_eight.1, "a key each");
        assert_ne!(of_seven.2, of_eight.2, "a page each");
        assert_ne!(of_seven.3, of_eight.3, "a bridge each");
        let typed = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: true };
        cx.update(|cx| {
            theirs.update(cx, |page, cx| page.surface_event_for_test(&typed, cx));
        });

        for (profile, page, known, holds) in
            [(7, &mine, &of_seven, false), (8, &theirs, &of_eight, true)]
        {
            nick.read(cx, nick.settings(profile));
            let now = live_radar(cx, &nick).expect("mounted");
            assert_eq!(now.entity_id(), page.entity_id());
            let (session, unsent) = cx.read(|cx| {
                let page = now.read(cx);
                (page.session_id(), page.has_unsent_text())
            });
            assert_eq!((session, unsent), (Some(known.0), holds), "{urls:?}");
            for known in [&of_seven, &of_eight] {
                let held = service.session(known.0).expect("its session lives");
                assert_eq!(held.config.owner_panel_key, known.1);
            }
            cx.read(|cx| {
                let tabs = nick.app.read(cx).right_panel_tabs();
                assert_eq!(tabs.active(), Some(&addon(RADAR)));
                assert_eq!(tabs.browser_ids().next(), Some(browser));
            });
        }
        let crossed = service.sent().into_iter().find(|command| {
            matches!(
                command,
                ShellToService::AttachSession { .. } | ShellToService::CloseSession { .. }
            )
        });
        assert!(crossed.is_none(), "{crossed:?}");
        assert!(page_opens_a_tab(cx, &nick, &theirs, "https://eight.test/"));
        assert!(!page_opens_a_tab(cx, &nick, &mine, "https://seven.test/"));
    }
}

/// Text typed into the Pull requests page here, and not sent, holds the page while another Mac goes
/// back to the inbox and on to other pull requests. The tab itself follows, and nothing goes back.
/// Once the text is sent, removed or left, the page goes where the tab is by then.
#[gpui_kit::test]
fn a_pull_request_draft_holds_its_page(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(AnsweringPage),
            loaded: true,
        });
    });
    nick.hear(cx);
    studio.hear(cx);
    nick.update(cx, |app, cx| {
        app.add_right_panel_tab(RightPanelTab::PullRequests, cx)
    });
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let says = |cx: &mut TestAppContext, mac: &Mac, action: HostPanelAction| {
        let page = addon_page(cx, mac, &owner, PULLS);
        cx.update(|cx| page.update(cx, |_, cx| cx.emit(WebPanelEvent::HostAction(action))));
        settle(cx);
    };
    let to = |number: Option<i64>| match number {
        Some(number) => HostPanelAction::OpenPullRequest {
            project_id: None,
            host: "github.com".to_owned(),
            repository: "acme/app".to_owned(),
            number,
            url: format!("https://github.com/acme/app/pull/{number}"),
        },
        None => HostPanelAction::OpenPullRequestsInbox,
    };
    let nick_goes = |cx: &mut TestAppContext, number: Option<i64>| {
        says(cx, &nick, to(number));
        studio.hear(cx);
        settle(cx);
        let there = number.and_then(|n| {
            let n = u64::try_from(n).expect("positive");
            Destination::pull_request("github.com", "acme/app", n)
        });
        for mac in [&nick, &studio] {
            assert_eq!(mac.shared(cx, &owner).tabs[0].destination, there);
        }
    };
    let calls = |cx: &mut TestAppContext| -> Vec<String> {
        let page = addon_page(cx, &studio, &owner, PULLS);
        cx.read(|cx| page.read(cx).invoked_tools_for_test().to_vec())
    };
    let types = |cx: &mut TestAppContext| {
        let typed = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: true };
        let page = addon_page(cx, &studio, &owner, PULLS);
        cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&typed, cx)));
    };
    let holds = |cx: &mut TestAppContext| {
        let page = addon_page(cx, &studio, &owner, PULLS);
        cx.read(|cx| page.read(cx).has_unsent_text())
    };
    let draft = |unsent| HostPanelAction::PullRequestDraft { unsent };
    nick_goes(cx, Some(7));
    assert_eq!(calls(cx), ["open_pull_request"]);
    let page = addon_page(cx, &studio, &owner, PULLS);

    // A page that never says anything holds its place too: keys were pressed in it.
    types(cx);
    let writes = hub.writes();
    nick_goes(cx, None);
    nick_goes(cx, Some(8));
    says(cx, &studio, draft(true));
    nick_goes(cx, Some(9));
    nick_goes(cx, None);
    assert_eq!(hub.writes(), writes + 4, "only nick wrote");
    // Neither does showing it again move it.
    studio.update(cx, |app, cx| {
        app.select_thread(OTHER, cx);
        app.select_thread(THREAD, cx);
    });
    studio.update(cx, |app, cx| app.toggle_right_panel(cx));
    studio.update(cx, |app, cx| app.toggle_right_panel(cx));
    assert_eq!(calls(cx), ["open_pull_request"], "it stays");
    assert!(holds(cx));
    let still = addon_page(cx, &studio, &owner, PULLS);
    assert_eq!(still.entity_id(), page.entity_id());

    // The comment was sent: only the last place counts.
    says(cx, &studio, draft(false));
    assert_eq!(calls(cx)[1..], ["open_inbox"]);
    nick_goes(cx, Some(8));
    assert_eq!(
        calls(cx)[2..],
        ["open_pull_request"],
        "a clean page follows"
    );

    // Text that goes with a reload holds nothing any more.
    types(cx);
    nick_goes(cx, None);
    cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
    settle(cx);
    assert_eq!(calls(cx)[3..], ["open_inbox"]);

    // The user leaves the text for another pull request: that is a move made here.
    nick_goes(cx, Some(8));
    types(cx);
    nick_goes(cx, None);
    says(cx, &studio, to(Some(5)));
    says(cx, &studio, draft(false));
    nick.hear(cx);
    let five = Destination::pull_request("github.com", "acme/app", 5);
    for mac in [&nick, &studio] {
        assert_eq!(mac.shared(cx, &owner).tabs[0].destination, five);
    }
    assert_eq!(calls(cx)[4..], ["open_pull_request"], "not sent back");
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// A profile's registrations read during an update handover still count once its tabs take over
/// afterwards, not those it had when it was last bound.
#[gpui_kit::test]
fn a_profile_read_during_a_handover_brings_its_registrations(cx: &mut TestAppContext) {
    let (hub, nick, _studio) = two_macs(cx);
    nick.hear(cx);
    nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
    nick.pick(cx, "right-panel-add-addon.radar");
    nick.read(cx, nick.settings(8));
    let moved = "https://radar.test/moved/";
    let row = json!({"id": RADAR, "driver": "orbit", "name": "Radar", "url": moved});
    locked(&hub.radar).insert(7, vec![row]);
    let handover = crate::handover::TestHandover::incoming();
    nick.hear(cx);
    drop(handover);
    nick.update(cx, |app, cx| app.resume_tab_sync_for_test(cx));
    let page = live_radar(cx, &nick).expect("mounted");
    assert_eq!(cx.read(|cx| page.read(cx).current_url()), moved);
}

/// A page with typed text outlives the cap on hidden pages. When it goes on by itself, the text is
/// gone and the tab follows; when the user went on from it, that is a move made here.
#[gpui_kit::test]
fn a_form_left_behind_ends_where_it_should(cx: &mut TestAppContext) {
    for by_the_user in [false, true] {
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        let id = share_a_page(cx, &nick, &studio, TRAPKAST);
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        let theirs = studio.browser(cx, &owner, &id);
        let form = studio.page(cx, theirs);
        cx.update(|cx| form.update(cx, |form, _| form.type_text_for_test()));
        let mine = nick.browser(cx, &owner, &id);
        type_url(cx, &nick, mine, "https://trapkast.test/next");
        settle(cx);
        studio.hear(cx);
        studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
        for page in 0..12 {
            studio.update(cx, |app, cx| {
                app.open_browser_tab(format!("https://trapkast.test/{page}"), false, cx);
            });
        }
        assert_eq!(studio.page(cx, theirs).entity_id(), form.entity_id());
        settle(cx);

        let writes = hub.writes();
        cx.update(|cx| {
            form.update(cx, |form, cx| {
                if by_the_user {
                    form.click_for_test(cx);
                }
                form.load_start_for_test(cx);
                if by_the_user {
                    form.address_changed_for_test("https://trapkast.test/sent", cx);
                }
            });
        });
        settle(cx);
        let place = studio.shared(cx, &owner).tabs[0].destination.clone();
        let at = studio.address(cx, theirs);
        if by_the_user {
            assert_eq!(place, url("https://trapkast.test/sent"));
            assert_eq!(hub.writes(), writes + 1);
        } else {
            assert_eq!(at.as_deref(), Some("https://trapkast.test/next"));
            assert_eq!(place, url("https://trapkast.test/next"));
            assert_eq!(hub.writes(), writes, "nothing stale goes back");
        }
    }
}

/// Tabs saved before they were shared keep their pages when they first are, in a thread that never
/// showed since. What is not safe stays here, and an empty tab stays empty.
#[gpui_kit::test]
fn tabs_from_before_sharing_bring_their_pages(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let secret = format!("https://trapkast.test/?token={MARKER}");
    let browser = |url: Option<&str>| match url {
        Some(url) => json!({"kind": "browser", "url": url}),
        None => json!({"kind": "browser"}),
    };
    // The app before this one saved the shared form without the pages' addresses, or with one its
    // page has left since.
    let named = |id: &str| json!({"id": id, "kind": "browser"});
    let left = json!({"id": "two", "kind": "browser", "destination": url("https://left.test/")});
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join("thread-panels.json");
    let saved = json!({
        "version": 1, "primaryEnvironment": NICK,
        "threads": [{
            "owner": {"environment": NICK, "thread": THREAD}, "open": true, "active": 0,
            "tabs": [
                browser(Some(TRAPKAST)), browser(Some(TRAPKAST)), browser(None),
                browser(Some(secret.as_str())),
            ],
            "shared": {
                "environmentId": NICK, "threadId": THREAD, "selected": "one",
                "tabs": [named("one"), left, named("three"), named("four")],
            },
        }, {
            "owner": {"environment": NICK, "thread": "older"},
            "tabs": [browser(Some("https://older.test/"))],
        }],
    });
    std::fs::write(&path, saved.to_string()).expect("written");
    let (window, app) = mount_app(cx);
    let mut upgraded = Mac::new(window, app, &hub);
    upgraded.on_nick = true;
    upgraded.start(cx, Some(path), None);
    drop(nick);
    upgraded.hear(cx);
    settle(cx);
    studio.hear(cx);
    let tabs = studio.shared(cx, &owner).tabs;
    let places: Vec<_> = tabs.iter().map(|tab| tab.destination.clone()).collect();
    assert_eq!(places, [url(TRAPKAST), url(TRAPKAST), None, None]);
    let addresses: Vec<_> = tabs
        .iter()
        .map(|tab| {
            let id = studio.browser(cx, &owner, &tab.id);
            studio.address(cx, id)
        })
        .collect();
    let page = Some(TRAPKAST.to_owned());
    assert_eq!(addresses, [page.clone(), page, None, None]);
    let older = studio.shared(cx, &PanelOwner::new(NICK, "older"));
    assert_eq!(older.tabs[0].destination, url("https://older.test/"));
    assert!(
        locked(&hub.patches)
            .iter()
            .all(|patch| !patch.contains(MARKER))
    );
    let fourth = upgraded.browser(cx, &owner, &tabs[3].id);
    assert_eq!(
        upgraded.address(cx, fourth),
        Some(secret),
        "it is still here"
    );
}

/// Both Macs show the thread. A page that opens on one shows on the other, which hosts it for
/// agents only once someone uses it there.
#[gpui_kit::test]
fn a_page_that_only_shows_is_not_hosted_twice(cx: &mut TestAppContext) {
    only_shows(cx, false);
}

/// The same with the browser the app ships.
#[gpui_kit::test]
fn a_declarative_page_that_only_shows_is_not_hosted_twice(cx: &mut TestAppContext) {
    only_shows(cx, true);
}

fn only_shows(cx: &mut TestAppContext, declarative: bool) {
    let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.add_right_panel_tab(RightPanelTab::Files, cx);
    });
    settle(cx);
    let server = host_for_agents(cx, &studio);
    let id = share_a_page(cx, &nick, &studio, TRAPKAST);
    let theirs = studio.browser(cx, &owner, &id);
    assert_eq!(studio.active_browser(cx), theirs, "studio shows it");
    let page = studio.page(cx, theirs);
    for _ in 0..3 {
        studio.hear(cx);
        studio.update(cx, |app, cx| app.save_thread_panels_for_test(cx));
        // The chat syncs, with the thread on screen and on the way back to it.
        studio.update(cx, |app, cx| {
            app.set_annotations_for_test("proj-mini", Vec::new(), cx)
        });
        studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(hosted(cx, &studio).is_empty() && server.registrations().is_empty());
    cx.update(|cx| page.update(cx, |page, cx| page.click_for_test(cx)));
    render_frames(cx, studio.window);
    assert_eq!(hosted(cx, &studio), [theirs]);
    let record = record_of(cx, &studio, theirs);
    // Its page is the one the user has, so an agent that names the tab reaches it at once.
    let handles = cx.read(|cx| studio.app.read(cx).preview_handles_for_test());
    let handle = cx.read(|cx| page.read(cx).host_handle());
    assert!(Arc::ptr_eq(&handles.get_or_create(theirs), &handle));
    handle.set_scripted_page(Some(Arc::new(AnsweringPage)));
    wait_for(cx, "request stream", |_| server.live_streams() == 1);
    server.agent_asks(
        &record,
        PreviewAutomationOperation::Press,
        json!({"key": "Enter"}),
    );
    wait_for(cx, "answer", |_| !server.agent_answers().is_empty());
    assert!(server.agent_answers()[0]);
    stop_hosting(cx, &studio, &server);
}

/// The Hub takes a new tab and its answer is lost. Closed or moved on offline, before or after a
/// restart, the tab stays closed or where it went, and another Mac's new tab stays.
#[gpui_kit::test]
fn a_lost_answer_brings_no_tab_back(cx: &mut TestAppContext) {
    for restart in [false, true] {
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        nick.hear(cx);
        studio.hear(cx);
        nick.link.drops_answer.store(true, Ordering::SeqCst);
        nick.pick(cx, "right-panel-add-Browser");
        let closed = nick.active_browser(cx);
        type_url(cx, &nick, closed, TRAPKAST);
        nick.pick(cx, "right-panel-add-Browser");
        let moved = nick.active_browser(cx);
        type_url(cx, &nick, moved, TRAPKAST);
        settle(cx);
        assert_eq!(hub.thread(7, &owner).expect("taken").tabs.len(), 2);
        assert!(!nick.link.online.load(Ordering::SeqCst), "nick never heard");

        type_url(cx, &nick, moved, "https://trapkast.test/later");
        nick.update(cx, |app, cx| {
            app.close_right_panel_tab(&PanelSurface::Browser(closed), cx);
        });
        settle(cx);
        studio.hear(cx);
        studio.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.add_right_panel_tab(RightPanelTab::Files, cx);
        });
        settle(cx);
        let folder = tempfile::tempdir().expect("a folder");
        let nick = if restart {
            nick.restart(cx, folder.path())
        } else {
            nick
        };
        nick.go_online(true);
        for _ in 0..3 {
            nick.hear(cx);
            settle(cx);
            studio.hear(cx);
            settle(cx);
        }
        let mine = nick.shared(cx, &owner);
        assert_eq!(studio.shared(cx, &owner), mine);
        let kinds: Vec<_> = mine.tabs.iter().map(|tab| tab.kind.name()).collect();
        assert_eq!(kinds, ["browser", "files"], "restart: {restart}");
        assert_eq!(mine.tabs[0].destination, url("https://trapkast.test/later"));
    }
}

/// While nick is away it opens a file, fails to share it, and closes it again. Studio opens the same
/// file at another line: that tab is studio's, and stays on both, line and all.
#[gpui_kit::test]
fn a_failed_open_closes_no_other_macs_file(cx: &mut TestAppContext) {
    for restart in [false, true] {
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        share_a_page(cx, &nick, &studio, TRAPKAST);
        let open_at = |mac: &Mac, cx: &mut TestAppContext, line| {
            let lines = conn_contract::source::SourceLines {
                start_line: line,
                end_line: line,
            };
            let location = conn_contract::source::SourceLocation {
                path: "notes.md".to_owned(),
                lines: Some(lines),
            };
            mac.update(cx, |app, cx| app.show_source_location(&location, cx));
            settle(cx);
        };
        let file = PanelSurface::File("notes.md".to_owned());
        nick.go_online(false);
        let writes = hub.writes();
        open_at(&nick, cx, 10);
        assert_eq!(hub.writes(), writes, "it never reached the Hub");
        nick.update(cx, |app, cx| app.close_right_panel_tab(&file, cx));
        settle(cx);
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        open_at(&studio, cx, 80);

        let folder = tempfile::tempdir().expect("a folder");
        let nick = if restart {
            nick.restart(cx, folder.path())
        } else {
            nick
        };
        nick.go_online(true);
        for _ in 0..3 {
            nick.hear(cx);
            studio.hear(cx);
            settle(cx);
        }
        for mac in [&nick, &studio] {
            assert!(mac.tabs(cx, &owner).contains(&file), "restart: {restart}");
            let shared = mac.shared(cx, &owner);
            let place = shared.tabs.iter().find_map(|tab| match &tab.destination {
                place @ Some(Destination::File { .. }) => place.clone(),
                _ => None,
            });
            assert_eq!(place, Destination::file("notes.md", Some(80)));
        }

        // The Hub takes the next open and its answer is lost: that one closes for good, even after
        // studio moved it to another line.
        nick.update(cx, |app, cx| {
            app.close_right_panel_tab(&file, cx);
        });
        settle(cx);
        studio.hear(cx);
        assert!(!studio.tabs(cx, &owner).contains(&file));
        nick.link.drops_answer.store(true, Ordering::SeqCst);
        open_at(&nick, cx, 10);
        assert!(!nick.link.online.load(Ordering::SeqCst));
        nick.update(cx, |app, cx| app.close_right_panel_tab(&file, cx));
        settle(cx);
        studio.hear(cx);
        assert!(studio.tabs(cx, &owner).contains(&file), "the Hub has it");
        open_at(&studio, cx, 80);
        nick.go_online(true);
        for _ in 0..3 {
            nick.hear(cx);
            settle(cx);
            studio.hear(cx);
        }
        for mac in [&nick, &studio] {
            assert!(!mac.tabs(cx, &owner).contains(&file));
        }
    }
}
