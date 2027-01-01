//! What happens to the pages behind shared tabs: who drives them, what they may start, and what a
//! restart, another profile or a lost answer leaves of them.

use conn_contract::PreviewAutomationOperation;
use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};

use super::*;
use crate::panels::web_host_bridge::HostPanelAction;
use crate::panels::web_panel::{TestPanelPages, WebPanelEvent, WebPanelHost};
use crate::preview_host::tests::FakeServer;
use crate::preview_host::{EnvConnection, panel_tab_id};

const ORBIT: &str = conn_state::MISSION_CONTROL_ADDON_ID;
const ORBIT_URL: &str = "https://mission-control.test/app";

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

/// Mission Control's page of thread `owner`.
pub(super) fn mission_control(
    cx: &mut TestAppContext,
    mac: &Mac,
    owner: &PanelOwner,
) -> Entity<WebPanelHost> {
    addon_page(cx, mac, owner, ORBIT)
}

/// Someone here goes to `route` in `page`, as a click and the page's own router do.
pub(super) fn goes(cx: &mut TestAppContext, page: &Entity<WebPanelHost>, route: &str) {
    let input = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: false };
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.surface_event_for_test(&input, cx);
            page.address_changed_for_test(&format!("{ORBIT_URL}{route}"), cx);
        });
    });
    settle(cx);
}

/// Text goes into `page` here, and is not sent.
fn types(cx: &mut TestAppContext, page: &Entity<WebPanelHost>) {
    let input = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: true };
    cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&input, cx)));
}

/// The route Mission Control's `page` is at or goes to next.
fn route_of(cx: &mut TestAppContext, page: &Entity<WebPanelHost>) -> String {
    let url = cx.read(|cx| page.read(cx).page_url_for_test(cx));
    url.trim_start_matches(ORBIT_URL).to_owned()
}

/// Where the Mission Control tab of thread `owner` is, as `mac` shares it.
fn place(cx: &mut TestAppContext, mac: &Mac, owner: &PanelOwner) -> Option<Destination> {
    let shared = mac.shared(cx, owner);
    let tab = shared
        .tabs
        .iter()
        .find(|tab| tab.kind.name() == "addon:orbit");
    tab.expect("the tab").destination.clone()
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
                page.read(cx).has_unsaved_work(cx),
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
        app.select_right_panel_surface(addon(ORBIT), cx);
    });
    let there = mission_control(cx, &studio, &owner);
    goes(cx, &there, "/#/pull-requests/app/7");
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
            let (answer, _) = crate::panels::web_panel::HostActionAnswer::channel();
            cx.emit(WebPanelEvent::OpenPullRequest {
                host: "github.com".to_owned(),
                repository: "acme/app".to_owned(),
                number: 8,
                answer,
            });
        });
    });
    settle(cx);
    assert_eq!(nick.shared(cx, &owner), before);
    nick.hear(cx);
    let seven = Destination::route("/#/pull-requests/app/7");
    assert_eq!(place(cx, &nick, &owner), seven);
    nick.update(cx, |app, cx| app.select_thread(THREAD, cx));
    assert_eq!(
        addon_page(cx, &nick, &owner, RADAR).entity_id(),
        mine.entity_id()
    );
    nick.update(cx, |app, cx| {
        app.select_right_panel_surface(addon(ORBIT), cx)
    });
    let page = mission_control(cx, &nick, &owner);
    assert_eq!(
        route_of(cx, &page),
        "/#/pull-requests/app/7",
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

/// Mission Control goes to a pull request and on to a task on both Macs, moved by a click in its page
/// and by an agent in a thread that does not show. A page that follows says nothing back.
#[gpui_kit::test]
fn mission_control_pr_open_follows_on_the_other_mac(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(MissionControlPage),
            loaded: true,
        });
    });
    nick.hear(cx);
    studio.hear(cx);
    nick.update(cx, |app, cx| {
        app.select_right_panel_surface(addon(ORBIT), cx)
    });
    settle(cx);
    let mine = mission_control(cx, &nick, &owner);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let theirs = mission_control(cx, &studio, &owner);
    for route in [
        "/#/pull-requests/app/7",
        "/#/tasks/42",
        "/#/pull-requests/lib/7",
    ] {
        goes(cx, &mine, route);
        let writes = hub.writes();
        studio.hear(cx);
        settle(cx);
        assert_eq!(route_of(cx, &theirs), route);
        assert_eq!(hub.writes(), writes, "nothing comes back");
        for mac in [&nick, &studio] {
            assert_eq!(place(cx, mac, &owner), Destination::route(route));
        }
    }

    // An agent opens one in a thread studio does not show, and studio stays where it is.
    cx.update(|cx| theirs.update(cx, |page, cx| page.page_loaded_for_test(cx)));
    studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
    let args = json!({"kind": "pull-request", "repository": "acme/app", "number": 9});
    let request = json!({
        "requestId": "agent-pr", "threadId": THREAD, "panel": "addon", "addonId": ORBIT,
        "addonAction": "call_tool", "addonTool": "orbit_inspect", "addonArgs": args,
        "focusWindow": false,
    });
    let reply = agent_asks(cx, &studio, request);
    assert!(reply.ok, "{:?}", reply.error);
    let route = "/#/pull-requests/app/9";
    cx.update(|cx| {
        theirs.update(cx, |page, cx| {
            page.address_changed_for_test(&format!("{ORBIT_URL}{route}"), cx);
        });
    });
    settle(cx);
    nick.hear(cx);
    assert_eq!(route_of(cx, &mine), route);
    assert_eq!(studio.selected_thread(cx).as_deref(), Some(OTHER));
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// Mission Control's page, which answers a pull request call as the contract says.
struct MissionControlPage;

impl Cdp for MissionControlPage {
    fn send(&self, method: &str, params: Value) -> CdpFuture {
        let script = params["expression"].as_str().unwrap_or_default();
        let call = script
            .rfind("})(")
            .map(|at| script[at + 3..].trim_end_matches(')'))
            .and_then(|args| serde_json::from_str::<Vec<Value>>(&format!("[{args}]")).ok());
        let Some([tool, args, ..]) = call.as_deref() else {
            return AnsweringPage.send(method, params);
        };
        assert_eq!(tool, "orbit_inspect");
        let answer = json!({
            "ok": true, "tab": "pull-requests", "kind": "pull-request", "host": "github.com",
            "repository": args["repository"], "number": args["number"],
        });
        Box::pin(async move { Ok(json!({"result": {"value": answer}})) })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

/// A profile that is bound while a pull request is on its way to another one's page gets nothing of
/// it: no tab, no failure. Back in the first profile, the pull request is where it was asked for.
#[gpui_kit::test]
fn mission_control_pr_open_stays_with_the_profile_that_asked(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (_hub, nick, _studio) = two_macs(cx);
    let owner = thread();
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(MissionControlPage),
            loaded: false,
        });
    });
    nick.hear(cx);
    let args = json!({"kind": "pull-request", "repository": "acme/app", "number": 7});
    let request = json!({
        "requestId": "agent-pr", "threadId": THREAD, "panel": "addon", "addonId": ORBIT,
        "addonAction": "call_tool", "addonTool": "orbit_inspect", "addonArgs": args,
        "focusWindow": false,
    });
    let mut reply = nick.update(cx, |app, cx| {
        app.dispatch_agent_panel_request_for_test(panel_request(request), Some(NICK), cx)
    });
    let page = mission_control(cx, &nick, &owner);
    nick.read(cx, nick.settings(8));
    cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
    settle(cx);
    let mut answer = None;
    wait_for(cx, "answer", |_| {
        answer = reply.try_recv().ok();
        answer.is_some()
    });
    let answer = answer.expect("an answer").panel;
    assert!(
        answer.ok,
        "it opened in its own profile: {:?}",
        answer.error
    );
    let failure = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let panel = nick.app.read(cx).right_panel_for_test().read(cx);
            panel.pull_request_failure_for_test()
        })
    };
    assert!(
        !nick.tabs(cx, &owner).contains(&addon(ORBIT)),
        "not in the other"
    );
    assert_eq!(failure(cx), None);
    nick.hear(cx);
    assert!(nick.tabs(cx, &owner).contains(&addon(ORBIT)));
    let back = mission_control(cx, &nick, &owner);
    assert_eq!(back.entity_id(), page.entity_id());
    assert_eq!(failure(cx), None);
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
        assert!(cx.read(|cx| back.read(cx).has_unsaved_work(cx)));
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
                (page.session_id(), page.has_unsaved_work(cx))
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

