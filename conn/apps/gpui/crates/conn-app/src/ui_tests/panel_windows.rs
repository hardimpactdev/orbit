//! Panel groups in windows of their own: opened from a thread, living without one, drawn as
//! designed, and back after a restart.

use std::path::{Path, PathBuf};
use std::time::Duration;

use conn_panel_browser::panel_service::{BridgeSessionId, RuntimeEvent, ShellToService};
use conn_panel_browser::panel_session::{AutoService, PanelSessions};
use conn_state::thread_tabs::Destination;
use conn_state::{
    LINKED_ITEMS_ADDON_ID, MISSION_CONTROL_ADDON_ID, PanelSurface, RightPanelTab, WindowGroupId,
    WindowGroups, WindowPanelId,
};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Pixels, TestAppContext, point, px, size,
};
use serde_json::{Value, json};

use super::mission_control_pr::{document, forward_reply, locked, script_pages};
use super::{from_json, labelled, make_thread_shell, mount_app, render_frames, two_project_shell};
use crate::app::ConnMacApp;
use crate::app::panel_windows::{PANEL_WINDOWS_FILE_NAME, QUITS};
use crate::app::session_tests::mount_with_session;
use crate::panels::header::WindowTarget;
use crate::panels::web_host_bridge::{HostPanelAction, NO_THREAD};
use crate::panels::window::{PanelWindow, window_menu_items};
use crate::session_state::SessionState;

const ENV: &str = "env-a";
const THREAD: &str = "thread-selected";
const OTHER: &str = "thread-other";
const TOKENS: &str = "token-usage";

fn addon(id: &str) -> RightPanelTab {
    RightPanelTab::Addon(id.to_owned())
}

fn registration(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "driver": "orbit", "url": format!("https://{id}.orbit.test/"),
           "capabilities": ["api.send"], "webmcp": true})
}

struct World {
    main: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    version: std::cell::Cell<i64>,
}

impl World {
    /// The app on [`THREAD`], with Mission Control, Linked items and one more web panel.
    fn new(cx: &mut TestAppContext) -> Self {
        let (main, app) = mount_app(cx);
        Self::with(cx, main, app)
    }

    /// The same, saving in `dir`.
    fn saving(cx: &mut TestAppContext, dir: &Path) -> Self {
        let path = dir.join("session_state.json");
        let (main, app) = mount_with_session(cx, SessionState::default(), Some(path));
        Self::with(cx, main, app)
    }

    fn with(cx: &mut TestAppContext, main: AnyWindowHandle, app: Entity<ConnMacApp>) -> Self {
        cx.update(crate::menus::install);
        let mut shell = two_project_shell();
        shell.threads.push(make_thread_shell(super::ThreadSeedSpec {
            id: OTHER,
            project_id: "proj-other",
            title: OTHER,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: None,
            pending_kind: None,
        }));
        shell.synchronized = true;
        let world = Self {
            main,
            app,
            version: std::cell::Cell::new(1),
        };
        world.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.learn_primary_environment_for_test(ENV, cx);
            app.select_thread(THREAD, cx);
        });
        world.register(cx, 1);
        world
    }

    /// Profile `profile` is bound and registers the panels.
    fn register(&self, cx: &mut TestAppContext, profile: i64) {
        self.version.set(self.version.get() + 1);
        let rows = json!([
            registration(MISSION_CONTROL_ADDON_ID, "Mission Control"),
            registration(LINKED_ITEMS_ADDON_ID, "Linked items"),
            registration(TOKENS, "Token usage"),
        ]);
        let fetch = crate::orbit_sync::tests::panel_fetch(profile, self.version.get(), rows);
        self.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        });
    }

    fn update<R>(
        &self,
        cx: &mut TestAppContext,
        change: impl FnOnce(&mut ConnMacApp, &mut gpui_kit::Context<'_, ConnMacApp>) -> R,
    ) -> R {
        let changed = cx.update(|cx| self.app.update(cx, change));
        self.settle(cx);
        changed
    }

    fn settle(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        render_frames(cx, self.main);
        for group in self.groups(cx) {
            if let Some((handle, _)) = self.window(cx, &group) {
                render_frames(cx, handle);
            }
        }
    }

    /// The groups, the last used first.
    fn groups(&self, cx: &mut TestAppContext) -> Vec<WindowGroupId> {
        cx.read(|cx| {
            let groups = self.app.read(cx).panel_groups_for_test();
            let groups = groups.read(cx).get().groups();
            groups.iter().map(|group| group.id().clone()).collect()
        })
    }

    fn window(
        &self,
        cx: &mut TestAppContext,
        group: &WindowGroupId,
    ) -> Option<(AnyWindowHandle, Entity<PanelWindow>)> {
        cx.read(|cx| self.app.read(cx).panel_window_for_test(group))
    }

    /// The panels of `group` in tab order, and the one that shows.
    fn panels(
        &self,
        cx: &mut TestAppContext,
        group: &WindowGroupId,
    ) -> (Vec<(WindowPanelId, RightPanelTab)>, WindowPanelId) {
        cx.read(|cx| {
            let groups = self.app.read(cx).panel_groups_for_test();
            let group = groups.read(cx).get().group(group).expect("the group");
            let panels = group.panels().iter();
            (
                panels.map(|p| (p.id().clone(), p.kind().clone())).collect(),
                group.active().id().clone(),
            )
        })
    }

    fn kinds(&self, cx: &mut TestAppContext, group: &WindowGroupId) -> Vec<RightPanelTab> {
        let (panels, _) = self.panels(cx, group);
        panels.into_iter().map(|(_, kind)| kind).collect()
    }

    /// Opens a panel of `kind` in a window of its own.
    fn open(&self, cx: &mut TestAppContext, kind: RightPanelTab) -> WindowGroupId {
        self.update(cx, |app, cx| {
            app.open_in_window(kind, &WindowTarget::New, cx)
        });
        self.groups(cx).first().cloned().expect("a window")
    }

    fn add(&self, cx: &mut TestAppContext, group: &WindowGroupId, kind: RightPanelTab) {
        let target = WindowTarget::Group(group.clone());
        self.update(cx, |app, cx| app.open_in_window(kind, &target, cx));
    }

    fn thread_tabs(&self, cx: &mut TestAppContext) -> Vec<PanelSurface> {
        cx.read(|cx| self.app.read(cx).right_panel_tabs().tabs().to_vec())
    }

    fn select_tab(&self, cx: &mut TestAppContext, kind: RightPanelTab) {
        self.update(cx, |app, cx| app.select_right_panel_tab(kind, cx));
    }

    /// Right clicks the thread's open tab, and returns the words of its menu.
    fn tab_menu(&self, cx: &mut TestAppContext) -> Vec<String> {
        let place = cx.read(|cx| {
            let tabs = self.app.read(cx).right_panel_tabs();
            let open = tabs.active_id().expect("an open tab");
            tabs.ids().position(|id| id == open).expect("its place")
        });
        let words = cx
            .update_window(self.main, |_, window, cx| {
                window.render_frame(cx);
                let tab = format!("right-panel-tab-{place}-");
                let at = window
                    .elements()
                    .iter()
                    .find(|element| name_of(element).starts_with(&tab))
                    .unwrap_or_else(|| panic!("no tab {place}"))
                    .bounds()
                    .center();
                window.pointer_down(at, gpui_kit::MouseButton::Right, cx);
                window.pointer_up(at, gpui_kit::MouseButton::Right, cx);
                window.render_frame(cx);
                window.render_frame(cx);
                let mut rows: Vec<_> = window
                    .elements()
                    .iter()
                    .filter(|element| name_of(element).starts_with("panel-tab-menu-"))
                    .map(|element| {
                        let label = element.label().unwrap_or_default().to_owned();
                        (element.bounds().top(), label)
                    })
                    .collect();
                rows.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("a place"));
                rows
            })
            .expect("the main window");
        words.into_iter().map(|(_, label)| label).collect()
    }

    fn click(&self, cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .expect("the window");
        self.settle(cx);
    }

    /// `⌘W`, `⌘B` or another key in `window`, which is in front.
    fn press(&self, cx: &mut TestAppContext, window: AnyWindowHandle, keys: &str) {
        cx.update_window(window, |_, window, cx| {
            window.activate_window();
            window.render_frame(cx);
        })
        .expect("the window");
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, window, cx| window.key_down(keys, false, cx));
        self.settle(cx);
    }

    fn bounds(
        &self,
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        id: &str,
    ) -> Option<Bounds<Pixels>> {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window
                .elements()
                .iter()
                .find(|element| name_of(element).starts_with(id))
                .map(|element| element.bounds())
        })
        .expect("the window")
    }
}

