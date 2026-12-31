//! A thread's right-panel tabs on two Macs that share an Orbit profile: two app windows, and one
//! scripted Hub that stores the profile with the real checks and versions.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use conn_contract::AgentPanelResponse;
use conn_desktop::orbit::hub::{BoxFuture, HubMethod};
use conn_desktop::orbit::{
    HubError, HubRequest, HubResponse, HubTransport, OrbitProfileClient, OrbitProfileSettings,
};
use conn_state::thread_tabs::{Destination, SECTION, TabId, ThreadTabs, ThreadTabsSection};
use conn_state::{BrowserTabId, PanelOwner, PanelSurface, RightPanelTab};
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, Focusable as _, MouseButton, TestAppContext,
};
use serde_json::{Value, json};

use super::{linked_mini_shell, mount_app, mount_two_thread_app, panel_request, render_frames};
use crate::app::ConnMacApp;
use crate::panels::BrowserPanelHandle;
use crate::panels::terminal_target::TerminalStart;

mod pages;

/// The thread both Macs share: on nick's own server, which studio reaches as a linked one.
const THREAD: &str = "thread-mini";
const NICK: &str = "nick";
/// What studio shows meanwhile, on its own server.
const OTHER: &str = "thread-selected";
const TRAPKAST: &str = "https://trapkast.test/";
const RADAR: &str = "radar";
/// Stands in for a secret. It must never reach the Hub.
const MARKER: &str = "synthetic-marker";

/// One profile as the Hub stores it.
#[derive(Default)]
struct Profile {
    tabs: Option<Value>,
    /// The profile's version, and its `threadTabs` section's.
    version: i64,
    section: i64,
}

#[derive(Default)]
struct Hub {
    profiles: Mutex<BTreeMap<i64, Profile>>,
    patches: Mutex<Vec<String>>,
    /// The add-on rows of a profile that does not register Radar like the others.
    radar: Mutex<BTreeMap<i64, Vec<Value>>>,
}

fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Hub {
    fn writes(&self) -> usize {
        locked(&self.patches).len()
    }

    /// The stored tabs of `owner`'s thread in `profile`.
    fn thread(&self, profile: i64, owner: &PanelOwner) -> Option<ThreadTabs> {
        let profiles = locked(&self.profiles);
        let section = profiles.get(&profile)?.tabs.as_ref()?;
        let section = ThreadTabsSection::decode(section).expect("the Hub stores valid tabs");
        section.threads.into_iter().find(|thread| {
            thread.environment_id.as_str() == owner.environment
                && thread.thread_id.as_str() == owner.thread
        })
    }

    fn document(&self, id: i64, profile: &Profile) -> Value {
        let default = json!({
            "id": RADAR, "driver": "orbit", "name": "Radar", "url": "https://radar.test/app/"
        });
        let radar = locked(&self.radar).get(&id).cloned();
        let mut items = radar.unwrap_or_else(|| vec![default]);
        items.push(json!({
            "id": conn_state::MISSION_CONTROL_ADDON_ID, "driver": "orbit",
            "name": "Mission Control", "url": "https://mission-control.test/app/",
            "capabilities": ["api.send"], "webmcp": true,
        }));
        let mut settings = json!({
            "workspaces": [],
            "panels": {"schema": 2, "items": items},
        });
        if let Some(tabs) = &profile.tabs {
            settings[SECTION] = tabs.clone();
        }
        json!({"data": {
            "profile_id": id, "version": profile.version + 1, "updated_at": "now",
            "settings": settings,
            "sections": {"panels": {"version": 1}, SECTION: {"version": profile.section}},
        }})
    }

    fn answer(&self, request: &HubRequest) -> (u16, Value) {
        let id = request
            .path
            .split('/')
            .nth(2)
            .and_then(|id| id.parse().ok());
        let id: i64 = id.expect("a profile settings path");
        let mut profiles = locked(&self.profiles);
        let profile = profiles.entry(id).or_default();
        if request.method == HubMethod::Get {
            return (200, self.document(id, profile));
        }
        let body = request.body.clone().unwrap_or_default();
        let mut sent: Value = serde_json::from_str(&body).expect("a patch");
        locked(&self.patches).push(body);
        let sections = sent["sections"].as_object_mut().expect("sections");
        let section = sections.remove(SECTION).expect("the tabs");
        assert!(sections.is_empty(), "no other section is written");
        if section["version"] != json!(profile.section) {
            let error = json!({"code": "conn.settings_version_conflict", "message": "stale"});
            return (409, json!({"error": error}));
        }
        ThreadTabsSection::decode(&section["value"]).expect("the Hub would refuse this");
        profile.tabs = Some(section["value"].clone());
        profile.version += 1;
        profile.section += 1;
        (200, self.document(id, profile))
    }
}