/// Text typed into Mission Control here, such as a comment on a pull request, holds its page while
/// another Mac goes on. The tab itself follows, and nothing goes back. Once the text is gone, the page
/// goes to the last place only.
#[gpui_kit::test]
fn a_pull_request_draft_holds_its_page(cx: &mut TestAppContext) {
    use conn_panel_browser::isolated_surface::SurfaceEvent;

    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    nick.update(cx, |app, cx| {
        app.select_right_panel_surface(addon(ORBIT), cx)
    });
    let mine = mission_control(cx, &nick, &owner);
    goes(cx, &mine, "/#/pull-requests/app/7");
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let page = mission_control(cx, &studio, &owner);
    let loaded = |cx: &mut TestAppContext, route: &str| {
        let url = format!("{ORBIT_URL}{route}");
        let event = SurfaceEvent::PageLoaded { url };
        cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&event, cx)));
        settle(cx);
    };
    loaded(cx, "/#/pull-requests/app/7");
    types(cx, &page);
    settle(cx);
    let writes = hub.writes();
    for route in ["/#/pull-requests", "/#/pull-requests/app/8", "/#/tasks/42"] {
        goes(cx, &mine, route);
        studio.hear(cx);
        settle(cx);
        assert_eq!(place(cx, &studio, &owner), Destination::route(route));
        assert_eq!(route_of(cx, &page), "/#/pull-requests/app/7", "it stays");
    }
    // Showing it again moves nothing either.
    studio.update(cx, |app, cx| {
        app.select_thread(OTHER, cx);
        app.select_thread(THREAD, cx);
    });
    assert_eq!(route_of(cx, &page), "/#/pull-requests/app/7");
    assert!(cx.read(|cx| page.read(cx).has_unsaved_work(cx)));
    assert_eq!(hub.writes(), writes + 3, "only nick wrote");

    // Its next document has no text any more.
    loaded(cx, "/#/pull-requests/app/7");
    assert_eq!(
        route_of(cx, &page),
        "/#/tasks/42",
        "only the last place counts"
    );
    assert_eq!(hub.writes(), writes + 3);
}

/// Another Mac closes Mission Control's tab. A page with typed text stays here, shown or not, and the
/// tab is closed for everyone else. A page without goes.
#[gpui_kit::test]
fn a_remote_close_spares_a_pull_request_draft(cx: &mut TestAppContext) {
    for shown in [true, false] {
        for draft in [false, true] {
            let case = format!("shown: {shown}, draft: {draft}");
            let (hub, nick, studio) = two_macs(cx);
            let owner = thread();
            nick.hear(cx);
            studio.hear(cx);
            nick.pick(cx, "right-panel-add-Files");
            nick.update(cx, |app, cx| {
                app.select_right_panel_surface(addon(ORBIT), cx)
            });
            settle(cx);
            studio.hear(cx);
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            let page = mission_control(cx, &studio, &owner);
            if draft {
                types(cx, &page);
            }
            if !shown {
                studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
            }
            settle(cx);
            nick.hear(cx);
            nick.update(cx, |app, cx| app.close_right_panel_tab(&addon(ORBIT), cx));
            settle(cx);
            studio.hear(cx);
            settle(cx);
            let open = studio.tabs(cx, &owner).contains(&addon(ORBIT));
            assert_eq!(open, draft, "{case}");
            if draft {
                let still = mission_control(cx, &studio, &owner);
                assert_eq!(still.entity_id(), page.entity_id(), "{case}");
                assert!(cx.read(|cx| still.read(cx).has_unsaved_work(cx)), "{case}");
            }
            let kinds = |tabs: &ThreadTabs| -> Vec<_> {
                tabs.tabs.iter().map(|tab| tab.kind.name()).collect()
            };
            assert_eq!(
                kinds(&hub.thread(7, &owner).expect("stored")),
                ["files"],
                "{case}"
            );
            assert_eq!(kinds(&nick.shared(cx, &owner)), ["files"], "{case}");
            let selected = Some(if shown { THREAD } else { OTHER });
            assert_eq!(studio.selected_thread(cx).as_deref(), selected, "{case}");
        }
    }
}

/// An agent prepared Terminal here for a thread that did not show, and it never showed since. Another
/// Mac closes the Mission Control tab in front of it, while the thread shows or after it went. The terminal that shows then joins a shell and starts none, and one of another name asks
/// the server for nothing. Asking for it here starts one.
#[gpui_kit::test]
fn a_remote_close_starts_no_terminal(cx: &mut TestAppContext) {
    use crate::ui_tests::terminal_environment::ScriptedServer;

    cx.executor().allow_parking();
    for (parked, name) in [
        (false, "term-1"),
        (true, "term-1"),
        (false, "term-2"),
        (true, "term-2"),
    ] {
        let mut server = ScriptedServer::start();
        server.lose_shell();
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        let config = conn_client::ServerConfig {
            http_base_url: server.url.clone(),
            credential: conn_client::Credential::Bearer("test-token".to_owned()),
        };
        studio.update(cx, |app, cx| app.connect_linked_for_test(NICK, config, cx));
        wait_for(cx, "connection", |cx| {
            cx.read(|cx| studio.app.read(cx).linked_connected_for_test(NICK))
        });
        nick.hear(cx);
        studio.hear(cx);
        for panel in ["terminal", "files"] {
            let request = json!({
                "requestId": panel, "threadId": THREAD, "panel": panel, "focusWindow": false,
            });
            assert!(agent_asks(cx, &studio, request).ok);
        }
        settle(cx);
        let front = addon(ORBIT);
        studio.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.select_right_panel_surface(front.clone(), cx);
            app.close_right_panel_tab(&PanelSurface::Kind(RightPanelTab::Files), cx);
        });
        settle(cx);
        nick.hear(cx);
        assert_eq!(nick.shared(cx, &owner), studio.shared(cx, &owner));

        nick.update(cx, |app, cx| app.close_right_panel_tab(&front, cx));
        settle(cx);
        {
            let mut profiles = locked(&hub.profiles);
            let profile = profiles.get_mut(&7).expect("the profile");
            let tabs = profile.tabs.as_mut().expect("shared");
            let thread = &mut tabs["threads"][0];
            assert_eq!(thread["tabs"].as_array().map(Vec::len), Some(1));
            assert_eq!(thread["selected"], thread["tabs"][0]["id"]);
            thread["tabs"][0]["destination"] = json!(Destination::terminal(name));
            profile.version += 1;
            profile.section += 1;
        }
        if parked {
            studio.update(cx, |app, cx| app.select_thread(OTHER, cx));
        }
        studio.hear(cx);
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        render_frames(cx, studio.window);

        let case = format!("parked: {parked}, {name}");
        let surface = PanelSurface::Kind(RightPanelTab::Terminal);
        assert!(!studio.tabs(cx, &owner).contains(&front), "{case}");
        let active = cx.read(|cx| studio.app.read(cx).right_panel_tabs().active().cloned());
        assert_eq!(active.as_ref(), Some(&surface), "{case}");
        let attaches = |server: &mut ScriptedServer| -> Vec<Option<Value>> {
            let heard = server.requests().iter();
            heard
                .filter(|(_, tag, _)| tag == "terminal.attach")
                .map(|(.., payload)| payload.get("cwd").cloned())
                .collect()
        };
        let may = match name {
            "term-1" => TerminalStart::Join,
            _ => TerminalStart::Never,
        };
        assert_eq!(terminal(cx, &studio).0, may, "{case}");
        // The server has no shell, so there is none to join, and none was made.
        wait_for(cx, "refusal", |cx| {
            settle(cx);
            cx.read(|cx| {
                let panel = studio.app.read(cx).right_panel_for_test().read(cx);
                let terminal = panel.terminal_entity().read(cx);
                terminal.failure_for_test().is_some()
            })
        });
        settle(cx);
        let heard = attaches(&mut server);
        assert!(heard.iter().all(Option::is_none), "{case}: {heard:?}");
        assert_eq!(heard.is_empty(), name != "term-1", "{case}: {heard:?}");
        let others = server.requests().iter();
        assert_eq!(others.count(), heard.len(), "{case}: nothing but joining");

        // Someone here asks for it.
        studio.update(cx, |app, cx| {
            app.select_right_panel_surface(surface.clone(), cx);
        });
        render_frames(cx, studio.window);
        wait_for(cx, "shell", |_| {
            attaches(&mut server).iter().any(Option::is_some)
        });
    }
}