/// The element's own id.
fn name_of(element: &gpui_kit::test::ElementSnapshot) -> String {
    let own = element.path().last();
    own.map(ToString::to_string).unwrap_or_default()
}

/// Page `session` posts host action `action`, as request `id`.
fn post(service: &AutoService, id: u64, session: BridgeSessionId, action: &Value) {
    let message = json!({
        "type": "forward_request", "forward_id": id, "session_id": session,
        "request": {"kind": "host_action", "action": action},
    });
    let message = from_json(message).expect("the service's message");
    service.inject(&RuntimeEvent::Message(message, service.reply_handle()));
}

/// Everything a page is told of a thread, its project, folder and environment.
fn of_a_thread(context: &crate::panels::web_panel::WebPanelContext) -> [Option<String>; 6] {
    [
        context.thread_id.clone(),
        context.project_id.clone(),
        context.workspace_root.clone(),
        context.environment_id.clone(),
        context.mcp.project_key.clone(),
        context.mcp.workspace_root.clone(),
    ]
}

#[gpui_kit::test]
fn opening_in_a_window_leaves_the_threads_tab(cx: &mut TestAppContext) {
    let world = World::new(cx);
    // No shell on this Mac for the Terminal tab.
    world.update(cx, |app, _| app.run_terminals_on_servers_for_test());
    world.update(cx, |app, cx| {
        app.open_browser_tab("https://thread.example/typed".to_owned(), false, cx);
    });
    let before = world.thread_tabs(cx);
    let words = world.tab_menu(cx);
    assert_eq!(words, ["Open in new window", "Close tab"]);
    world.click(cx, world.main, "panel-tab-menu-new-window");

    let first = world.groups(cx).first().cloned().expect("a window");
    assert_eq!(world.kinds(cx, &first), [RightPanelTab::Browser]);
    assert_eq!(world.thread_tabs(cx), before, "the thread's tab stays");
    let saved = cx.read(|cx| {
        let groups = world.app.read(cx).panel_groups_for_test();
        let groups = groups.read(cx).get();
        groups.groups()[0].active().destination().cloned()
    });
    assert_eq!(saved, None, "a new panel starts as one: nothing was moved");

    // The "+" menu: a button at the end of a row, and one for the window used last.
    world.update(cx, |app, cx| app.open_right_panel_add_menu_for_test(cx));
    assert!(labelled(cx, world.main, "Device: Open in new window"));
    assert!(!labelled(cx, world.main, "Terminal: Open in new window"));
    world.click(cx, world.main, "right-panel-add-device-new-window");
    let second = world.groups(cx).first().cloned().expect("a window");
    assert_ne!(second, first);
    assert_eq!(world.kinds(cx, &second), [RightPanelTab::Device]);
    assert_eq!(world.thread_tabs(cx), before);

    world.update(cx, |app, cx| app.open_right_panel_add_menu_for_test(cx));
    assert!(labelled(cx, world.main, "Browser: Open in Devices window"));
    world.click(cx, world.main, "right-panel-add-browser-last-window");
    assert_eq!(
        world.kinds(cx, &second),
        [RightPanelTab::Device, RightPanelTab::Browser]
    );

    // Any kind any number of times, also in one window.
    world.add(cx, &second, RightPanelTab::Device);
    assert_eq!(
        world.kinds(cx, &second),
        [
            RightPanelTab::Device,
            RightPanelTab::Browser,
            RightPanelTab::Device
        ]
    );
    assert_eq!(world.groups(cx).len(), 2);

    // A tab's menu names the windows used last, the last one first.
    world.select_tab(cx, addon(MISSION_CONTROL_ADDON_ID));
    let words = world.tab_menu(cx);
    assert_eq!(words.len(), 4, "{words:?}");
    assert_eq!(words[0], "Open in new window");
    assert_eq!(words[1], "Open in Devices window");
    assert_eq!(words[3], "Close tab");
    assert!(
        world
            .bounds(cx, world.main, "panel-tab-menu-window-1")
            .is_some()
    );
    world.click(cx, world.main, "panel-tab-menu-window-1");
    assert_eq!(
        world.kinds(cx, &first),
        [RightPanelTab::Browser, addon(MISSION_CONTROL_ADDON_ID)],
        "the window used before, which is the last used one now"
    );
    assert_eq!(world.groups(cx)[0], first);

    // What belongs to a thread offers no window.
    for kind in [
        RightPanelTab::Terminal,
        RightPanelTab::Files,
        RightPanelTab::Diff,
        addon(LINKED_ITEMS_ADDON_ID),
    ] {
        world.select_tab(cx, kind.clone());
        assert_eq!(world.tab_menu(cx), ["Close tab"], "{kind:?}");
        world.press(cx, world.main, "escape");
        assert_eq!(
            world.bounds(cx, world.main, "panel-tab-menu"),
            None,
            "Escape closes the menu"
        );
        world.update(cx, |app, cx| {
            app.open_in_window(kind, &WindowTarget::New, cx)
        });
        assert_eq!(world.groups(cx).len(), 2, "and nothing opens one");
    }
}