/// One Mac's way to the Hub.
struct Link {
    hub: Arc<Hub>,
    online: AtomicBool,
    /// The Hub takes the next write, and its answer is lost with the connection.
    drops_answer: AtomicBool,
}

impl HubTransport for Link {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let writes = request.method != HubMethod::Get;
        let answer = if self.online.load(Ordering::SeqCst) {
            let (status, body) = self.hub.answer(&request);
            if writes && self.drops_answer.swap(false, Ordering::SeqCst) {
                self.online.store(false, Ordering::SeqCst);
                let lost = HubError::Network("the answer was lost".to_owned());
                return Box::pin(async move { Err(lost) });
            }
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        } else {
            Err(HubError::Network("offline".to_owned()))
        };
        Box::pin(async move { answer })
    }
}

struct Mac {
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    link: Arc<Link>,
    /// Its own server is the one the shared thread runs on.
    on_nick: bool,
}

impl Mac {
    fn new(window: AnyWindowHandle, app: Entity<ConnMacApp>, hub: &Arc<Hub>) -> Self {
        let link = Arc::new(Link {
            hub: Arc::clone(hub),
            online: AtomicBool::new(true),
            drops_answer: AtomicBool::new(false),
        });
        Self {
            window,
            app,
            link,
            on_nick: false,
        }
    }

    fn update<R>(
        &self,
        cx: &mut TestAppContext,
        change: impl FnOnce(&mut ConnMacApp, &mut Context<'_, ConnMacApp>) -> R,
    ) -> R {
        let changed = cx.update(|cx| self.app.update(cx, change));
        render_frames(cx, self.window);
        changed
    }

    fn client(&self) -> OrbitProfileClient {
        OrbitProfileClient::new(self.link.clone())
    }

    fn settings(&self, profile: i64) -> OrbitProfileSettings {
        futures::executor::block_on(self.client().settings(profile)).expect("settings")
    }

    /// A profile read ended with `settings`, as a launch, a notice or a reconnect ends.
    fn read(&self, cx: &mut TestAppContext, settings: OrbitProfileSettings) {
        let mut fetch =
            crate::orbit_sync::tests::panel_fetch(settings.profile_id, settings.version, json!([]));
        fetch.settings = Some(settings);
        self.update(cx, |app, cx| app.finish_orbit_fetch_for_test(fetch, cx));
    }

    /// The Hub's notice of a change arrived.
    fn hear(&self, cx: &mut TestAppContext) {
        self.read(cx, self.settings(7));
    }

    fn go_online(&self, online: bool) {
        self.link.online.store(online, Ordering::SeqCst);
    }

    fn tabs(&self, cx: &mut TestAppContext, owner: &PanelOwner) -> Vec<PanelSurface> {
        cx.read(|cx| {
            let tabs = self.app.read(cx).tabs_of_for_test(owner);
            tabs.map(|tabs| tabs.tabs().to_vec()).unwrap_or_default()
        })
    }

    fn shared(&self, cx: &mut TestAppContext, owner: &PanelOwner) -> ThreadTabs {
        let shared = cx.read(|cx| self.app.read(cx).shared_tabs_for_test(owner));
        shared.expect("the thread has tabs")
    }

    /// The local id of the browser tab `id` of `owner`'s thread.
    fn browser(&self, cx: &mut TestAppContext, owner: &PanelOwner, id: &TabId) -> BrowserTabId {
        cx.read(|cx| {
            let tabs = self.app.read(cx).tabs_of_for_test(owner);
            match tabs.and_then(|tabs| tabs.surface(id)) {
                Some(PanelSurface::Browser(browser)) => *browser,
                other => panic!("{other:?} is no browser tab"),
            }
        })
    }

    fn page(&self, cx: &mut TestAppContext, id: BrowserTabId) -> Entity<BrowserPanelHandle> {
        let page = cx.update(|cx| self.app.read(cx).browser_weak_for_test(id, cx));
        page.and_then(|page| page.upgrade()).expect("a live page")
    }

    /// What browser tab `id` shows or will load.
    fn address(&self, cx: &mut TestAppContext, id: BrowserTabId) -> Option<String> {
        cx.read(|cx| {
            let app = self.app.read(cx);
            app.right_panel_for_test().read(cx).browser_address(id, cx)
        })
    }

    /// Picks `row` from the `+` menu.
    fn pick(&self, cx: &mut TestAppContext, row: &'static str) {
        self.update(cx, |app, cx| {
            if !app.layout().right_panel_open {
                app.toggle_right_panel(cx);
            }
            app.open_right_panel_add_menu_for_test(cx);
        });
        let clicked = cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(row, cx);
        });
        clicked.expect("the window is open");
        render_frames(cx, self.window);
    }

    fn active_browser(&self, cx: &mut TestAppContext) -> BrowserTabId {
        cx.read(|cx| match self.app.read(cx).right_panel_tabs().active() {
            Some(PanelSurface::Browser(id)) => *id,
            other => panic!("{other:?} shows, not a browser"),
        })
    }

    /// Quits this Mac's app and starts it again from what it saved in `folder`.
    fn restart(self, cx: &mut TestAppContext, folder: &std::path::Path) -> Self {
        let path = folder.join("thread-panels.json");
        self.update(cx, |app, cx| {
            let file = path.clone();
            app.save_thread_panels_as_for_test(file, cx);
        });
        let shown = self.selected_thread(cx);
        let online = self.link.online.load(Ordering::SeqCst);
        let (hub, on_nick) = (Arc::clone(&self.link.hub), self.on_nick);
        let (window, app) = if on_nick {
            mount_app(cx)
        } else {
            mount_two_thread_app(cx)
        };
        let mut mac = Self::new(window, app, &hub);
        mac.on_nick = on_nick;
        mac.go_online(online);
        mac.start(cx, Some(path), shown);
        mac
    }

    /// Starts the app on its own server, with the saved panels of `path`, showing `thread`.
    fn start(
        &self,
        cx: &mut TestAppContext,
        path: Option<std::path::PathBuf>,
        thread: Option<String>,
    ) {
        let client = self.client();
        let on_nick = self.on_nick;
        self.update(cx, |app, cx| {
            app.run_terminals_on_servers_for_test();
            if let Some(path) = path {
                app.set_thread_panels_path_for_test(path, cx);
            }
            let mut shell = linked_mini_shell("/work/mini", "Shared thread");
            if on_nick {
                shell.synchronized = true;
                app.set_shell(shell, cx);
                app.learn_primary_environment_for_test(NICK, cx);
            } else {
                app.add_linked_shell_for_test(NICK, "nick", shell, cx);
                app.learn_primary_environment_for_test("studio", cx);
            }
            if let Some(thread) = thread {
                app.select_thread(thread, cx);
            }
            app.set_tab_client_for_test(client);
        });
    }

    fn selected_thread(&self, cx: &mut TestAppContext) -> Option<String> {
        cx.read(|cx| self.app.read(cx).layout().selected_thread_id.clone())
    }
}