/// `page` and its session outlive the Conn that shows them, as in an update. The next Conn finds them
/// by the ledger that Conn wrote at `ledger`. One from before typed text was recorded `says` nothing
/// of it. A session can be there without a page, when none was ever made for it.
fn leave_running(
    cx: &mut TestAppContext,
    service: &conn_panel_browser::panel_session::AutoService,
    ledger: &std::path::Path,
    page: &Entity<WebPanelHost>,
    says: bool,
    has_page: bool,
) -> conn_panel_browser::panel_service::BridgeSessionId {
    use conn_panel_browser::panel_service::{CefHostIncarnation, SessionLedger};
    use conn_panel_browser::panel_session::{AutoService, PanelSessions};

    let session = cx
        .read(|cx| page.read(cx).session_id())
        .expect("its session");
    service.edit_session(session, |session| {
        session.config.cef_page_id = has_page.then_some(7);
        session.config.cef_host_incarnation = has_page.then_some(CefHostIncarnation {
            pid: 1,
            start_time_us: 1,
        });
    });
    let left = service.session(session).expect("it lives");
    let service = AutoService::new();
    service.leave_running(vec![left]);
    let mut sessions = SessionLedger::load(ledger);
    assert!(sessions.sessions.values().any(|id| *id == session));
    sessions.service = Some(service.identity());
    sessions.save(ledger).expect("saved");
    if !says {
        let written = std::fs::read(ledger).expect("a ledger");
        let mut written: Value = serde_json::from_slice(&written).expect("json");
        let fields = written.as_object_mut().expect("fields");
        fields.retain(|name, _| ["service", "sessions"].contains(&name.as_str()));
        std::fs::write(ledger, written.to_string()).expect("written");
    }
    cx.update(|cx| PanelSessions::install(service, Some(ledger.to_owned()), cx));
    session
}

std::thread_local! {
    /// How often the [`FilledPage`]s of this test were asked anything. Each test has a thread of its
    /// own, and its pages hold this count, so no other test that runs meanwhile can raise it.
    static QUESTIONS: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
}

/// A document with filled-in fields, as a panel with saved headers has. To a script they look like
/// typed text, so Conn has nothing to ask it.
struct FilledPage(Arc<std::sync::atomic::AtomicUsize>);

impl Cdp for FilledPage {
    fn send(&self, _: &str, _: Value) -> CdpFuture {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(json!({"result": {"value": true}})) })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

fn fill_pages(cx: &mut TestAppContext) {
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(FilledPage(QUESTIONS.with(Arc::clone))),
            loaded: false,
        });
    });
}

/// The next Conn takes over the page an earlier one left at `address`.
fn takes_over(cx: &mut TestAppContext, page: &Entity<WebPanelHost>, address: &str) {
    cx.update(|cx| page.update(cx, |page, cx| page.taken_over_at_for_test(7, address, cx)));
    settle(cx);
}

/// An update finds Mission Control's live page on a task, and an older app's pull request tab in front
/// of it. Nobody typed in the page, so the one tab shows the pull request. So does one whose session
/// never had a page, on its first display.
#[gpui_kit::test]
fn legacy_pr_tab_restore_moves_an_untouched_live_page(cx: &mut TestAppContext) {
    use conn_panel_browser::panel_session::{AutoService, PanelSessions};

    for (typed, says, has_page) in [
        (false, true, true),
        (true, true, true),
        (false, false, true),
        (false, true, false),
        (false, false, false),
    ] {
        let case = format!("typed: {typed}, recorded: {says}, has a page: {has_page}");
        fill_pages(cx);
        let folder = tempfile::tempdir().expect("a folder");
        let ledger = folder.path().join("panel-sessions.json");
        let service = AutoService::new();
        let (hub, _nick, studio) = two_macs(cx);
        let owner = thread();
        cx.update(|cx| PanelSessions::install(service.clone(), Some(ledger.clone()), cx));
        studio.hear(cx);
        studio.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.select_right_panel_surface(addon(ORBIT), cx);
        });
        let before = mission_control(cx, &studio, &owner);
        cx.update(|cx| before.update(cx, |page, cx| page.page_loaded_for_test(cx)));
        goes(cx, &before, "/#/tasks/42");
        if typed {
            types(cx, &before);
        }
        let session = leave_running(cx, &service, &ledger, &before, says, has_page);

        // What the older app saved: the pull request tab shows, in front of the task.
        let path = folder.path().join("thread-panels.json");
        let file = path.clone();
        studio.update(cx, |app, cx| app.save_thread_panels_as_for_test(file, cx));
        let saved = std::fs::read_to_string(&path).expect("saved");
        let mut saved: Value = serde_json::from_str(&saved).expect("json");
        let panel = &mut saved["threads"][0];
        assert_eq!(panel["owner"]["thread"], THREAD);
        let last = panel["tabs"].as_array().map_or(0, Vec::len);
        panel["active"] = json!(last);
        for (list, tab) in [
            ("/tabs", json!({"kind": "panel", "tab": "pull-requests"})),
            (
                "/shared/tabs",
                json!({"id": "pull-requests", "kind": "pull-requests", "destination": {
                    "type": "pullRequest", "host": "github.com",
                    "repository": "acme/app", "number": 7}}),
            ),
        ] {
            let tabs = panel.pointer_mut(list).and_then(Value::as_array_mut);
            tabs.expect("the tabs").push(tab);
        }
        panel["shared"]["selected"] = json!("pull-requests");
        std::fs::write(&path, saved.to_string()).expect("written");

        let (window, app) = mount_two_thread_app(cx);
        let studio = Mac::new(window, app, &hub);
        studio.start(cx, Some(path), Some(THREAD.to_owned()));
        studio.hear(cx);
        assert_eq!(studio.tabs(cx, &owner), [addon(ORBIT)], "one tab");
        let page = mission_control(cx, &studio, &owner);
        let now = cx.read(|cx| page.read(cx).session_id());
        assert_eq!(now, Some(session), "the page that was there");
        let questions = QUESTIONS.with(Arc::clone);
        questions.store(0, Ordering::SeqCst);
        if has_page {
            takes_over(cx, &page, &format!("{ORBIT_URL}/#/tasks/42"));
        }
        assert_eq!(questions.load(Ordering::SeqCst), 0, "{case}");
        let route = "/#/pull-requests/github.com/acme/app/7";
        assert_eq!(place(cx, &studio, &owner), Destination::route(route));
        assert_eq!(route_of(cx, &page) == route, !typed, "{case}");
        assert_eq!(
            cx.read(|cx| page.read(cx).has_unsaved_work(cx)),
            typed,
            "{case}"
        );
        if typed {
            // Its next document has no text, and goes where the tab is.
            let url = format!("{ORBIT_URL}/#/tasks/42");
            let event = conn_panel_browser::isolated_surface::SurfaceEvent::PageLoaded { url };
            cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&event, cx)));
            assert_eq!(route_of(cx, &page), route, "{case}");
        }
    }
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// An add-on's page that an earlier Conn left, in which nobody typed, still goes where another Mac
/// takes its tab, and with it. One with typed text does neither, whatever the add-on.
#[gpui_kit::test]
fn pages_an_earlier_conn_left_follow_a_move_unless_typed_in(cx: &mut TestAppContext) {
    pages_an_earlier_conn_left(cx, false);
}