#[gpui_kit::test]
fn window_panels_ignore_the_shown_thread(cx: &mut TestAppContext) {
    let service = AutoService::new();
    cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
    script_pages(cx, true);
    let world = World::new(cx);
    world.select_tab(cx, addon(MISSION_CONTROL_ADDON_ID));
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    let (handle, view) = world.window(cx, &group).expect("its window");
    let (_, panel) = world.panels(cx, &group);
    let page = cx
        .read(|cx| view.read(cx).web_page_for_test(&panel))
        .expect("its page");

    let context = cx.read(|cx| page.read(cx).context_for_test().clone());
    assert_eq!(of_a_thread(&context), [const { None }; 6]);
    assert_eq!(context.owner_key, panel.as_str());
    assert_eq!(crate::panels::owner_of_page_key(&context.owner_key), None);
    assert_eq!(
        context.requests_scope,
        Some(conn_api_client::store::ApiProjectScope::general())
    );
    let mcp = cx.read(|cx| page.read(cx).mcp_context_for_test().cloned());
    let mcp = mcp.expect("General's scope");
    assert_eq!(mcp.scope, crate::panels::McpEditorScope::General);
    assert_eq!((mcp.thread_id, mcp.project_id), (None, None));
    assert!(!cx.read(|cx| page.read(cx).offers_annotator_for_test(cx)));

    // Another thread of another project shows: nothing changes for the page.
    world.update(cx, |app, cx| app.select_thread(OTHER, cx));
    let after = cx.read(|cx| page.read(cx).context_for_test().clone());
    assert_eq!(after, context);
    let same = cx.read(|cx| view.read(cx).web_page_for_test(&panel));
    assert_eq!(same.as_ref(), Some(&page), "the same page");

    // What needs a thread is refused, and nothing reaches the one on screen.
    let composer = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let chat = world.app.read(cx).chat_for_test();
            let composer = chat.read(cx).composer_for_test();
            composer.read(cx).draft_text_for_test(cx)
        })
    };
    let typed = composer(cx);
    let shown = world.thread_tabs(cx);
    let session = cx.read(|cx| page.read(cx).session_id()).expect("a session");
    let file = json!({"changeType": "change", "oldPath": "a.rs", "newPath": "a.rs",
                      "binary": false});
    let code = json!({"action": "openPullRequestCode", "environmentId": ENV,
                      "projectId": "proj-other", "host": "github.com", "repository": "acme/app",
                      "number": 7, "baseSha": "a".repeat(40), "headSha": "b".repeat(40),
                      "file": file});
    let prompt = json!({"action": "sendPrompt", "prompt": "synthetic prompt"});
    for (id, action) in [(1, prompt), (2, code)] {
        post(&service, id, session, &action);
        world.settle(cx);
        let (status, body) = forward_reply(&service, id).expect("an answer");
        assert_eq!(status, 403, "request {id}: {body}");
        assert_eq!(body["error"], NO_THREAD, "request {id}");
    }
    assert_eq!(composer(cx), typed);
    assert_eq!(world.thread_tabs(cx), shown);
    assert!(!cx.read(|cx| {
        let panel = world.app.read(cx).right_panel_for_test();
        panel.read(cx).diff_mounted_for_test()
    }));

    // A new tab opens here, behind the page when it asks for that.
    let act = |cx: &mut TestAppContext, action: Value| {
        let action: HostPanelAction = serde_json::from_value(action).expect("an action");
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.act_for_test(&panel, &action, window, cx)
            });
        })
        .expect("its window");
        world.settle(cx);
    };
    act(
        cx,
        json!({"action": "openTab", "url": "https://docs.example/", "background": true}),
    );
    let (panels, active) = world.panels(cx, &group);
    assert_eq!(panels.len(), 2);
    assert_eq!(active, panel, "behind");
    let saved = cx.read(|cx| {
        let groups = world.app.read(cx).panel_groups_for_test();
        let group = groups.read(cx).get().group(&group).expect("it").clone();
        group.panels()[1].destination().cloned()
    });
    assert_eq!(saved, Destination::url("https://docs.example/"));
    assert_eq!(world.thread_tabs(cx), shown, "none in the thread");

    // A task agent opens in the main window.
    act(
        cx,
        json!({"action": "openTaskAgent", "environmentId": ENV, "threadId": THREAD}),
    );
    let selected = cx.read(|cx| world.app.read(cx).layout().selected_thread_id.clone());
    assert_eq!(selected.as_deref(), Some(THREAD));
    assert_eq!(world.panels(cx, &group).0.len(), 2);
}