/// Page hosts and agents' calls work on the app's Tokio runtime: polls until `done` holds.
fn wait_for(
    cx: &mut TestAppContext,
    what: &str,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) {
    let began = std::time::Instant::now();
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(began.elapsed() < Duration::from_secs(10), "no {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What `mac` answers an agent that sends `request` from the shared thread's server.
fn agent_asks(cx: &mut TestAppContext, mac: &Mac, request: Value) -> AgentPanelResponse {
    let mut reply = mac.update(cx, |app, cx| {
        app.dispatch_agent_panel_request_for_test(panel_request(request), Some(NICK), cx)
    });
    let mut answer = None;
    wait_for(cx, "answer", |_| {
        answer = reply.try_recv().ok();
        answer.is_some()
    });
    answer.expect("an answer").panel
}

/// Lets a change here reach the Hub.
fn settle(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(1100));
    cx.run_until_parked();
}

fn thread() -> PanelOwner {
    PanelOwner::new(NICK, THREAD)
}

/// Nick shows the shared thread and studio another one. Neither has read a profile yet.
fn two_macs(cx: &mut TestAppContext) -> (Arc<Hub>, Mac, Mac) {
    let hub = Arc::new(Hub::default());
    let (window, app) = mount_app(cx);
    let mut nick = Mac::new(window, app, &hub);
    nick.on_nick = true;
    nick.start(cx, None, Some(THREAD.to_owned()));
    let (window, app) = mount_two_thread_app(cx);
    let studio = Mac::new(window, app, &hub);
    studio.start(cx, None, Some(OTHER.to_owned()));
    (hub, nick, studio)
}

/// Both Macs read the profile, then nick opens a browser at `url` in the shared thread and studio
/// hears of it.
fn share_a_page(cx: &mut TestAppContext, nick: &Mac, studio: &Mac, url: &str) -> TabId {
    nick.hear(cx);
    studio.hear(cx);
    nick.pick(cx, "right-panel-add-Browser");
    let id = nick.active_browser(cx);
    let page = nick.page(cx, id);
    cx.update(|cx| page.update(cx, |page, cx| page.navigate(url, cx)));
    settle(cx);
    studio.hear(cx);
    nick.shared(cx, &thread()).selected.expect("the page shows")
}

/// An agent working in the shared thread asks the Mac `mac` to open `url`.
fn agent_opens(cx: &mut TestAppContext, mac: &Mac, from: BrowserTabId, url: &str) {
    mac.update(cx, |app, cx| {
        app.open_browser_tab_from(url.to_owned(), false, Some(from), cx);
    });
}

fn url(address: &str) -> Option<Destination> {
    Some(Destination::url(address).expect("a safe address"))
}

/// Every kind of tab, opened by the user and by an agent, is the same tab on the other Mac: from
/// the `+` menu's built-ins to an add-on only the profile knows.
#[gpui_kit::test]
fn thread_tabs_round_trip_configured_menu(cx: &mut TestAppContext) {
    let (_hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let first = share_a_page(cx, &nick, &studio, TRAPKAST);

    // The user: a second browser at the same page, a fresh one, Files, and the add-on's route.
    nick.pick(cx, "right-panel-add-Browser");
    let twin = nick.active_browser(cx);
    let page = nick.page(cx, twin);
    cx.update(|cx| page.update(cx, |page, cx| page.navigate(TRAPKAST, cx)));
    nick.pick(cx, "right-panel-add-Browser");
    nick.pick(cx, "right-panel-add-Files");
    nick.pick(cx, "right-panel-add-addon.radar");
    let host = |mac: &Mac, cx: &mut TestAppContext| {
        cx.read(|cx| {
            let panel = mac.app.read(cx).right_panel_for_test().read(cx);
            panel.owner_addon_host_for_test(&owner, RADAR)
        })
        .expect("the add-on is mounted")
    };
    let radar = host(&nick, cx);
    cx.update(|cx| {
        radar.update(cx, |host, cx| {
            let input =
                conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: false };
            host.surface_event_for_test(&input, cx);
            host.address_changed_for_test("https://radar.test/app/runs?view=failed", cx);
        });
    });
    // A file at a line, a pull request, and an agent's own page and Diff.
    nick.update(cx, |app, cx| {
        let lines = conn_contract::source::SourceLines {
            start_line: 42,
            end_line: 42,
        };
        let location = conn_contract::source::SourceLocation {
            path: "src/main.rs".to_owned(),
            lines: Some(lines),
        };
        app.show_source_location(&location, cx);
        let tab = RightPanelTab::Addon(conn_state::MISSION_CONTROL_ADDON_ID.to_owned());
        app.select_right_panel_tab(tab, cx);
    });
    let mission_control = pages::mission_control(cx, &nick, &owner);
    pages::goes(cx, &mission_control, "/#/pull-requests/app/7");
    agent_opens(cx, &nick, twin, "https://docs.test/guide");
    let request = json!({
        "requestId": "agent-diff", "threadId": THREAD, "panel": "diff", "focusWindow": false,
    });
    let reply = nick.update(cx, |app, cx| {
        app.dispatch_agent_panel_request_for_test(panel_request(request), None, cx)
    });
    drop(reply);
    render_frames(cx, nick.window);
    settle(cx);
    studio.hear(cx);

    let mine = nick.shared(cx, &owner);
    assert_eq!(studio.shared(cx, &owner), mine);
    let kinds: Vec<_> = mine.tabs.iter().map(|tab| tab.kind.name()).collect();
    let expected = [
        "browser",
        "browser",
        "browser",
        "files",
        "addon:radar",
        "file",
        "addon:orbit",
        "browser",
        "diff",
    ];
    assert_eq!(kinds, expected);
    let places: Vec<_> = mine
        .tabs
        .iter()
        .map(|tab| tab.destination.clone())
        .collect();
    assert_eq!(
        places,
        [
            url(TRAPKAST),
            url(TRAPKAST),
            None,
            None,
            Destination::route("/runs?view=failed"),
            Destination::file("src/main.rs", Some(42)),
            Destination::route("/#/pull-requests/app/7"),
            url("https://docs.test/guide"),
            None,
        ]
    );
    let title = mine.tabs[0].title.clone().map(String::from);
    assert_eq!(title.as_deref(), Some("trapkast.test"));
    assert_eq!(mine.selected, TabId::new("diff"));

    // Studio opens the thread: the same tab shows, and a fresh browser is still empty.
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let strip = cx.read(|cx| studio.app.read(cx).offered_and_visible_tabs_for_test().1);
    assert_eq!(strip.len(), expected.len());
    assert!(cx.read(|cx| studio.app.read(cx).layout().right_panel_open));
    let fresh = studio.browser(cx, &owner, &mine.tabs[2].id);
    assert_eq!(studio.address(cx, fresh), None);
    // The add-on goes below its own address, from the registration this Mac has.
    let addon = PanelSurface::Kind(RightPanelTab::Addon(RADAR.to_owned()));
    studio.update(cx, |app, cx| app.select_right_panel_surface(addon, cx));
    let radar = host(&studio, cx);
    let address = cx.read(|cx| radar.read(cx).page_url_for_test(cx));
    assert_eq!(address, "https://radar.test/app/runs?view=failed");
    settle(cx);
    nick.hear(cx);
    assert_eq!(nick.shared(cx, &owner), studio.shared(cx, &owner));

    // Studio's user drags the first tab two places on, renames it by moving on, and closes its
    // twin.
    let first_here = studio.browser(cx, &owner, &first);
    let tab = |window: &mut gpui_kit::Window, index: usize, slug: &str| {
        let name = format!("right-panel-tab-{index}-{slug}");
        window.find(name).bounds().center()
    };
    let fresh_tab = format!("browser.{fresh}");
    let dragged = cx.update_window(studio.window, |_, window, cx| {
        window.render_frame(cx);
        // The bar shows the open tab, the last one. Its first tabs are scrolled to by hand.
        let start = gpui_kit::point(gpui_kit::px(2_000.0), gpui_kit::px(0.0));
        window.scroll(
            "right-panel-tab-strip",
            gpui_kit::ScrollDelta::Pixels(start),
            cx,
        );
        window.render_frame(cx);
        let from = tab(window, 0, &format!("browser.{first_here}"));
        let to = tab(window, 2, &fresh_tab);
        window.pointer_move(from, None, cx);
        window.pointer_down(from, MouseButton::Left, cx);
        for step in [0.5, 1.0] {
            let along = gpui_kit::point(from.x + (to.x - from.x) * step, from.y);
            window.pointer_move(along, Some(MouseButton::Left), cx);
            window.render_frame(cx);
        }
        window.pointer_up(to, MouseButton::Left, cx);
    });
    dragged.expect("the window is open");
    render_frames(cx, studio.window);
    let page = studio.page(cx, first_here);
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.navigate("https://trapkast.test/episodes", cx)
        })
    });
    let twin = studio.browser(cx, &owner, &mine.tabs[1].id);
    studio.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Browser(twin), cx);
    });
    settle(cx);
    nick.hear(cx);
    let theirs = studio.shared(cx, &owner);
    assert_eq!(nick.shared(cx, &owner), theirs);
    assert_eq!(theirs.tabs.len(), expected.len() - 1);
    assert!(
        theirs.tab(&mine.tabs[1].id).is_none(),
        "the twin closed alone"
    );
    let front: Vec<_> = theirs.tabs[..2].iter().map(|tab| tab.id.clone()).collect();
    assert_eq!(front, [mine.tabs[2].id.clone(), first.clone()]);
    assert_eq!(
        theirs.tabs[1].destination,
        url("https://trapkast.test/episodes")
    );
    assert_eq!(
        theirs.selected.as_ref(),
        Some(&first),
        "a dragged tab shows"
    );
}