#[gpui_kit::test]
fn pages_an_earlier_conn_left_follow_a_close_unless_typed_in(cx: &mut TestAppContext) {
    pages_an_earlier_conn_left(cx, true);
}

fn pages_an_earlier_conn_left(cx: &mut TestAppContext, closed: bool) {
    use conn_panel_browser::panel_session::{AutoService, PanelSessions};

    const URL: &str = "https://radar.test/app";
    // Whether the move is heard before the page is taken over.
    let cases = [false, true].into_iter().flat_map(|early| {
        let ways = [(false, true), (true, true), (false, false)];
        ways.map(|(typed, says)| (typed, says, early))
    });
    for (typed, says, early) in cases {
        let case = format!("typed: {typed}, says: {says}, closed: {closed}, early: {early}");
        fill_pages(cx);
        let folder = tempfile::tempdir().expect("a folder");
        let ledger = folder.path().join("panel-sessions.json");
        let service = AutoService::new();
        let (hub, nick, studio) = two_macs(cx);
        let row = json!({
            "id": RADAR, "driver": "orbit", "name": "Radar", "url": format!("{URL}/"),
            "needsProject": false, "capabilities": ["api.send"],
        });
        locked(&hub.radar).insert(7, vec![row]);
        let owner = thread();
        nick.hear(cx);
        nick.pick(cx, "right-panel-add-Files");
        nick.pick(cx, "right-panel-add-addon.radar");
        settle(cx);
        // Only studio's page gets a ledger: in one process nick's would have the same key.
        cx.update(|cx| PanelSessions::install(service.clone(), Some(ledger.clone()), cx));
        studio.hear(cx);
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        render_frames(cx, studio.window);
        let before = addon_page(cx, &studio, &owner, RADAR);
        cx.update(|cx| before.update(cx, |page, cx| page.page_loaded_for_test(cx)));
        if typed {
            types(cx, &before);
        }
        settle(cx);
        leave_running(cx, &service, &ledger, &before, says, true);
        let studio = studio.restart(cx, folder.path());
        studio.hear(cx);
        studio.update(cx, |app, cx| {
            app.select_right_panel_surface(addon(RADAR), cx)
        });
        let page = addon_page(cx, &studio, &owner, RADAR);
        assert_ne!(page.entity_id(), before.entity_id());
        if !early {
            takes_over(cx, &page, &format!("{URL}/"));
        }

        nick.hear(cx);
        if closed {
            nick.update(cx, |app, cx| app.close_right_panel_tab(&addon(RADAR), cx));
        } else {
            let mine = addon_page(cx, &nick, &owner, RADAR);
            let input =
                conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: false };
            cx.update(|cx| {
                mine.update(cx, |page, cx| {
                    page.surface_event_for_test(&input, cx);
                    page.address_changed_for_test(&format!("{URL}/runs"), cx);
                });
            });
        }
        settle(cx);
        studio.hear(cx);
        settle(cx);
        if early {
            takes_over(cx, &page, &format!("{URL}/"));
        }
        let open = studio.tabs(cx, &owner).contains(&addon(RADAR));
        assert_eq!(open, typed || !closed, "{case}");
        if !closed {
            let at = cx.read(|cx| page.read(cx).page_url_for_test(cx));
            assert_eq!(at == format!("{URL}/runs"), !typed, "{case}: {at}");
        } else if !typed {
            let left = [PanelSurface::Kind(RightPanelTab::Files)];
            assert_eq!(studio.tabs(cx, &owner), left, "{case}");
            let active = cx.read(|cx| studio.app.read(cx).right_panel_tabs().active().cloned());
            assert_eq!(active.as_ref(), Some(&left[0]), "{case}");
        }
    }
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// During a rolling upgrade another Mac's older app closes the pull request tab that this version
/// shows as Mission Control's. It goes here too, before and after a restart, and nothing brings it
/// back. Mission Control's own tab, on a task, was not what closed.
#[gpui_kit::test]
fn legacy_pr_tab_restore_takes_an_older_apps_close(cx: &mut TestAppContext) {
    let files = json!({"id": "files", "kind": "files"});
    let task = json!({"id": "addon:orbit", "kind": "addon:orbit",
                      "destination": {"type": "route", "route": "/#/tasks/42"}});
    let pull = json!({"id": "pull-requests", "kind": "pull-requests", "destination": {
        "type": "pullRequest", "host": "github.com", "repository": "acme/app", "number": 7}});
    let kept = addon(ORBIT);
    let only_files = PanelSurface::Kind(RightPanelTab::Files);
    for with_task in [false, true] {
        for restarts in [false, true] {
            let case = format!("with a task: {with_task}, restarts: {restarts}");
            let (hub, _nick, studio) = two_macs(cx);
            let owner = thread();
            // The older app writes the tabs it has, and what it closed.
            let older = |tabs: Value, selected: &str, closed: Value| {
                let mut profiles = locked(&hub.profiles);
                let profile = profiles.entry(7).or_default();
                profile.tabs = Some(json!({"schema": 1, "threads": [{
                    "environmentId": NICK, "threadId": THREAD, "tabs": tabs,
                    "selected": selected, "closed": closed,
                }]}));
                profile.version += 1;
                profile.section += 1;
            };
            let rest = if with_task {
                json!([files, task])
            } else {
                json!([files])
            };
            let mut all = rest.clone();
            all.as_array_mut().expect("tabs").push(pull.clone());
            older(all, "pull-requests", json!([]));
            studio.hear(cx);
            assert_eq!(studio.tabs(cx, &owner), [only_files.clone(), kept.clone()]);

            let folder = tempfile::tempdir().expect("a folder");
            let mut studio = studio;
            if restarts {
                studio = studio.restart(cx, folder.path());
            }
            older(rest, "files", json!(["pull-requests"]));
            let expected = if with_task {
                vec![only_files.clone(), kept.clone()]
            } else {
                vec![only_files.clone()]
            };
            for round in 0..3 {
                studio.hear(cx);
                settle(cx);
                assert_eq!(studio.tabs(cx, &owner), expected, "{case}, {round}");
                if with_task {
                    let tasks = Destination::route("/#/tasks/42");
                    assert_eq!(place(cx, &studio, &owner), tasks, "{case}, {round}");
                }
                assert_eq!(hub.writes(), 0, "{case}, {round}: nothing is pushed back");
                studio = studio.restart(cx, folder.path());
            }
        }
    }
}