/// The route every pull request takes: this window's Mission Control proves it, and the thread's
/// stays where it is.
#[gpui_kit::test]
fn a_pull_request_opens_in_its_own_window(cx: &mut TestAppContext) {
    let service = AutoService::new();
    cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
    script_pages(cx, true);
    let world = World::new(cx);
    world.select_tab(cx, addon(MISSION_CONTROL_ADDON_ID));
    let group = world.open(cx, addon(TOKENS));
    let (_, view) = world.window(cx, &group).expect("its window");
    let (_, asking) = world.panels(cx, &group);
    let page = cx
        .read(|cx| view.read(cx).web_page_for_test(&asking))
        .expect("its page");
    let session = cx.read(|cx| page.read(cx).session_id()).expect("a session");
    let action = json!({"action": "openPullRequest", "host": "github.com",
                        "repository": "acme/app", "number": 7,
                        "url": "https://github.com/acme/app/pull/7"});
    post(&service, 1, session, &action);
    let began = std::time::Instant::now();
    let reply = loop {
        cx.executor().advance_clock(Duration::from_millis(250));
        world.settle(cx);
        let reply = forward_reply(&service, 1);
        if let Some(reply) = reply {
            break reply;
        }
        assert!(began.elapsed() < Duration::from_secs(10), "no answer");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(reply, (200, json!({"ok": true})));
    let (panels, active) = world.panels(cx, &group);
    assert_eq!(panels.len(), 2);
    assert_eq!(panels[1], (active, addon(MISSION_CONTROL_ADDON_ID)));
    // Pages without a thread share the document of "".
    let document = document("");
    assert_eq!(
        locked(&document).shows.as_deref(),
        Some("\"acme/app\"#7"),
        "the window's page"
    );
    let threads = super::mission_control_pr::document(THREAD);
    assert!(locked(&threads).calls.is_empty(), "not the thread's");
}

#[gpui_kit::test]
fn window_layout_matches_the_design(cx: &mut TestAppContext) {
    use crate::panels::window::{BAR_HEIGHT_PX, FIRST_TAB_PX, MIN_SIZE_PX, TRAFFIC_LIGHT_PX};

    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Browser);
    let (handle, view) = world.window(cx, &group).expect("its window");
    let viewport = cx
        .update_window(handle, |_, window, _| window.viewport_size())
        .expect("its window");
    assert_eq!(viewport, size(px(1000.0), px(720.0)), "the first window");

    // The system's 14px button at this place has its centre 20px and 18px in, right over Back.
    assert_eq!(TRAFFIC_LIGHT_PX.0 + 7.0, 20.0);
    assert_eq!(TRAFFIC_LIGHT_PX.1 + 7.0, BAR_HEIGHT_PX / 2.0);
    let back = world.bounds(cx, handle, "browser-nav-back").expect("Back");
    assert_eq!(back.center().x, px(20.0), "{back:?}");
    assert_eq!(MIN_SIZE_PX, (360.0, 280.0));

    let bar = world
        .bounds(cx, handle, "panel-window-bar")
        .expect("the bar");
    assert_eq!(
        bar,
        Bounds::new(point(px(0.0), px(0.0)), size(px(1000.0), px(36.0)))
    );
    // One panel is the title: no cross and no menu, and its icon stands where a tab's does.
    let title = world
        .bounds(cx, handle, "right-panel-tab-0")
        .expect("title");
    assert_eq!(title.left(), px(FIRST_TAB_PX));
    assert_eq!(FIRST_TAB_PX, 82.0);
    assert_eq!((title.top(), title.size.height), (px(4.0), px(28.0)));
    assert_eq!(world.bounds(cx, handle, "right-panel-tab-close-0"), None);
    let add = world.bounds(cx, handle, "right-panel-add-btn").expect("+");
    assert_eq!(add.size, size(px(28.0), px(28.0)));
    assert_eq!(add.left(), title.right() + px(4.0));

    // The card: right under the bar, 2px inside the window beside and below, and what draws up to
    // its edges is cut by its 14px corners.
    let card = world.bounds(cx, handle, "panel-window-card").expect("card");
    let expected = Bounds::from_corners(point(px(2.0), px(36.0)), point(px(998.0), px(718.0)));
    assert_eq!(card, expected);
    let corners = cx.read(|cx| view.read(cx).card_corners_for_test(card));
    assert_eq!(corners, gpui_kit::Corners::all(px(14.0)));
    let page = Bounds::from_corners(point(px(2.0), px(80.0)), card.bottom_right());
    let corners = cx.read(|cx| view.read(cx).card_corners_for_test(page));
    assert_eq!(
        (corners.top_left, corners.bottom_left, corners.bottom_right),
        (px(0.0), px(14.0), px(14.0)),
        "a page under a panel's own bar"
    );

    // A second panel makes tabs of them. Nothing moves for it.
    world.add(cx, &group, RightPanelTab::Device);
    let first = world
        .bounds(cx, handle, "right-panel-tab-0")
        .expect("a tab");
    let second = world
        .bounds(cx, handle, "right-panel-tab-1")
        .expect("a tab");
    assert_eq!(first.origin, title.origin);
    assert_eq!(second.left(), first.right() + px(4.0));
    assert!(
        world
            .bounds(cx, handle, "right-panel-tab-close-0")
            .is_some()
    );

    // ⌘B hides this window's bar only, and the card is 2px from the top then.
    let sidebar = cx.read(|cx| world.app.read(cx).layout().sidebar_open);
    world.press(cx, handle, "cmd-b");
    assert_eq!(world.bounds(cx, handle, "panel-window-bar"), None);
    let card = world.bounds(cx, handle, "panel-window-card").expect("card");
    let expected = Bounds::from_corners(point(px(2.0), px(2.0)), point(px(998.0), px(718.0)));
    assert_eq!(card, expected);
    let grip = world
        .bounds(cx, handle, "panel-window-handle")
        .expect("grip");
    assert_eq!(grip.size, size(px(1000.0), px(4.0)));
    world.press(cx, handle, "cmd-b");
    assert!(world.bounds(cx, handle, "panel-window-bar").is_some());
    let now = cx.read(|cx| world.app.read(cx).layout().sidebar_open);
    assert_eq!(now, sidebar, "the thread list is the main window's");

    // Many tabs scroll; the "+" and the bare end stay in the smallest window.
    for _ in 0..6 {
        world.add(cx, &group, RightPanelTab::Device);
    }
    cx.simulate_window_resize(handle, size(px(360.0), px(280.0)));
    world.settle(cx);
    let add = world.bounds(cx, handle, "right-panel-add-btn").expect("+");
    assert!(add.right() <= px(360.0 - 28.0), "{add:?}");
    let open = world.bounds(cx, handle, "right-panel-tab-7").expect("open");
    assert!(
        open.left() >= px(82.0) && open.right() <= add.left(),
        "{open:?}"
    );
}