/// Nick is in the thread and studio in another one. Studio's copy follows without studio moving,
/// and an agent on studio replaces the page nick is looking at.
#[gpui_kit::test]
fn remote_tabs_update_parked_thread_without_activation(cx: &mut TestAppContext) {
    follow_in_the_background(cx, false);
}

/// The same with the browser that draws its toolbar in another process, which the app ships.
#[gpui_kit::test]
fn remote_tabs_update_a_parked_declarative_browser(cx: &mut TestAppContext) {
    follow_in_the_background(cx, true);
}

fn follow_in_the_background(cx: &mut TestAppContext, declarative: bool) {
    let _mode = crate::panels::set_test_declarative_browser_enabled(Some(declarative));
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    studio.update(cx, |app, cx| {
        app.add_right_panel_tab(RightPanelTab::Files, cx)
    });
    let other = PanelOwner::new("studio", OTHER);
    let before = studio.tabs(cx, &other);
    let focused = |cx: &mut TestAppContext| {
        let composer = cx.read(|cx| studio.app.read(cx).focus_handle(cx));
        cx.update_window(studio.window, |_, window, cx| {
            composer.contains_focused(window, cx)
        })
        .expect("the window is open")
    };
    let had_focus = focused(cx);

    let id = share_a_page(cx, &nick, &studio, "https://old.test/");
    assert_eq!(studio.shared(cx, &owner), nick.shared(cx, &owner));
    let theirs = studio.browser(cx, &owner, &id);
    assert_eq!(
        studio.address(cx, theirs).as_deref(),
        Some("https://old.test/")
    );
    assert_eq!(studio.selected_thread(cx).as_deref(), Some(OTHER));
    assert_eq!(
        studio.tabs(cx, &other),
        before,
        "the shown thread is untouched"
    );
    assert_eq!(focused(cx), had_focus);
    let hosted = cx.read(|cx| studio.app.read(cx).preview_hosted_for_test());
    assert!(
        hosted.iter().all(|(tab, _)| *tab != theirs),
        "agents keep driving the page on the Mac that has it"
    );

    // An agent on studio opens the thread's browser there and moves it on, over the page nick
    // shows. Studio still shows its own thread.
    let request = json!({
        "requestId": "agent-browser", "threadId": THREAD, "panel": "browser", "focusWindow": false,
    });
    let reply = agent_asks(cx, &studio, request);
    assert!(reply.ok, "{:?}", reply.error);
    let navigated = cx.update_window(studio.window, |_, window, cx| {
        studio.app.update(cx, |app, cx| {
            app.agent_navigates_for_test(theirs, TRAPKAST, window, cx);
        });
    });
    navigated.expect("the window is open");
    settle(cx);
    let mine = nick.browser(cx, &owner, &id);
    let page = nick.page(cx, mine);
    assert_eq!(nick.address(cx, mine).as_deref(), Some("https://old.test/"));
    nick.hear(cx);
    assert_eq!(nick.address(cx, mine).as_deref(), Some(TRAPKAST));
    assert_eq!(nick.shared(cx, &owner).tabs[0].destination, url(TRAPKAST));
    assert_eq!(studio.selected_thread(cx).as_deref(), Some(OTHER));

    // The page nick left reports late: a redirect, then its sign-in page. Nothing travels back.
    let writes = hub.writes();
    for late in ["https://old.test/home", "https://old.test/login"] {
        cx.update(|cx| page.update(cx, |page, cx| page.address_changed_for_test(late, cx)));
        settle(cx);
    }
    assert_eq!(hub.writes(), writes);
    assert_eq!(nick.shared(cx, &owner).tabs[0].destination, url(TRAPKAST));

    // Studio opens the thread and finds nick's tabs and selection.
    nick.pick(cx, "right-panel-add-Files");
    settle(cx);
    studio.hear(cx);
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    let files = PanelSurface::Kind(RightPanelTab::Files);
    cx.read(|cx| {
        let app = studio.app.read(cx);
        assert!(app.layout().right_panel_open);
        assert_eq!(app.right_panel_tabs().active(), Some(&files));
    });
    assert_eq!(studio.shared(cx, &owner), nick.shared(cx, &owner));
}