/// A pull request that opened while another profile was bound has its one tab in the profile that
/// asked, also after a restart. The other profile has none.
#[gpui_kit::test]
fn mission_control_pr_open_is_kept_in_the_profile_that_asked(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    static DRAWN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    struct SlowPage;
    impl Cdp for SlowPage {
        fn send(&self, method: &str, params: Value) -> CdpFuture {
            let answer = MissionControlPage.send(method, params);
            Box::pin(async move {
                DRAWN.acquire().await.expect("open").forget();
                answer.await
            })
        }

        fn on_event(&self, _: EventListener) -> Subscription {
            Subscription::new(|| {})
        }
    }
    let (hub, nick, _studio) = two_macs(cx);
    let owner = thread();
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(SlowPage),
            loaded: false,
        });
    });
    nick.hear(cx);
    nick.pick(cx, "right-panel-add-Files");
    settle(cx);
    // The thread does not show when its agent asks.
    nick.update(cx, |app, cx| app.clear_thread_for_test(cx));
    let args = json!({"kind": "pull-request", "repository": "acme/app", "number": 7});
    let request = json!({
        "requestId": "agent-pr", "threadId": THREAD, "panel": "addon", "addonId": ORBIT,
        "addonAction": "call_tool", "addonTool": "orbit_inspect", "addonArgs": args,
        "focusWindow": false,
    });
    let mut reply = nick.update(cx, |app, cx| {
        app.dispatch_agent_panel_request_for_test(panel_request(request), Some(NICK), cx)
    });
    let page = mission_control(cx, &nick, &owner);
    nick.read(cx, nick.settings(8));
    let route = "/#/pull-requests/app/7";
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.page_loaded_for_test(cx);
        })
    });
    cx.run_until_parked();
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.address_changed_for_test(&format!("{ORBIT_URL}{route}"), cx);
        });
    });
    settle(cx);
    DRAWN.add_permits(1);
    let mut answer = None;
    wait_for(cx, "answer", |_| {
        answer = reply.try_recv().ok();
        answer.is_some()
    });
    let answer = answer.expect("an answer").panel;
    assert!(answer.ok, "{:?}", answer.error);
    assert!(nick.tabs(cx, &owner).is_empty(), "the other profile's tabs");
    assert!(hub.thread(8, &owner).is_none());

    let check = |cx: &mut TestAppContext, mac: &Mac, step: &str| {
        let tabs = mac.tabs(cx, &owner);
        let count = tabs.iter().filter(|tab| **tab == addon(ORBIT)).count();
        assert_eq!((tabs.len(), count), (2, 1), "{step}: {tabs:?}");
        assert_eq!(place(cx, mac, &owner), Destination::route(route), "{step}");
    };
    // Conn quits before the profile that asked is bound again.
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join("thread-panels.json");
    let file = path.clone();
    nick.update(cx, |app, cx| app.save_thread_panels_as_for_test(file, cx));
    nick.hear(cx);
    check(cx, &nick, "back in it");
    let again = mission_control(cx, &nick, &owner);
    assert_eq!(again.entity_id(), page.entity_id(), "its page was kept");
    let (window, app) = mount_app(cx);
    let mut restarted = Mac::new(window, app, &hub);
    restarted.on_nick = true;
    restarted.start(cx, Some(path), None);
    restarted.hear(cx);
    check(cx, &restarted, "after a restart");
    cx.update(|cx| cx.remove_global::<TestPanelPages>());
}

/// Conn restarts, as for an update, while Mission Control's page holds a comment and another Mac moves
/// or closes the tab. The next Conn takes the same document over and knows that text was typed in it. The
/// page stays all the same, until its next document, which has no comment.
#[gpui_kit::test]
fn a_pull_request_draft_outlives_its_conn(cx: &mut TestAppContext) {
    use conn_panel_browser::isolated_surface::SurfaceEvent;
    use conn_panel_browser::panel_session::{AutoService, PanelSessions};

    for closed in [false, true] {
        let folder = tempfile::tempdir().expect("a folder");
        let ledger = folder.path().join("panel-sessions.json");
        let service = AutoService::new();
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        nick.hear(cx);
        studio.hear(cx);
        nick.pick(cx, "right-panel-add-Files");
        nick.update(cx, |app, cx| {
            app.select_right_panel_surface(addon(ORBIT), cx)
        });
        let mine = mission_control(cx, &nick, &owner);
        goes(cx, &mine, "/#/pull-requests/app/7");
        studio.hear(cx);
        // Only studio's page gets a session: in one process nick's would have the same key.
        cx.update(|cx| PanelSessions::install(service.clone(), Some(ledger.clone()), cx));
        studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
        render_frames(cx, studio.window);
        let before = mission_control(cx, &studio, &owner);
        cx.update(|cx| before.update(cx, |page, cx| page.page_loaded_for_test(cx)));
        types(cx, &before);
        settle(cx);

        // The service and the document outlive this Conn.
        let session = leave_running(cx, &service, &ledger, &before, true, true);
        nick.hear(cx);
        if closed {
            nick.update(cx, |app, cx| app.close_right_panel_tab(&addon(ORBIT), cx));
            settle(cx);
        } else {
            goes(cx, &mine, "/#/pull-requests/app/8");
        }
        let writes = hub.writes();
        let studio = studio.restart(cx, folder.path());
        studio.hear(cx);
        assert!(
            studio.tabs(cx, &owner).contains(&addon(ORBIT)),
            "closed: {closed}"
        );
        studio.update(cx, |app, cx| {
            app.select_right_panel_surface(addon(ORBIT), cx)
        });
        render_frames(cx, studio.window);
        let page = mission_control(cx, &studio, &owner);
        assert_ne!(page.entity_id(), before.entity_id());
        let now = cx.read(|cx| page.read(cx).session_id());
        assert_eq!(now, Some(session), "the same session");
        let at = route_of(cx, &page);
        takes_over(cx, &page, &format!("{ORBIT_URL}/#/pull-requests/app/7"));
        studio.hear(cx);
        assert_eq!(route_of(cx, &page), at, "the document is not sent anywhere");
        assert!(cx.read(|cx| page.read(cx).has_unsaved_work(cx)));
        assert!(
            studio.tabs(cx, &owner).contains(&addon(ORBIT)),
            "closed: {closed}"
        );
        if closed {
            // Nobody else has it, and the user lets it go.
            studio.update(cx, |app, cx| app.close_right_panel_tab(&addon(ORBIT), cx));
            settle(cx);
            studio.hear(cx);
            assert!(!studio.tabs(cx, &owner).contains(&addon(ORBIT)));
            continue;
        }
        let eight = Destination::route("/#/pull-requests/app/8");
        assert_eq!(place(cx, &studio, &owner), eight);
        let url = format!("{ORBIT_URL}/#/pull-requests/app/7");
        let event = SurfaceEvent::PageLoaded { url };
        cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&event, cx)));
        settle(cx);
        assert_eq!(route_of(cx, &page), "/#/pull-requests/app/8");
        let selected = hub.writes() - writes;
        assert!(selected <= 1, "at most the tab chosen here goes back");
    }
}