/// The colours of the bar: the shell's own, and in dark lighter muted names than elsewhere.
#[test]
fn a_windows_bar_has_the_shells_colours() {
    use crate::panels::chrome::{muted_on_outer_shell, muted_on_window_bar, outer_shell_fill};
    let dark = crate::panels::shots::tokens_for("dark-mono");
    assert_eq!(
        muted_on_window_bar(&dark),
        conn_theme::Rgba::hex(0x00bc_bec0)
    );
    assert!(outer_shell_fill(&dark).a < 1.0, "glass");
    assert_ne!(
        muted_on_outer_shell(&dark, dark.muted_foreground),
        muted_on_window_bar(&dark),
        "the main window keeps its own"
    );
    let light = conn_theme::builtin_themes()
        .into_iter()
        .map(|theme| conn_theme::Tokens::derive(&theme))
        .find(|tokens| tokens.appearance == conn_theme::Appearance::Light)
        .expect("a light theme");
    assert_eq!(outer_shell_fill(&light).a, 1.0, "opaque");
    assert_eq!(
        muted_on_window_bar(&light),
        muted_on_outer_shell(&light, light.muted_foreground)
    );
}

#[gpui_kit::test]
fn app_changes_reach_every_window(cx: &mut TestAppContext) {
    script_pages(cx, true);
    let world = World::new(cx);
    let groups = [
        world.open(cx, addon(MISSION_CONTROL_ADDON_ID)),
        world.open(cx, addon(TOKENS)),
    ];
    let page = |cx: &mut TestAppContext, group: &WindowGroupId| {
        let (_, view) = world.window(cx, group).expect("its window");
        let (_, panel) = world.panels(cx, group);
        cx.read(|cx| view.read(cx).web_page_for_test(&panel))
    };
    let first = page(cx, &groups[0]).expect("a page");

    // The theme.
    world.update(cx, |app, cx| {
        assert!(app.set_theme("dark-mono", cx));
    });
    let expected = crate::panels::shots::tokens_for("dark-mono");
    for group in &groups {
        let (_, view) = world.window(cx, group).expect("its window");
        assert_eq!(
            cx.read(|cx| view.read(cx).links_for_test().tokens.clone()),
            expected
        );
        let page = page(cx, group).expect("a page");
        let theme = cx.read(|cx| page.read(cx).theme_payload_for_test());
        assert_eq!(theme, crate::panels::web_panel::theme_payload(&expected));
    }

    // Another profile gets pages of its own and never this one's, and both windows stay.
    let key = cx.read(|cx| first.read(cx).owner_panel_key().to_owned());
    world.register(cx, 2);
    assert_eq!(world.open_windows(cx), 2);
    let other = page(cx, &groups[0]).expect("a page of the other profile");
    assert_ne!(other, first);
    assert_ne!(
        cx.read(|cx| other.read(cx).owner_panel_key().to_owned()),
        key
    );
    assert!(!cx.read(|cx| first.read(cx).is_visible(cx)), "put away");
    world.register(cx, 1);
    assert_eq!(page(cx, &groups[0]), Some(first), "back as it was left");

    // A registration that goes takes its page, and the place says why it is empty.
    world.update(cx, |app, cx| app.set_panel_addons_for_test(Vec::new(), cx));
    for group in &groups {
        assert_eq!(page(cx, group), None);
    }
    let (handle, view) = world.window(cx, &groups[1]).expect("its window");
    assert!(world.bounds(cx, handle, "panel-window-missing").is_some());
    let says = cx.read(|cx| view.read(cx).missing_for_test("token-usage"));
    assert_eq!(says, "Add-on panel \"token-usage\" is not installed.");
    world.update(cx, |app, cx| {
        app.reload_panel_addons(cx);
    });
    for group in &groups {
        assert!(page(cx, group).is_some(), "registered again");
    }
}