/// What arrives from another Mac starts nothing, loses nothing typed here, and carries no secret.
#[gpui_kit::test]
fn synced_tabs_do_not_execute_or_discard(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    let id = share_a_page(cx, &nick, &studio, TRAPKAST);
    let marked = |text: &str| text.contains(MARKER);

    // A terminal joins by name only, and stays that way until someone here asks for a shell.
    nick.pick(cx, "right-panel-add-Terminal");
    settle(cx);
    studio.hear(cx);
    let terminal = TabId::new("terminal").expect("an id");
    let shared = studio.shared(cx, &owner);
    let place = shared
        .tab(&terminal)
        .and_then(|tab| tab.destination.clone());
    assert_eq!(place, Destination::terminal("term-1"));
    let start = |mac: &Mac, cx: &mut TestAppContext| {
        cx.read(|cx| {
            let panel = mac.app.read(cx).right_panel_for_test().read(cx);
            let terminal = panel.terminal_entity();
            terminal.read(cx).target_for_test().start
        })
    };
    assert!(matches!(start(&nick, cx), TerminalStart::Asked(_)));
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    assert_eq!(start(&studio, cx), TerminalStart::Join);
    let sessions = cx.read(|cx| {
        let panel = studio.app.read(cx).right_panel_for_test().read(cx);
        panel.terminal_entity().read(cx).sessions_for_test()
    });
    assert!(
        sessions.iter().all(|(_, backend)| *backend != "local"),
        "no shell starts here: {sessions:?}"
    );
    studio.update(cx, |app, cx| app.select_thread(OTHER, cx));

    // Addresses, titles and routes that carry a secret stay on this Mac.
    nick.pick(cx, "right-panel-add-Browser");
    let secret = nick.active_browser(cx);
    let page = nick.page(cx, secret);
    let address = format!("https://trapkast.test/reset?token={MARKER}");
    let traced = conn_web::capture_trace_for_test(|| {
        cx.update(|cx| page.update(cx, |page, cx| page.navigate(address.as_str(), cx)));
    });
    assert!(
        traced
            .iter()
            .any(|line| line.contains("navigate scheme=https"))
    );
    assert!(
        traced
            .iter()
            .all(|line| !line.contains("trapkast") && !marked(line))
    );
    settle(cx);
    studio.hear(cx);
    assert!(locked(&hub.patches).iter().all(|patch| !marked(patch)));
    let secret = nick.shared(cx, &owner).selected.expect("it shows");
    let theirs = studio.browser(cx, &owner, &secret);
    assert_eq!(studio.address(cx, theirs), None, "the tab is there, inert");

    // An add-on this Mac does not have keeps its tab, and says why it is empty.
    let mut settings = nick.settings(7);
    let mut section = settings.document[SECTION].clone();
    let missing = json!({
        "id": "addon:not-here", "kind": "addon:not-here",
        "destination": {"type": "route", "route": "/runs"},
    });
    let tabs = section["threads"][0]["tabs"].as_array_mut().expect("tabs");
    tabs.push(missing);
    tabs.push(json!({"id": "later", "kind": "file"}));
    section["threads"][0]["selected"] = json!("addon:not-here");
    settings
        .document
        .insert(SECTION.to_owned(), section.clone());
    settings.version += 1;
    {
        let mut profiles = locked(&hub.profiles);
        let profile = profiles.get_mut(&7).expect("the profile");
        profile.tabs = Some(section);
        profile.version += 1;
        profile.section += 1;
    }
    studio.update(cx, |app, cx| app.select_thread(THREAD, cx));
    studio.hear(cx);
    let addon = PanelSurface::Kind(RightPanelTab::Addon("not-here".to_owned()));
    let active = cx.read(|cx| studio.app.read(cx).right_panel_tabs().active().cloned());
    assert_eq!(active, Some(addon));
    let file = PanelSurface::Kind(RightPanelTab::File);
    studio.update(cx, |app, cx| {
        app.select_right_panel_surface(file.clone(), cx)
    });
    let shows = cx.read(|cx| {
        let panel = studio.app.read(cx).right_panel_for_test().read(cx);
        panel.surface()
    });
    assert_eq!(shows, file, "never another tab's file");

    // Studio types into its copy of the page. Nick moves the tab on, then closes it.
    let first = studio.browser(cx, &owner, &id);
    studio.update(cx, |app, cx| {
        app.select_right_panel_surface(PanelSurface::Browser(first), cx);
    });
    let form = studio.page(cx, first);
    cx.update(|cx| form.update(cx, |form, _| form.type_text_for_test()));
    settle(cx);
    nick.hear(cx);
    let mine = nick.browser(cx, &owner, &id);
    let move_on = "https://trapkast.test/next";
    nick.update(cx, |app, cx| {
        app.select_right_panel_surface(PanelSurface::Browser(mine), cx);
    });
    let page = nick.page(cx, mine);
    cx.update(|cx| page.update(cx, |page, cx| page.navigate(move_on, cx)));
    settle(cx);
    studio.hear(cx);
    assert_eq!(
        studio.address(cx, first).as_deref(),
        Some(TRAPKAST),
        "the form stays"
    );
    let place = studio
        .shared(cx, &owner)
        .tab(&id)
        .and_then(|tab| tab.destination.clone());
    assert_eq!(place, url(move_on), "and the move is not undone");
    nick.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Browser(mine), cx);
    });
    settle(cx);
    studio.hear(cx);
    assert!(
        studio
            .tabs(cx, &owner)
            .contains(&PanelSurface::Browser(first))
    );
    assert_eq!(
        studio.page(cx, first).entity_id(),
        form.entity_id(),
        "the same page"
    );
    settle(cx);
    let stored = hub.thread(7, &owner).expect("stored");
    assert!(stored.tab(&id).is_none(), "it stays closed everywhere else");

    // The user is done with it: it goes, and nothing about it is shared.
    let writes = hub.writes();
    studio.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Browser(first), cx);
    });
    settle(cx);
    assert!(
        !studio
            .tabs(cx, &owner)
            .contains(&PanelSurface::Browser(first))
    );
    let stored = hub.thread(7, &owner).expect("stored");
    assert!(stored.tab(&id).is_none() && hub.writes() <= writes + 1);
}