/// Both Macs' older apps left Pull requests tabs in the profile. This version reads each as Mission
/// Control's one tab, on its pull request, next to what else is open. Reading, showing and restarting
/// write no migration, and no restart brings the retired tab back.
#[gpui_kit::test]
fn legacy_pr_tab_restore_reads_the_profiles_and_the_saved_tabs(cx: &mut TestAppContext) {
    let pull = |repository: &str| {
        json!({"id": "pull-requests", "kind": "pull-requests", "destination": {
            "type": "pullRequest", "host": "github.com", "repository": repository, "number": 7}})
    };
    let files = json!({"id": "files", "kind": "files"});
    let task = json!({"id": "addon:orbit", "kind": "addon:orbit",
                      "destination": {"type": "route", "route": "/#/tasks/42"}});
    let inbox = json!({"id": "pull-requests", "kind": "pull-requests"});
    let seven = "/#/pull-requests/github.com/acme/app/7";
    for (tabs, selected, leads) in [
        (
            json!([files, pull("acme/app")]),
            "pull-requests",
            Some(seven),
        ),
        (json!([files, inbox]), "pull-requests", None),
        (
            json!([files, task, pull("acme/app")]),
            "files",
            Some("/#/tasks/42"),
        ),
        (
            json!([pull("acme/app"), files, task]),
            "pull-requests",
            Some(seven),
        ),
    ] {
        let case = tabs.to_string();
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        {
            let mut profiles = locked(&hub.profiles);
            let profile = profiles.entry(7).or_default();
            profile.tabs = Some(json!({"schema": 1, "threads": [{
                "environmentId": NICK, "threadId": THREAD, "tabs": tabs, "selected": selected,
            }]}));
            profile.version += 1;
            profile.section += 1;
        }
        let check = |cx: &mut TestAppContext, mac: &Mac, step: &str| {
            let step = format!("{case}, {step}");
            let tabs = mac.tabs(cx, &owner);
            let count = tabs.iter().filter(|tab| **tab == addon(ORBIT)).count();
            assert_eq!((tabs.len(), count), (2, 1), "{step}");
            assert!(
                tabs.contains(&PanelSurface::Kind(RightPanelTab::Files)),
                "{step}"
            );
            assert_eq!(
                place(cx, mac, &owner),
                leads.and_then(Destination::route),
                "{step}"
            );
        };
        studio.hear(cx);
        check(cx, &studio, "read");
        let folder = tempfile::tempdir().expect("a folder");
        let mut studio = studio;
        for round in 0..2 {
            studio = studio.restart(cx, folder.path());
            studio.hear(cx);
            settle(cx);
            check(cx, &studio, &format!("restart {round}"));
        }
        assert_eq!(hub.writes(), 0, "{case}: reading writes nothing");

        // The page of the tab goes where it leads once it shows.
        studio.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.select_right_panel_surface(addon(ORBIT), cx);
        });
        let page = mission_control(cx, &studio, &owner);
        assert_eq!(route_of(cx, &page), leads.unwrap_or("/"), "{case}");

        // Closed here, it is closed for good: also for a Mac that reads the profile later.
        studio.update(cx, |app, cx| app.close_right_panel_tab(&addon(ORBIT), cx));
        settle(cx);
        studio.hear(cx);
        nick.hear(cx);
        let studio = studio.restart(cx, folder.path());
        studio.hear(cx);
        for mac in [&studio, &nick] {
            let left = [PanelSurface::Kind(RightPanelTab::Files)];
            assert_eq!(mac.tabs(cx, &owner), left, "{case}");
        }
    }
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

/// Chooses the row for Chromium's `command` in the menu a right-click on browser page `page` opens,
/// with the mouse. The command reaches Chromium.
fn choose_in_page_menu(
    cx: &mut TestAppContext,
    mac: &Mac,
    page: &Entity<conn_panel_browser::browser::BrowserPanel>,
    command: i32,
) {
    let chosen = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&chosen);
    let item = |command_id, label: &str| conn_web::MenuEntry::Item {
        command_id,
        label: label.to_owned(),
        enabled: true,
        checked: None,
        depth: 0,
    };
    let request = conn_web::ContextMenuRequest {
        x: 40,
        y: 40,
        entries: vec![item(100, "Back"), item(113, "Copy"), item(114, "Paste")],
        reply: conn_web::ContextMenuReply::new(move |answer| *locked(&sink) = Some(answer)),
    };
    let row = match command {
        100 => "browser-context-menu-0",
        113 => "browser-context-menu-1",
        114 => "browser-context-menu-2",
        other => panic!("no row for {other}"),
    };
    cx.update(|cx| page.update(cx, |page, cx| page.open_context_menu_for_test(request, cx)));
    render_frames(cx, mac.window);
    let clicked = cx.update_window(mac.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(row, cx);
    });
    clicked.expect("the window is open");
    cx.run_until_parked();
    assert_eq!(
        *locked(&chosen),
        Some(conn_web::MenuAnswer::Choose(command))
    );
}

/// Text pasted with the page's own menu, without a key, is unsaved work: another Mac moving the tab
/// on, or closing it, leaves the page here. Going back or copying there is no edit, so that page
/// follows. In both browsers.
#[gpui_kit::test]
fn text_pasted_from_the_page_menu_stays(cx: &mut TestAppContext) {
    const NEXT: &str = "https://trapkast.test/next";
    for declarative in [false, true] {
        let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
        for (command, closes) in [
            (114, false),
            (114, true),
            (100, false),
            (113, false),
            (113, true),
        ] {
            let case = format!("{command}, closes: {closes}, declarative: {declarative}");
            let (hub, nick, studio) = two_macs(cx);
            let owner = thread();
            let id = share_a_page(cx, &nick, &studio, TRAPKAST);
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            render_frames(cx, studio.window);
            let theirs = studio.browser(cx, &owner, &id);
            let form = studio.page(cx, theirs);
            choose_in_page_menu(cx, &studio, &form, command);
            let edited = command == 114;
            assert_eq!(cx.read(|cx| form.read(cx).has_unsaved_text()), edited);
            settle(cx);
            nick.hear(cx);

            let mine = nick.browser(cx, &owner, &id);
            if closes {
                let surface = PanelSurface::Browser(mine);
                nick.update(cx, |app, cx| app.close_right_panel_tab(&surface, cx));
            } else {
                type_url(cx, &nick, mine, NEXT);
            }
            settle(cx);
            studio.hear(cx);
            settle(cx);
            let open = studio.tabs(cx, &owner);
            let open = open.contains(&PanelSurface::Browser(theirs));
            assert_eq!(open, edited || !closes, "{case}");
            if open {
                let page = studio.page(cx, theirs);
                assert_eq!(page.entity_id(), form.entity_id(), "{case}");
                let at = cx.read(|cx| page.read(cx).target_url().to_owned());
                assert_eq!(at, if edited { TRAPKAST } else { NEXT }, "{case}");
                assert_eq!(cx.read(|cx| page.read(cx).has_unsaved_text()), edited);
            }
            let stored = hub.thread(7, &owner).expect("stored");
            let place = stored.tab(&id).map(|tab| tab.destination.clone());
            assert_eq!(place, (!closes).then(|| url(NEXT)), "{case}");
            assert_eq!(nick.shared(cx, &owner).tabs, stored.tabs, "{case}");
        }
    }
}