/// The pages of one profile are out of the other's sight, a Browser's and an address that did not
/// load yet included, and what they still do changes nothing in the other's windows.
#[gpui_kit::test]
fn another_profile_never_sees_this_ones_browser(cx: &mut TestAppContext) {
    script_pages(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Browser);
    let (handle, view) = world.window(cx, &group).expect("its window");
    let (_, tab) = world.panels(cx, &group);
    let browser = |cx: &mut TestAppContext| {
        cx.read(|cx| view.read(cx).browser_for_test(&tab))
            .expect("a page")
    };
    let mine = browser(cx);
    cx.update(|cx| mine.update(cx, |page, cx| page.navigate("https://mine.example/", cx)));
    let action = json!({"action": "openTab", "url": "https://waits.example/", "background": true});
    let action: HostPanelAction = serde_json::from_value(action).expect("an action");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.act_for_test(&tab, &action, window, cx));
    })
    .expect("its window");
    world.settle(cx);
    let places = |cx: &mut TestAppContext| -> Vec<Option<Destination>> {
        cx.read(|cx| {
            let groups = world.app.read(cx).panel_groups_for_test();
            let group = groups.read(cx).get().group(&group).expect("it").clone();
            let panels = group.panels().iter();
            panels.map(|panel| panel.destination().cloned()).collect()
        })
    };
    let before = places(cx);
    assert_eq!(before[1], Destination::url("https://waits.example/"));

    world.register(cx, 2);
    let theirs = browser(cx);
    assert_ne!(theirs, mine);
    assert_eq!(
        cx.read(|cx| theirs.read(cx).target_url().to_owned()),
        "about:blank"
    );
    assert_eq!(places(cx), [None, None], "nor where they were");
    world.click_tab(cx, handle, 1);
    let (panels, _) = world.panels(cx, &group);
    let second = cx.read(|cx| view.read(cx).browser_for_test(&panels[1].0));
    let second = second.expect("a page");
    assert_eq!(
        cx.read(|cx| second.read(cx).target_url().to_owned()),
        "about:blank"
    );
    cx.update(|cx| {
        mine.update(cx, |page, cx| {
            page.address_changed_for_test("https://mine.example/late", cx);
        });
    });
    world.settle(cx);
    assert_eq!(places(cx), [None, None], "a late address of a hidden page");

    world.register(cx, 1);
    assert_eq!(browser(cx), mine);
    let after = places(cx);
    assert_eq!(after[1], before[1], "the waiting tab still waits");
}

#[gpui_kit::test]
fn a_hidden_page_stops_painting_and_a_closed_one_ends(cx: &mut TestAppContext) {
    let service = AutoService::new();
    cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
    script_pages(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    let (handle, view) = world.window(cx, &group).expect("its window");
    let (_, panel) = world.panels(cx, &group);
    let page = cx
        .read(|cx| view.read(cx).web_page_for_test(&panel))
        .expect("its page");
    let session = cx.read(|cx| page.read(cx).session_id()).expect("a session");
    assert!(cx.read(|cx| page.read(cx).is_visible(cx)));

    world.add(cx, &group, RightPanelTab::Device);
    assert!(
        !cx.read(|cx| page.read(cx).is_visible(cx)),
        "behind Devices"
    );
    let (_, devices) = world.panels(cx, &group);
    let device = cx
        .read(|cx| view.read(cx).device_for_test(&devices))
        .expect("Devices");
    cx.read(|cx| {
        let device = device.read(cx);
        assert!(device.is_visible() && device.screen_owner().is_none());
        assert!(!device.annotates_for_test(), "no pin is offered");
    });

    // A tab shows its panel as soon as it is pressed; its page is the one from before.
    world.click_tab(cx, handle, 0);
    assert!(cx.read(|cx| page.read(cx).is_visible(cx)));
    assert!(!cx.read(|cx| device.read(cx).is_visible()));

    // Closing the tab ends the page's session and what it may do on the Nodes.
    world.press(cx, handle, "cmd-w");
    let (panels, active) = world.panels(cx, &group);
    assert_eq!((panels.len(), active), (1, devices));
    assert!(!cx.read(|cx| view.read(cx).has_page_for_test(&panel)));
    assert!(service.sent().iter().any(|sent| matches!(
        sent,
        ShellToService::RevokeNodes { session_id, .. } if *session_id == session
    )));
}

#[gpui_kit::test]
fn cmd_w_closes_the_tab_then_the_window(cx: &mut TestAppContext) {
    QUITS.set(0);
    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Browser);
    world.add(cx, &group, RightPanelTab::Device);
    let (handle, _) = world.window(cx, &group).expect("its window");

    world.press(cx, handle, "cmd-w");
    assert_eq!(
        world.kinds(cx, &group),
        [RightPanelTab::Browser],
        "the shown one closed, the window stays with the other"
    );
    assert!(cx.update(|cx| cx.windows().contains(&handle)));

    world.press(cx, handle, "cmd-w");
    assert!(world.groups(cx).is_empty(), "the group is forgotten");
    assert_eq!(world.open_windows(cx), 0);
    assert!(!cx.update(|cx| cx.windows().contains(&handle)));
    assert_eq!(QUITS.get(), 0);

    // The main window quits, whatever else is open, and forgets nothing.
    let group = world.open(cx, RightPanelTab::Browser);
    world.press(cx, world.main, "cmd-w");
    assert_eq!(QUITS.get(), 1);
    assert_eq!(world.groups(cx), [group]);
}