/// Two Macs that had tabs before they shared any, edited offline and then heard old, repeated and
/// crossing updates, end up alike and quiet. Other threads, environments and profiles stay apart.
#[gpui_kit::test]
fn thread_tabs_reconnect_merges_without_echo(cx: &mut TestAppContext) {
    let (hub, nick, studio) = two_macs(cx);
    let owner = thread();
    // Each had its own tabs: the first join keeps them all.
    nick.pick(cx, "right-panel-add-Files");
    nick.pick(cx, "right-panel-add-Diff");
    studio.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.add_right_panel_tab(RightPanelTab::Diff, cx);
        app.add_right_panel_tab(RightPanelTab::Device, cx);
        // The same thread id on studio's own server is another thread.
        app.select_thread(OTHER, cx);
        app.add_right_panel_tab(RightPanelTab::Database, cx);
    });
    let quiet = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            settle(cx);
            nick.hear(cx);
            studio.hear(cx);
        }
        settle(cx);
        let writes = hub.writes();
        for _ in 0..3 {
            nick.hear(cx);
            studio.hear(cx);
            settle(cx);
        }
        assert_eq!(hub.writes(), writes, "everyone has settled");
        let mine = nick.shared(cx, &owner);
        assert_eq!(studio.shared(cx, &owner), mine);
        let kinds = mine.tabs.iter().map(|tab| tab.kind.name().into_owned());
        kinds.collect::<Vec<_>>()
    };
    nick.hear(cx);
    studio.hear(cx);
    let mut joined = quiet(cx);
    joined.sort_unstable();
    assert_eq!(joined, ["device", "diff", "files"]);

    // Offline: each edits another tab, one closes Diff, and both go somewhere in one browser.
    let page = share_a_page(cx, &nick, &studio, TRAPKAST);
    let stale = studio.settings(7);
    nick.go_online(false);
    studio.go_online(false);
    let mine = nick.browser(cx, &owner, &page);
    let there = nick.page(cx, mine);
    cx.update(|cx| there.update(cx, |page, cx| page.navigate("https://nick.test/", cx)));
    nick.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Kind(RightPanelTab::Diff), cx);
    });
    let theirs = studio.browser(cx, &owner, &page);
    studio.update(cx, |app, cx| {
        app.select_thread(THREAD, cx);
        app.add_right_panel_tab(RightPanelTab::Terminal, cx);
        app.select_right_panel_surface(PanelSurface::Browser(theirs), cx);
    });
    let there = studio.page(cx, theirs);
    cx.update(|cx| there.update(cx, |page, cx| page.navigate("https://studio.test/", cx)));
    let offline = hub.writes();
    settle(cx);
    assert_eq!(hub.writes(), offline);

    // Nick quits offline and starts again: its edits are still to be shared.
    let file = tempfile::tempdir().expect("a folder");
    let nick = nick.restart(cx, file.path());
    nick.go_online(true);
    let diff = PanelSurface::Kind(RightPanelTab::Diff);
    assert!(!nick.tabs(cx, &owner).contains(&diff));

    // Back online, one after the other, with an old read delivered late and twice.
    studio.go_online(true);
    nick.hear(cx);
    settle(cx);
    studio.hear(cx);
    for mac in [&nick, &studio, &nick] {
        mac.read(cx, stale.clone());
        settle(cx);
    }
    let settled = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            settle(cx);
            nick.hear(cx);
            studio.hear(cx);
        }
        let writes = hub.writes();
        nick.hear(cx);
        studio.hear(cx);
        settle(cx);
        assert_eq!(hub.writes(), writes, "no echo");
        let mine = nick.shared(cx, &owner);
        assert_eq!(studio.shared(cx, &owner), mine);
        mine
    };
    let both = settled(cx);
    let mut kinds: Vec<_> = both.tabs.iter().map(|tab| tab.kind.name()).collect();
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["browser", "device", "files", "terminal"],
        "Diff stays closed"
    );
    let place = both.tab(&page).and_then(|tab| tab.destination.clone());
    assert_eq!(
        place,
        url("https://studio.test/"),
        "the later writer's page"
    );

    // The thread of the same id elsewhere, and the tabs of another profile, are not these.
    let elsewhere = PanelOwner::new("studio", THREAD);
    assert!(hub.thread(7, &elsewhere).is_none());
    let database = PanelSurface::Kind(RightPanelTab::Database);
    let other = PanelOwner::new("studio", OTHER);
    assert_eq!(studio.tabs(cx, &other), std::slice::from_ref(&database));
    let mine = nick.tabs(cx, &owner);
    let writes = hub.writes();
    nick.read(cx, nick.settings(8));
    settle(cx);
    assert!(
        nick.tabs(cx, &owner).is_empty(),
        "profile 8 starts with its own tabs"
    );
    assert_eq!(hub.writes(), writes);
    nick.pick(cx, "right-panel-add-Database");
    settle(cx);
    let eight = hub.thread(8, &owner).expect("shared in profile 8");
    assert_eq!(eight.tabs.len(), 1);
    assert_eq!(hub.thread(7, &owner).expect("stored").tabs, both.tabs);
    nick.hear(cx);
    assert_eq!(nick.tabs(cx, &owner), mine, "profile 7's tabs are back");
    assert_eq!(settled(cx).tabs, both.tabs);
}