/// Two files outside the workspace are open on nick. Their paths stay there, so studio has two tabs
/// that look alike. Its strip still tells them apart: one shows as selected, each moves on its own,
/// and closing the one behind closes that file, on both Macs.
#[gpui_kit::test]
fn files_without_a_shared_path_stay_apart(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    let folder = tempfile::tempdir().expect("a folder");
    let path = |name: &str| {
        let path = folder.path().join(format!("{MARKER}-{name}.md"));
        std::fs::write(&path, name).expect("written");
        path.to_str().expect("UTF-8").to_owned()
    };
    let [first, second] = [path("first"), path("second")];
    for path in [&first, &second] {
        let location = conn_contract::source::SourceLocation {
            path: path.clone(),
            lines: None,
        };
        nick.update(cx, |app, cx| app.show_source_location(&location, cx));
    }
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    render_frames(cx, studio.window);
    let ids = |cx: &mut TestAppContext, mac: &Mac| -> Vec<TabId> {
        let tabs = mac.shared(cx, &owner).tabs;
        tabs.into_iter().map(|tab| tab.id).collect()
    };
    let [a, b]: [TabId; 2] = ids(cx, &nick).try_into().expect("two tabs");
    let source = |cx: &mut TestAppContext, id: &TabId| {
        cx.read(|cx| nick.app.read(cx).right_panel_tabs().surface(id).cloned())
    };
    assert_eq!(source(cx, &a), Some(PanelSurface::File(first)));
    assert_eq!(source(cx, &b), Some(PanelSurface::File(second.clone())));
    let alike = PanelSurface::Kind(RightPanelTab::File);
    assert_eq!(studio.tabs(cx, &owner), [alike.clone(), alike.clone()]);

    let selected = |cx: &mut TestAppContext| -> Vec<bool> {
        render_frames(cx, studio.window);
        let ids = ids(cx, &studio);
        let strip = cx.update_window(studio.window, |_, window, cx| {
            window.render_frame(cx);
            let names = ids.iter().enumerate();
            names
                .map(|(at, id)| {
                    let name = format!("right-panel-tab-{at}-file.{}", id.as_str());
                    window.find(name).selected() == Some(true)
                })
                .collect()
        });
        strip.expect("the window is open")
    };
    let name = |at: usize, id: &TabId| format!("right-panel-tab-{at}-file.{}", id.as_str());
    let both = |cx: &mut TestAppContext| {
        settle(cx);
        nick.hear(cx);
        assert_eq!(nick.shared(cx, &owner), studio.shared(cx, &owner));
    };
    assert_eq!(selected(cx), [false, true]);

    // A click on the first selects that one alone, on both Macs.
    let press = |cx: &mut TestAppContext, name: String| {
        let pressed = cx.update_window(studio.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(name, cx);
        });
        pressed.expect("the window is open");
        render_frames(cx, studio.window);
    };
    press(cx, name(0, &a));
    assert_eq!(selected(cx), [true, false]);
    both(cx);
    assert_eq!(nick.shared(cx, &owner).selected.as_ref(), Some(&a));
    press(cx, name(1, &b));
    assert_eq!(selected(cx), [false, true]);

    // Either moves past the other.
    for order in [[&b, &a], [&a, &b]] {
        let drag = [name(0, order[1]), name(1, order[0])];
        let dragged = cx.update_window(studio.window, |_, window, cx| {
            window.render_frame(cx);
            window.drag_to(drag[0].clone(), drag[1].clone(), cx);
        });
        dragged.expect("the window is open");
        assert_eq!(ids(cx, &studio), order.map(Clone::clone));
        both(cx);
    }

    // The close button of the first, behind the second, closes that file.
    press(cx, name(1, &b));
    press(cx, "right-panel-tab-close-0".to_owned());
    both(cx);
    assert_eq!(ids(cx, &nick), std::slice::from_ref(&b));
    assert_eq!(source(cx, &b), Some(PanelSurface::File(second)));
    assert_eq!(studio.tabs(cx, &owner), [alike]);
    assert_eq!(selected(cx), [true]);
    let patches = locked(&hub.patches);
    assert!(patches.iter().all(|patch| !patch.contains(MARKER)));
}

/// The same alike tabs, closed by an agent on studio: the one its id names goes, and the one that
/// shows stays, in a thread that is not on screen and in the one that is.
#[gpui_kit::test]
fn an_agent_closes_the_file_tab_its_id_names(cx: &mut TestAppContext) {
    use conn_contract::source::{OpenPanel, PanelGroupAnswer};

    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    let folder = tempfile::tempdir().expect("a folder");
    for name in ["first", "second", "third"] {
        let path = folder.path().join(format!("{MARKER}-{name}.md"));
        std::fs::write(&path, name).expect("written");
        let location = conn_contract::source::SourceLocation {
            path: path.to_str().expect("UTF-8").to_owned(),
            lines: None,
        };
        nick.update(cx, |app, cx| app.show_source_location(&location, cx));
    }
    settle(cx);
    studio.hear(cx);
    let alike = PanelSurface::Kind(RightPanelTab::File);
    assert_eq!(studio.tabs(cx, &owner), vec![alike; 3]);

    let asks = |cx: &mut TestAppContext, action: Value| {
        let frame = json!({"requestId": "r", "threadId": THREAD, "panel": "addon",
                           "focusWindow": false, "groupAction": action});
        let frame = conn_contract::from_json(frame).expect("a request");
        let reply = studio.update(cx, |app, cx| {
            app.dispatch_group_action_for_test(frame, Some(NICK), cx)
        });
        let frame = cx
            .foreground_executor()
            .block_test(reply)
            .expect("an answer");
        render_frames(cx, studio.window);
        frame.group_answer.expect("carried out")
    };
    let listed = |cx: &mut TestAppContext| -> Vec<OpenPanel> {
        match asks(cx, json!({"kind": "list"})) {
            PanelGroupAnswer::Listed { tabs, .. } => tabs,
            other => panic!("no list: {other:?}"),
        }
    };
    let ids = |cx: &mut TestAppContext, mac: &Mac| -> (Vec<TabId>, Option<TabId>) {
        let shared = mac.shared(cx, &owner);
        let ids = shared.tabs.into_iter().map(|tab| tab.id).collect();
        (ids, shared.selected)
    };
    let (mut left, selected) = ids(cx, &studio);
    assert_eq!(selected.as_ref(), left.last(), "the last one shows");
    for (on_screen, at) in [(false, 1), (true, 0)] {
        if on_screen {
            studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
            render_frames(cx, studio.window);
        }
        let mut before = listed(cx);
        let closed = asks(cx, json!({"kind": "close", "id": before[at].id}));
        let window_closed = false;
        assert_eq!(closed, PanelGroupAnswer::Closed { window_closed });
        left.remove(at);
        before.remove(at);
        assert_eq!(
            ids(cx, &studio),
            (left.clone(), selected.clone()),
            "on screen: {on_screen}"
        );
        assert_eq!(listed(cx), before, "on screen: {on_screen}");
        settle(cx);
        nick.hear(cx);
        assert_eq!(ids(cx, &nick).0, left, "the same file on the other Mac");
    }
}