/// The "+" of a window: the six designed panels in their order, then the other web panels, and a
/// chosen one is always new.
#[gpui_kit::test]
fn a_windows_add_menu_lists_the_six_then_other_web_panels(cx: &mut TestAppContext) {
    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Browser);
    let (handle, view) = world.window(cx, &group).expect("its window");
    let rows = cx.read(|cx| window_menu_items(&view.read(cx).links_for_test().addons));
    let names: Vec<_> = rows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(
        names[..6],
        [
            "Mission Control",
            "Browser",
            "Database",
            "MCP",
            "API",
            "Devices"
        ]
    );
    assert!(names[6..].contains(&"Token usage"), "{names:?}");
    assert!(!names.contains(&"Linked items"), "{names:?}");

    world.click(cx, handle, "right-panel-add-btn");
    world.click(cx, handle, "right-panel-add-Browser");
    assert_eq!(
        world.kinds(cx, &group),
        [RightPanelTab::Browser, RightPanelTab::Browser]
    );
    let (panels, active) = world.panels(cx, &group);
    assert_eq!(panels[1].0, active, "the new one, at the end, shows");
    assert_eq!(world.bounds(cx, handle, "right-panel-add-menu"), None);

    // The keys of another window are not for the thread that shows.
    let thread = cx.read(|cx| world.app.read(cx).layout().selected_thread_id.clone());
    world.press(cx, handle, "cmd-1");
    let after = cx.read(|cx| world.app.read(cx).layout().selected_thread_id.clone());
    assert_eq!(after, thread);
}

fn groups_file(dir: &Path) -> PathBuf {
    dir.join(PANEL_WINDOWS_FILE_NAME)
}

fn quit(cx: &mut TestAppContext, world: World) {
    let saved = world.update(cx, |app, cx| app.quit_saves_for_test(cx));
    cx.foreground_executor().block_test(saved);
    let windows = cx.update(|cx| cx.windows());
    for window in windows {
        let _ = cx.update_window(window, |_, window, _| window.remove_window());
    }
    drop(world);
    cx.run_until_parked();
}

#[gpui_kit::test]
fn panel_windows_come_back_after_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a folder");
    let world = World::saving(cx, dir.path());
    let first = world.open(cx, addon(TOKENS));
    world.add(cx, &first, RightPanelTab::Device);
    let second = world.open(cx, RightPanelTab::Device);
    let closed = world.open(cx, RightPanelTab::Device);

    // A page's address, another active tab, a hidden bar, and a place on a second display.
    let (handle, _) = world.window(cx, &first).expect("its window");
    world.update(cx, |app, cx| {
        let groups = app.panel_groups_for_test();
        groups.update(cx, |groups, cx| {
            groups.change(cx, |groups| {
                let page = Destination::url("https://docs.example/guide");
                groups
                    .open(&second, RightPanelTab::Browser, page)
                    .expect("a browser");
                let panel = groups.group(&second).expect("it").panels()[0].id().clone();
                groups.select(&panel);
            });
        });
    });
    world.press(cx, handle, "cmd-b");
    let (closing, _) = world.window(cx, &closed).expect("its window");
    world.press(cx, closing, "cmd-w");
    let elsewhere = conn_state::GroupWindowBounds {
        mode: conn_state::GroupWindowMode::Windowed,
        x: 120.0,
        y: 90.0,
        width: 640.0,
        height: 480.0,
        display_uuid: Some("a-second-display".to_owned()),
    };
    let before = cx.read(|cx| {
        let groups = world.app.read(cx).panel_groups_for_test();
        groups.read(cx).get().clone()
    });
    quit(cx, world);
    let file = groups_file(dir.path());
    let saved = std::fs::read_to_string(&file).expect("saved");
    let mut saved = WindowGroups::from_json(&saved).expect("readable");
    let ids = |groups: &WindowGroups| -> Vec<WindowGroupId> {
        groups.groups().iter().map(|g| g.id().clone()).collect()
    };
    assert_eq!(ids(&saved), ids(&before), "a closed window stays closed");
    assert!(!ids(&saved).contains(&closed));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).expect("it").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "private");
    }
    // The test platform has one display, so this window was on one that is gone now.
    saved.set_window(&second, elsewhere);
    std::fs::write(&file, saved.to_json()).expect("written");

    let world = World::saving(cx, dir.path());
    assert_eq!(world.open_windows(cx), 2);
    let groups = cx.read(|cx| {
        let groups = world.app.read(cx).panel_groups_for_test();
        groups.read(cx).get().clone()
    });
    for id in [&first, &second] {
        let (was, is) = (saved.group(id).expect("it"), groups.group(id).expect("it"));
        assert_eq!(is.panels(), was.panels());
        assert_eq!(is.active().id(), was.active().id());
        assert_eq!(is.bar_hidden(), was.bar_hidden());
    }
    assert!(groups.group(&first).expect("it").bar_hidden());
    let (handle, _) = world.window(cx, &first).expect("its window");
    assert_eq!(world.bounds(cx, handle, "panel-window-bar"), None);
    // The page loads where it was, once its tab shows.
    let (handle, view) = world.window(cx, &second).expect("its window");
    world.click_tab(cx, handle, 1);
    let (_, browser) = world.panels(cx, &second);
    let browser = cx
        .read(|cx| view.read(cx).browser_for_test(&browser))
        .expect("its page");
    cx.read(|cx| {
        let browser = browser.read(cx);
        assert_eq!(browser.target_url(), "https://docs.example/guide");
        assert!(!browser.is_used(), "restored, not visited");
        assert!(!browser.offers_annotator_for_test(), "no pin is offered");
    });
    // The display is gone: the window is whole on an attached one, in its size.
    let placed = cx
        .update_window(handle, |_, window, cx| {
            let display = window.display(cx).expect("a display").bounds();
            (window.bounds(), display)
        })
        .expect("its window");
    assert_eq!(placed.0.size, size(px(640.0), px(480.0)));
    assert!(placed.1.contains(&placed.0.origin), "{placed:?}");
    assert!(placed.1.contains(&placed.0.bottom_right()), "{placed:?}");
}