/// Studio has the inert tab of a report outside the workspace that nick opened, and one of another.
/// The same chat link, opened on studio, shows the report in that very tab. Its close button closes
/// it on both Macs, and nothing brings it back. The other file stays apart throughout.
#[gpui_kit::test]
fn a_link_opens_its_file_in_the_inert_tab(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    nick.hear(cx);
    studio.hear(cx);
    let folder = tempfile::tempdir().expect("a folder");
    let link = |name: &str| {
        let path = folder.path().join(format!("{MARKER}-{name}.md"));
        std::fs::write(&path, name).expect("written");
        conn_markdown::markdown::FileLink {
            location: conn_contract::source::SourceLocation {
                path: path.to_str().expect("UTF-8").to_owned(),
                lines: None,
            },
            relative: false,
        }
    };
    let [report, other] = [link("report"), link("other")];
    for link in [&report, &other] {
        nick.update(cx, |app, cx| app.open_chat_file(link.clone(), cx));
    }
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let alike = PanelSurface::Kind(RightPanelTab::File);
    assert_eq!(studio.tabs(cx, &owner), [alike.clone(), alike.clone()]);
    let shared = nick.shared(cx, &owner).tabs;
    let [a, b] = [0, 1].map(|at: usize| shared[at].id.clone());

    let file =
        |link: &conn_markdown::markdown::FileLink| PanelSurface::File(link.location.path.clone());
    let quiet = |cx: &mut TestAppContext| {
        for _ in 0..2 {
            settle(cx);
            nick.hear(cx);
            studio.hear(cx);
        }
        assert_eq!(nick.shared(cx, &owner), studio.shared(cx, &owner));
    };
    // By its position in the strip: the identity of each tab, and whether it shows as selected.
    let strip = |cx: &mut TestAppContext| -> Vec<(TabId, bool)> {
        render_frames(cx, studio.window);
        cx.read(|cx| {
            let tabs = studio.app.read(cx).right_panel_tabs();
            let active = tabs.active_id();
            tabs.ids()
                .map(|id| (id.clone(), Some(id) == active))
                .collect()
        })
    };
    studio.update(cx, |app, cx| app.open_chat_file(report.clone(), cx));
    for _ in 0..2 {
        assert_eq!(strip(cx), [(a.clone(), true), (b.clone(), false)]);
        assert_eq!(studio.tabs(cx, &owner), [file(&report), alike.clone()]);
        let selected = cx.update_window(studio.window, |_, window, cx| {
            window.render_frame(cx);
            [
                format!("right-panel-tab-0-{MARKER}-report.md"),
                format!("right-panel-tab-1-file.{}", b.as_str()),
            ]
            .map(|name| window.find(name).selected() == Some(true))
        });
        assert_eq!(selected.expect("the window is open"), [true, false]);
        quiet(cx);
    }
    assert_eq!(nick.shared(cx, &owner).selected, Some(a));

    let closed = cx.update_window(studio.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("right-panel-tab-close-0", cx);
    });
    closed.expect("the window is open");
    for _ in 0..2 {
        assert_eq!(strip(cx), [(b.clone(), true)]);
        assert_eq!(studio.tabs(cx, &owner), std::slice::from_ref(&alike));
        quiet(cx);
        assert_eq!(nick.tabs(cx, &owner), [file(&other)]);
    }
    let patches = locked(&hub.patches);
    assert!(patches.iter().all(|patch| !patch.contains(MARKER)));
}

/// Nick quits with only Files open, and studio closes it meanwhile. A launch with a saved Orbit
/// session reads the profile before its server says which threads there are, and then restores the
/// thread. The saved session still names Files, and must not bring it back. Without any word of the
/// thread's tabs, the saved session is all there is, and counts.
#[gpui_kit::test]
fn a_cold_launch_brings_no_closed_tab_back(cx: &mut TestAppContext) {
    use crate::app::session_tests::{composer_focused, deliver_synced_shell, mount_with_session};
    use crate::session_state::FocusedSurface;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Known {
        /// Its panels are saved here, as usual.
        Panels,
        /// Only the profile knows that the thread has no tabs.
        Profile,
        Nothing,
    }
    cx.executor().allow_parking();
    for known in [Known::Panels, Known::Profile, Known::Nothing] {
        let (hub, nick, studio) = two_macs(cx);
        let owner = thread();
        let files = PanelSurface::Kind(RightPanelTab::Files);
        if known != Known::Nothing {
            nick.hear(cx);
        }
        nick.pick(cx, "right-panel-add-Files");
        settle(cx);
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("thread-panels.json");
        nick.update(cx, |app, cx| {
            app.save_thread_panels_as_for_test(path.clone(), cx);
        });
        let mut session = cx.read(|cx| nick.app.read(cx).session_state_for_test(cx));
        assert_eq!(session.right_panel_tab, Some(RightPanelTab::Files));
        session.selected_thread_id = Some(THREAD.to_owned());
        session.focused_surface = Some(FocusedSurface::Composer);
        nick.go_online(false);
        if known != Known::Nothing {
            studio.hear(cx);
            studio.update(cx, |app, cx| {
                app.select_thread(THREAD, cx);
                app.close_right_panel_tab(&files, cx);
            });
            settle(cx);
            assert!(hub.thread(7, &owner).expect("stored").tabs.is_empty());
        }

        crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(true);
        let (window, app) = mount_with_session(cx, session, None);
        crate::live::ORBIT_SYNC_AT_LAUNCH_FOR_TEST.set(false);
        let again = Mac::new(window, app, &hub);
        let client = again.client();
        again.update(cx, |app, cx| {
            app.await_orbit_launch_for_test(cx);
            if known == Known::Panels {
                app.set_thread_panels_path_for_test(path.clone(), cx);
            }
            app.set_tab_client_for_test(client);
        });
        assert_eq!(again.selected_thread(cx), None);
        again.hear(cx);
        // Now its server is there.
        again.update(cx, |app, cx| {
            app.learn_primary_environment_for_test(NICK, cx);
            deliver_synced_shell(app, &[(THREAD, "Shared", "2026-12-17T12:05:00Z")], cx);
        });
        render_frames(cx, again.window);
        assert_eq!(again.selected_thread(cx).as_deref(), Some(THREAD));
        assert!(composer_focused(cx, again.window, &again.app), "{known:?}");
        let expected = if known == Known::Nothing {
            vec![files.clone()]
        } else {
            Vec::new()
        };
        let writes = hub.writes();
        for _ in 0..3 {
            let open = cx.read(|cx| again.app.read(cx).right_panel_tabs().tabs().to_vec());
            assert_eq!(open, expected, "{known:?}");
            let shows = cx.read(|cx| again.app.read(cx).layout().right_panel_open);
            assert_eq!(shows, known == Known::Nothing, "{known:?}");
            settle(cx);
            again.hear(cx);
        }
        settle(cx);
        let stored = hub.thread(7, &owner);
        assert_eq!(stored.map_or(0, |stored| stored.tabs.len()), expected.len());
        if known != Known::Nothing {
            assert_eq!(hub.writes(), writes, "{known:?}");
            studio.hear(cx);
            assert!(studio.tabs(cx, &owner).is_empty());
        }
    }
}