/// Where a saved window goes, with its display attached and without it.
#[test]
fn a_window_returns_to_its_display_while_that_is_attached() {
    use crate::session_state::{DisplayRect, SavedWindowBounds, clamp_window_bounds};
    let display = |uuid: &str, is_primary| DisplayRect {
        uuid: Some(uuid.to_owned()),
        x: 0.0,
        y: 25.0,
        width: 1440.0,
        height: 875.0,
        is_primary,
    };
    let saved = SavedWindowBounds::from_group(&conn_state::GroupWindowBounds {
        mode: conn_state::GroupWindowMode::Windowed,
        x: 300.0,
        y: 200.0,
        width: 1000.0,
        height: 720.0,
        display_uuid: Some("second".to_owned()),
    });
    let both = [display("first", true), display("second", false)];
    let placed = clamp_window_bounds(&saved, &both, 360.0, 280.0).expect("a place");
    assert_eq!(placed.display_index, 1);
    assert_eq!((placed.x, placed.y), (300.0, 180.0), "whole on the display");
    let placed = clamp_window_bounds(&saved, &both[..1], 360.0, 280.0).expect("a place");
    assert_eq!(placed.display_index, 0);
    assert_eq!(saved.clone().into_group().display_uuid, saved.display_uuid);
}

#[gpui_kit::test]
fn a_broken_groups_file_never_stops_the_launch(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a folder");
    let file = groups_file(dir.path());
    std::fs::write(&file, b"{\"version\":1,\"groups\":[\xff").expect("written");
    let world = World::saving(cx, dir.path());
    assert_eq!(world.open_windows(cx), 0);
    assert!(file.with_extension("json.bak").exists(), "set aside");
    world.open(cx, RightPanelTab::Device);
    quit(cx, world);
    let saved = std::fs::read_to_string(&file).expect("saved again");
    assert!(WindowGroups::from_json(&saved).is_some());

    // One group nobody can read and a panel that is not registered: the rest comes back.
    let mut groups = WindowGroups::from_json(&saved).expect("readable");
    let gone = groups
        .open_group(addon("gone-panel"), None)
        .expect("a group")
        .id()
        .clone();
    let mut json: Value = serde_json::from_str(&groups.to_json()).expect("json");
    let list = json["groups"].as_array_mut().expect("groups");
    list.insert(1, json!({"id": "group-unreadable", "panels": 7}));
    std::fs::write(&file, json.to_string()).expect("written");
    let world = World::saving(cx, dir.path());
    assert_eq!(world.open_windows(cx), 2);
    let (handle, view) = world.window(cx, &gone).expect("its window");
    assert!(world.bounds(cx, handle, "panel-window-missing").is_some());
    let says = cx.read(|cx| view.read(cx).missing_for_test("gone-panel"));
    assert_eq!(says, "Add-on panel \"gone-panel\" is not installed.");
}

/// Two panels of a kind in one window have a page each, known by its panel.
#[gpui_kit::test]
fn two_panels_of_a_kind_are_apart(cx: &mut TestAppContext) {
    script_pages(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    world.add(cx, &group, addon(MISSION_CONTROL_ADDON_ID));
    let (_, view) = world.window(cx, &group).expect("its window");
    let (panels, _) = world.panels(cx, &group);
    let pages: Vec<_> = panels
        .iter()
        .map(|(id, _)| {
            cx.read(|cx| view.read(cx).web_page_for_test(id))
                .expect("a page")
        })
        .collect();
    assert_ne!(pages[0], pages[1]);
    let keys: Vec<_> = pages
        .iter()
        .map(|page| cx.read(|cx| page.read(cx).context_for_test().owner_key.clone()))
        .collect();
    assert_eq!(keys, [panels[0].0.as_str(), panels[1].0.as_str()]);
}

impl World {
    fn open_windows(&self, cx: &mut TestAppContext) -> usize {
        cx.read(|cx| self.app.read(cx).open_panel_windows_for_test())
    }

    fn click_tab(&self, cx: &mut TestAppContext, window: AnyWindowHandle, place: usize) {
        let tab = format!("right-panel-tab-{place}-");
        let at = self.bounds(cx, window, &tab).expect("the tab").center();
        cx.update_window(window, |_, window, cx| {
            window.pointer_down(at, gpui_kit::MouseButton::Left, cx);
            window.pointer_up(at, gpui_kit::MouseButton::Left, cx);
        })
        .expect("the window");
        self.settle(cx);
    }
}
