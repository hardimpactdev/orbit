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

pub(super) const ENV: &str = "env-a";
pub(super) const THREAD: &str = "thread-selected";
pub(super) const OTHER: &str = "thread-other";
pub(super) const TOKENS: &str = "token-usage";

pub(super) fn addon(id: &str) -> RightPanelTab {
    RightPanelTab::Addon(id.to_owned())
}

fn registration(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "driver": "orbit", "url": format!("https://{id}.orbit.test/"),
           "capabilities": ["api.send"], "webmcp": true})
}

pub(super) struct World {
    pub(super) main: AnyWindowHandle,
    pub(super) app: Entity<ConnMacApp>,
    version: std::cell::Cell<i64>,
}

impl World {
    /// The app on [`THREAD`], with Mission Control, Linked items and one more web panel.
    pub(super) fn new(cx: &mut TestAppContext) -> Self {
        let (main, app) = mount_app(cx);
        Self::with(cx, main, app)
    }

    /// The same, saving in `dir`.
    pub(super) fn saving(cx: &mut TestAppContext, dir: &Path) -> Self {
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
    pub(super) fn register(&self, cx: &mut TestAppContext, profile: i64) {
        self.register_with(cx, profile, &[]);
    }

    /// The same, with the web panels `more` too.
    pub(super) fn register_with(&self, cx: &mut TestAppContext, profile: i64, more: &[&str]) {
        self.version.set(self.version.get() + 1);
        let mut rows = vec![
            registration(MISSION_CONTROL_ADDON_ID, "Mission Control"),
            registration(LINKED_ITEMS_ADDON_ID, "Linked items"),
            registration(TOKENS, "Token usage"),
        ];
        rows.extend(more.iter().map(|id| registration(id, id)));
        let rows = Value::Array(rows);
        let fetch = crate::orbit_sync::tests::panel_fetch(profile, self.version.get(), rows);
        self.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        });
    }

    pub(super) fn update<R>(
        &self,
        cx: &mut TestAppContext,
        change: impl FnOnce(&mut ConnMacApp, &mut gpui_kit::Context<'_, ConnMacApp>) -> R,
    ) -> R {
        let changed = cx.update(|cx| self.app.update(cx, change));
        self.settle(cx);
        changed
    }

    pub(super) fn settle(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        render_frames(cx, self.main);
        for group in self.groups(cx) {
            if let Some((handle, _)) = self.window(cx, &group) {
                render_frames(cx, handle);
            }
        }
    }

    /// The groups, the last used first.
    pub(super) fn groups(&self, cx: &mut TestAppContext) -> Vec<WindowGroupId> {
        cx.read(|cx| {
            let groups = self.app.read(cx).panel_groups_for_test();
            let groups = groups.read(cx).get().groups();
            groups.iter().map(|group| group.id().clone()).collect()
        })
    }

    pub(super) fn window(
        &self,
        cx: &mut TestAppContext,
        group: &WindowGroupId,
    ) -> Option<(AnyWindowHandle, Entity<PanelWindow>)> {
        cx.read(|cx| self.app.read(cx).panel_window_for_test(group))
    }

    /// The panels of `group` in tab order, and the one that shows.
    pub(super) fn panels(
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
    pub(super) fn open(&self, cx: &mut TestAppContext, kind: RightPanelTab) -> WindowGroupId {
        self.update(cx, |app, cx| {
            app.open_in_window(kind, &WindowTarget::New, cx)
        });
        self.groups(cx).first().cloned().expect("a window")
    }

    pub(super) fn add(&self, cx: &mut TestAppContext, group: &WindowGroupId, kind: RightPanelTab) {
        let target = WindowTarget::Group(group.clone());
        self.update(cx, |app, cx| app.open_in_window(kind, &target, cx));
    }

    pub(super) fn thread_tabs(&self, cx: &mut TestAppContext) -> Vec<PanelSurface> {
        cx.read(|cx| self.app.read(cx).right_panel_tabs().tabs().to_vec())
    }

    pub(super) fn select_tab(&self, cx: &mut TestAppContext, kind: RightPanelTab) {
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
                    .bounds();
                // Low on the tab, so the menu leaves the rest of the bar free.
                let at = point(at.center().x, at.bottom() - px(2.0));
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
pub(super) fn of_a_thread(
    context: &crate::panels::web_panel::WebPanelContext,
) -> [Option<String>; 6] {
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

pub(super) fn quit(cx: &mut TestAppContext, world: World) {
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
    // That display is gone now.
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

/// A window saved on a second display is opened there while that is attached, and whole on the
/// other one when it is not. The test platform opens every window on its first display, so this is
/// what the app asks for.
#[gpui_kit::test]
fn a_window_on_a_second_display_is_opened_there(cx: &mut TestAppContext) {
    use crate::session_state::{SavedWindowBounds, place_on_displays};
    let second = gpui_kit::DisplayId::new(2);
    cx.simulate_display_added(second, None);
    let (first, uuid) = cx.update(|cx| {
        let displays = cx.displays();
        let display = displays.iter().find(|display| display.id() == second);
        let uuid = display.expect("attached").uuid().expect("its own id");
        (cx.primary_display().expect("a display").id(), uuid)
    });
    let saved = SavedWindowBounds::from_group(&conn_state::GroupWindowBounds {
        mode: conn_state::GroupWindowMode::Windowed,
        x: 140.0,
        y: 110.0,
        width: 700.0,
        height: 500.0,
        display_uuid: Some(uuid.to_string()),
    });
    let bounds = Bounds::new(point(px(140.0), px(110.0)), size(px(700.0), px(500.0)));
    for display in [second, first] {
        let placed = cx.update(|cx| place_on_displays(&saved, 360.0, 280.0, cx));
        let expected = gpui_kit::WindowBounds::Windowed(bounds);
        assert_eq!(placed, Some((expected, Some(display))));
        cx.simulate_display_removed(second);
    }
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
    pub(super) fn open_windows(&self, cx: &mut TestAppContext) -> usize {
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

/// Presses the left button at `at`.
fn press_at(cx: &mut TestAppContext, window: AnyWindowHandle, at: gpui_kit::Point<Pixels>) {
    press_with(cx, window, at, gpui_kit::MouseButton::Left);
}

fn press_with(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    at: gpui_kit::Point<Pixels>,
    button: gpui_kit::MouseButton,
) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.pointer_move(at, None, cx);
        window.pointer_down(at, button, cx);
        window.pointer_up(at, button, cx);
    })
    .expect("the window");
}

/// The native pages are a profile's as the web pages are: another one starts with its own, and the
/// first gets its SQL, its result and its viewer back. General's connections are this Mac's.
#[gpui_kit::test]
fn another_profile_never_sees_this_ones_native_pages(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a folder");
    let file = dir.path().join("database.json");
    cx.update(|cx| {
        conn_panel_database::DatabasePanel::keep_store_at_for_test(file.clone(), cx);
    });
    let world = World::new(cx);
    let databases = world.open(cx, RightPanelTab::Database);
    let devices = world.open(cx, RightPanelTab::Device);
    let database = |cx: &mut TestAppContext| {
        let (_, view) = world.window(cx, &databases).expect("its window");
        let (_, panel) = world.panels(cx, &databases);
        cx.read(|cx| view.read(cx).database_for_test(&panel))
            .expect("a page")
    };
    let device = |cx: &mut TestAppContext| {
        let (_, view) = world.window(cx, &devices).expect("its window");
        let (_, panel) = world.panels(cx, &devices);
        cx.read(|cx| view.read(cx).device_for_test(&panel))
            .expect("a page")
    };
    let sql = |cx: &mut TestAppContext, page: &Entity<conn_panel_database::DatabasePanel>| {
        cx.read(|cx| page.read(cx).sql_for_test(cx))
    };
    let (mine, my_viewer) = (database(cx), device(cx));
    cx.update(|cx| {
        mine.update(cx, |page, cx| {
            page.add_connection_for_test("shared", cx);
            page.edit_sql_for_test("select 'mine'", cx);
        });
    });
    world.settle(cx);
    assert_eq!(sql(cx, &mine).as_deref(), Some("select 'mine'"));

    world.register(cx, 2);
    let (theirs, their_viewer) = (database(cx), device(cx));
    assert_ne!(theirs, mine, "the query and its result are not on view");
    assert_ne!(their_viewer, my_viewer, "nor the open screen");
    assert!(
        !cx.read(|cx| my_viewer.read(cx).is_visible()),
        "it is put away"
    );
    assert_eq!(sql(cx, &theirs), None, "nothing of the choice or the SQL");
    let names = cx.read(|cx| theirs.read(cx).connection_names_for_test(cx));
    assert!(
        names.contains(&"shared".to_owned()),
        "General's connections"
    );
    cx.update(|cx| {
        theirs.update(cx, |page, cx| {
            page.add_connection_for_test("another", cx);
            page.edit_sql_for_test("select 'theirs'", cx);
        });
    });
    // The fleet still reaches the viewer that shows, and the one put away when it is back.
    let mut fleet = conn_panel_device::DeviceFleet {
        read: 7,
        ..conn_panel_device::DeviceFleet::default()
    };
    fleet.local_node = Some("studio".to_owned());
    let (_, view) = world.window(cx, &devices).expect("its window");
    cx.update(|cx| view.update(cx, |view, cx| view.set_fleet(&fleet, cx)));

    world.register(cx, 1);
    assert_eq!(database(cx), mine);
    assert_eq!(device(cx), my_viewer);
    assert!(cx.read(|cx| my_viewer.read(cx).is_visible()));
    assert_eq!(sql(cx, &mine).as_deref(), Some("select 'mine'"));

    // Each profile's SQL is saved apart, and closing the panel removes both.
    let saved = std::fs::read_to_string(&file).expect("saved");
    assert!(saved.contains("select 'mine'") && saved.contains("select 'theirs'"));
    let (handle, _) = world.window(cx, &databases).expect("its window");
    world.press(cx, handle, "cmd-w");
    let saved = std::fs::read_to_string(&file).expect("saved");
    assert!(!saved.contains("select 'mine'") && !saved.contains("select 'theirs'"));
    assert!(saved.contains("shared"), "General's connections stay");
}

/// A page paints only while its window is on screen: not while that is covered or minimized, and
/// still while another window is in front.
#[gpui_kit::test]
fn a_page_of_a_covered_window_stops_painting(cx: &mut TestAppContext) {
    use gpui_kit::WindowVisibility::{Hidden, Visible};
    script_pages(cx, true);
    let world = World::new(cx);
    let browser = world.open(cx, RightPanelTab::Browser);
    world.add(cx, &browser, RightPanelTab::Browser);
    let groups = [
        browser,
        world.open(cx, addon(MISSION_CONTROL_ADDON_ID)),
        world.open(cx, RightPanelTab::Device),
    ];
    // What the shown page of each window does, and how many others paint behind it.
    let paints = |cx: &mut TestAppContext, group: &WindowGroupId| {
        let (_, view) = world.window(cx, group).expect("its window");
        let (panels, active) = world.panels(cx, group);
        let visible = |cx: &mut TestAppContext, id: &WindowPanelId| {
            cx.read(|cx| {
                let view = view.read(cx);
                view.browser_for_test(id)
                    .map(|page| page.read(cx).visible_for_test())
                    .or_else(|| Some(view.web_page_for_test(id)?.read(cx).is_visible(cx)))
                    .or_else(|| Some(view.device_for_test(id)?.read(cx).is_visible()))
                    .unwrap_or_default()
            })
        };
        let behind = panels.iter().filter(|(id, _)| *id != active);
        let behind = behind.filter(|(id, _)| visible(cx, id)).count();
        (visible(cx, &active), behind)
    };
    for group in &groups {
        let (handle, view) = world.window(cx, group).expect("its window");
        let before = world.panels(cx, group);
        assert_eq!(paints(cx, group), (true, 0));

        // Another window is in front: it goes on, as on a second display.
        cx.update_window(world.main, |_, window, _| window.activate_window())
            .expect("the main window");
        cx.run_until_parked();
        assert_eq!(paints(cx, group), (true, 0), "inactive, and visible");

        cx.simulate_window_visibility_change(handle, Hidden);
        cx.run_until_parked();
        assert_eq!(paints(cx, group), (false, 0), "covered or minimized");
        // Nothing the app hands on meanwhile starts it again.
        world.update(cx, |app, cx| app.select_thread(OTHER, cx));
        cx.update(|cx| {
            let id = before.1.clone();
            view.update(cx, |_, cx| cx.notify());
            let groups = world.app.read(cx).panel_groups_for_test();
            groups.update(cx, |groups, cx| {
                groups.change(cx, |groups| groups.select(&id))
            });
        });
        cx.run_until_parked();
        assert_eq!(paints(cx, group), (false, 0));

        cx.simulate_window_visibility_change(handle, Visible);
        cx.run_until_parked();
        assert_eq!(paints(cx, group), (true, 0), "the same page resumes");
        assert_eq!(world.panels(cx, group), before);
    }
}

/// A web panel that needs a project stays in the thread: neither menu offers it a window, and both
/// offer one for the others.
#[gpui_kit::test]
fn both_menus_agree_on_which_panels_open_in_a_window(cx: &mut TestAppContext) {
    let world = World::new(cx);
    world.open(cx, RightPanelTab::Device);
    let mut project_board = super::panels::registered_mission_control_addon();
    project_board.manifest.id = "project-board".to_owned();
    project_board.manifest.name = "Project board".to_owned();
    project_board.manifest.needs_project = true;
    let mission_control = super::panels::registered_mission_control_addon();
    world.update(cx, |app, cx| {
        app.set_panel_addons_for_test(vec![mission_control, project_board], cx);
    });
    for (kind, name, slug, offered) in [
        (
            addon("project-board"),
            "Project board",
            "addon.project-board",
            false,
        ),
        (
            addon(MISSION_CONTROL_ADDON_ID),
            "Mission Control",
            "addon.orbit",
            true,
        ),
    ] {
        world.select_tab(cx, kind.clone());
        assert!(world.thread_tabs(cx).contains(&PanelSurface::Kind(kind)));
        let words = world.tab_menu(cx);
        assert_eq!(
            words.len(),
            if offered { 3 } else { 1 },
            "{name}: {words:?}"
        );
        world.press(cx, world.main, "escape");
        world.update(cx, |app, cx| {
            app.right_panel_menu_for_test(true, cx);
        });
        let row = world.bounds(cx, world.main, &format!("right-panel-add-{slug}"));
        assert!(row.is_some(), "{name} opens in the thread");
        for button in ["new-window", "last-window"] {
            let button = format!("right-panel-add-{slug}-{button}");
            let shown = world.bounds(cx, world.main, &button).is_some();
            assert_eq!(shown, offered, "{button}");
        }
        world.update(cx, |app, cx| {
            app.right_panel_menu_for_test(false, cx);
        });
    }
}

/// A left press beside a menu closes it, on a page as on another tab, and its letters are only
/// letters again. The menu's own items and its trigger do their one thing.
#[gpui_kit::test]
fn a_press_beside_a_menu_closes_it(cx: &mut TestAppContext) {
    let world = World::new(cx);
    world.update(cx, |app, _| app.run_terminals_on_servers_for_test());
    let group = world.open(cx, RightPanelTab::Browser);
    world.add(cx, &group, RightPanelTab::Device);
    let (handle, _) = world.window(cx, &group).expect("its window");
    let count = |cx: &mut TestAppContext| world.panels(cx, &group).0.len();
    let menu_open =
        |cx: &mut TestAppContext, window, menu: &str| world.bounds(cx, window, menu).is_some();
    let (add, tab) = ("right-panel-add-menu", "panel-tab-menu");
    let page = point(px(600.0), px(600.0));

    // The group's "+" menu: another tab, the shown tab, the page.
    for place in [Some(0), Some(0), None] {
        world.click(cx, handle, "right-panel-add-btn");
        assert!(menu_open(cx, handle, add));
        match place {
            Some(place) => world.click_tab(cx, handle, place),
            None => {
                press_at(cx, handle, page);
                world.settle(cx);
            }
        }
        assert!(!menu_open(cx, handle, add), "{place:?}");
        world.press(cx, handle, "m");
        assert_eq!(count(cx), 2, "{place:?}: its letters open nothing now");
    }
    // Its trigger opens and closes it, and an item opens one panel.
    world.click(cx, handle, "right-panel-add-btn");
    world.click(cx, handle, "right-panel-add-btn");
    assert!(!menu_open(cx, handle, add));
    world.click(cx, handle, "right-panel-add-btn");
    world.click(cx, handle, "right-panel-add-Database");
    assert_eq!(count(cx), 3);
    assert!(!menu_open(cx, handle, add));

    // The menu of a tab, in the group: opened low on the tab, it leaves the bar beside it free.
    let open_tab_menu = |cx: &mut TestAppContext| {
        let at = world
            .bounds(cx, handle, "right-panel-tab-1-")
            .expect("a tab");
        let at = point(at.center().x, at.bottom() - px(2.0));
        cx.update_window(handle, |_, window, cx| {
            window.pointer_down(at, gpui_kit::MouseButton::Right, cx);
            window.pointer_up(at, gpui_kit::MouseButton::Right, cx);
        })
        .expect("the window");
        world.settle(cx);
        assert!(menu_open(cx, handle, tab));
    };
    for place in [Some(0), Some(0), None] {
        open_tab_menu(cx);
        match place {
            Some(place) => world.click_tab(cx, handle, place),
            None => {
                press_at(cx, handle, page);
                world.settle(cx);
            }
        }
        assert!(!menu_open(cx, handle, tab), "{place:?}");
    }
    open_tab_menu(cx);
    world.click(cx, handle, "right-panel-add-btn");
    assert!(!menu_open(cx, handle, tab) && menu_open(cx, handle, add));
    world.click(cx, handle, "right-panel-add-btn");
    open_tab_menu(cx);
    world.click(cx, handle, "panel-tab-menu-close");
    assert_eq!(count(cx), 2, "one tab closed");

    // The menu of a tab over the thread.
    world.select_tab(cx, RightPanelTab::Device);
    world.select_tab(cx, RightPanelTab::Diff);
    let chat = world
        .bounds(cx, world.main, "conn-chat-column")
        .expect("the thread")
        .center();
    world.tab_menu(cx);
    press_at(cx, world.main, chat);
    world.settle(cx);
    assert!(!menu_open(cx, world.main, tab), "a press on the thread");
    world.tab_menu(cx);
    world.click_tab(cx, world.main, 0);
    assert!(!menu_open(cx, world.main, tab), "another tab");
    world.tab_menu(cx);
    world.click(cx, world.main, "right-panel-add-btn");
    assert!(!menu_open(cx, world.main, tab), "the add menu's trigger");
}

/// Content that keeps a press for itself, or covers the window's root, closes an open menu too, and
/// still does its one thing.
#[gpui_kit::test]
fn a_press_that_content_keeps_closes_a_menu(cx: &mut TestAppContext) {
    let world = World::new(cx);
    world.update(cx, |app, _| app.run_terminals_on_servers_for_test());
    let group = world.open(cx, RightPanelTab::Browser);
    world.add(cx, &group, RightPanelTab::Database);
    let (handle, view) = world.window(cx, &group).expect("its window");
    let (add, tab) = ("right-panel-add-menu", "panel-tab-menu");
    let (trigger, picker) = ("db-connection-trigger", "db-connection-menu");
    let shown = |cx: &mut TestAppContext, window, id: &str| world.bounds(cx, window, id).is_some();
    let open = |cx: &mut TestAppContext, menu: &str, place: usize| {
        if menu == add {
            world.click(cx, handle, "right-panel-add-btn");
        } else {
            let tab = format!("right-panel-tab-{place}-");
            let at = world.bounds(cx, handle, &tab).expect("a tab").center();
            press_with(cx, handle, at, gpui_kit::MouseButton::Right);
            world.settle(cx);
        }
        world.bounds(cx, handle, menu).expect("the menu is open")
    };
    // The end of Database's trigger that `menu` leaves free.
    let free_end = |cx: &mut TestAppContext, window, menu: Bounds<Pixels>| {
        let trigger = world.bounds(cx, window, trigger).expect("the trigger");
        let y = trigger.center().y;
        [trigger.left() + px(4.0), trigger.right() - px(4.0)]
            .map(|x| point(x, y))
            .into_iter()
            .find(|at| !menu.contains(at))
            .expect("an end beside the menu")
    };
    let opens_the_picker = |cx: &mut TestAppContext, window, menu: &str, at| {
        assert!(!shown(cx, window, picker));
        press_at(cx, window, at);
        world.settle(cx);
        assert!(!shown(cx, window, menu), "{menu}: closed");
        assert!(shown(cx, window, picker), "{menu}: the picker opened once");
        press_at(cx, window, at);
        world.settle(cx);
        assert!(!shown(cx, window, picker), "and closes as without a menu");
    };

    for menu in [add, tab] {
        let over = open(cx, menu, 1);
        let at = free_end(cx, handle, over);
        opens_the_picker(cx, handle, menu, at);
    }

    // The Browser's error page covers the root, and its new page keeps every button.
    world.click_tab(cx, handle, 0);
    let (panels, _) = world.panels(cx, &group);
    let browser = cx
        .read(|cx| view.read(cx).browser_for_test(&panels[0].0))
        .expect("the browser");
    let page = point(px(500.0), px(600.0));
    for failed in [false, true] {
        if failed {
            let error = conn_web::LoadError {
                url: "https://gone.example/".to_owned(),
                code: -105,
                text: "ERR_NAME_NOT_RESOLVED".to_owned(),
            };
            cx.update(|cx| {
                browser.update(cx, |browser, cx| {
                    browser.commit_url_for_test("https://gone.example/", cx);
                    browser.set_load_error_for_test(Some(error), cx);
                });
            });
            world.settle(cx);
        }
        for menu in [add, tab] {
            for button in [gpui_kit::MouseButton::Left, gpui_kit::MouseButton::Right] {
                assert!(!open(cx, menu, 0).contains(&page));
                press_with(cx, handle, page, button);
                world.settle(cx);
                assert!(!shown(cx, handle, menu), "{menu} {button:?} {failed}");
            }
        }
    }

    // The menu of a tab over the thread.
    world.select_tab(cx, RightPanelTab::Database);
    world.tab_menu(cx);
    let over = world.bounds(cx, world.main, tab).expect("the menu is open");
    let at = free_end(cx, world.main, over);
    opens_the_picker(cx, world.main, tab, at);
    // Its own item acts once.
    let windows = world.groups(cx).len();
    world.tab_menu(cx);
    world.click(cx, world.main, "panel-tab-menu-new-window");
    assert_eq!(world.groups(cx).len(), windows + 1);
    assert!(!shown(cx, world.main, tab));
}

/// Opens the thread's "+" menu with its button, and returns where it is.
fn open_threads_add_menu(world: &World, cx: &mut TestAppContext) -> Bounds<Pixels> {
    world.click(cx, world.main, "right-panel-add-btn");
    let menu = world.bounds(cx, world.main, "right-panel-add-menu");
    menu.expect("the menu is open")
}

/// Database's connection button keeps its press. The thread's "+" menu beside it closes all the
/// same, and the button opens its picker with that one press.
#[gpui_kit::test]
fn a_press_on_databases_picker_closes_the_threads_add_menu(cx: &mut TestAppContext) {
    let world = World::new(cx);
    world.select_tab(cx, RightPanelTab::Database);
    let tabs = world.thread_tabs(cx);
    let shown = |cx: &mut TestAppContext, id: &str| world.bounds(cx, world.main, id).is_some();

    let menu = open_threads_add_menu(&world, cx);
    let button = world
        .bounds(cx, world.main, "db-connection-trigger")
        .expect("the connection button");
    let free_end = point(button.right() - px(4.0), button.center().y);
    assert!(!menu.contains(&free_end), "the menu leaves its end free");
    press_at(cx, world.main, free_end);
    world.settle(cx);
    assert!(!shown(cx, "right-panel-add-menu"), "the press closes it");
    assert!(shown(cx, "db-connection-menu"), "and opens the picker");
    press_at(cx, world.main, free_end);
    world.settle(cx);
    assert!(!shown(cx, "db-connection-menu"), "as without a menu");

    // Its letters are only letters again.
    world.press(cx, world.main, "m");
    assert_eq!(world.thread_tabs(cx), tabs);
}

/// The Browser's new page keeps its presses too. The menu's own button and rows are not beside it:
/// the button closes the menu without opening it again, its padding leaves it open, and a row opens
/// one panel.
#[gpui_kit::test]
fn a_press_on_a_new_browser_page_closes_the_threads_add_menu(cx: &mut TestAppContext) {
    let world = World::new(cx);
    world.select_tab(cx, RightPanelTab::Browser);
    let tabs = world.thread_tabs(cx).len();
    let add = "right-panel-add-menu";
    let shown = |cx: &mut TestAppContext| world.bounds(cx, world.main, add).is_some();

    let menu = open_threads_add_menu(&world, cx);
    let page = world
        .bounds(cx, world.main, "browser-recent-page")
        .expect("the new page");
    let empty = point(page.center().x, page.bottom() - px(40.0));
    assert!(!menu.contains(&empty));
    press_at(cx, world.main, empty);
    world.settle(cx);
    assert!(!shown(cx), "the press closes it");

    open_threads_add_menu(&world, cx);
    world.click(cx, world.main, "right-panel-add-btn");
    assert!(!shown(cx), "its button closes it");
    let menu = open_threads_add_menu(&world, cx);
    press_at(cx, world.main, menu.origin + point(px(2.0), px(20.0)));
    world.settle(cx);
    assert!(shown(cx), "a press on its padding is not beside it");
    world.click(cx, world.main, "right-panel-add-Database");
    assert!(!shown(cx), "a choice closes it");
    let now = world.thread_tabs(cx);
    assert_eq!(now.len(), tabs + 1, "and opens one panel");
    assert!(now.contains(&PanelSurface::Kind(RightPanelTab::Database)));
}

/// Every row of the "+" menu can be reached in the smallest window, however many panels there are.
#[gpui_kit::test]
fn a_long_add_menu_scrolls_inside_the_smallest_window(cx: &mut TestAppContext) {
    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Device);
    let more: Vec<_> = (0..12)
        .map(|place| {
            let mut addon = super::panels::registered_mission_control_addon();
            if place > 0 {
                addon.manifest.id = format!("extra-{place:02}");
                addon.manifest.name = format!("Extra {place:02}");
            }
            addon
        })
        .collect();
    world.update(cx, |app, cx| app.set_panel_addons_for_test(more, cx));
    let (handle, _) = world.window(cx, &group).expect("its window");
    cx.simulate_window_resize(handle, size(px(360.0), px(280.0)));
    world.settle(cx);
    world.click(cx, handle, "right-panel-add-btn");
    let menu = world
        .bounds(cx, handle, "right-panel-add-menu")
        .expect("the menu");
    assert!(
        menu.top() >= px(0.0) && menu.bottom() <= px(280.0),
        "inside the window: {menu:?}"
    );
    let first = world
        .bounds(cx, handle, "right-panel-add-addon.orbit")
        .expect("the first row");
    assert_eq!(first.size.height, px(28.0), "the rows keep their height");
    let last = "right-panel-add-addon.extra-11";
    cx.update_window(handle, |_, window, cx| {
        let delta = gpui_kit::ScrollDelta::Pixels(point(px(0.0), px(-2_000.0)));
        window.scroll("right-panel-add-menu", delta, cx);
    })
    .expect("its window");
    world.settle(cx);
    let row = world.bounds(cx, handle, last).expect("the last row");
    assert!(row.top() >= menu.top() && row.bottom() <= menu.bottom());
    assert_eq!(row.size.height, px(28.0));
    world.click(cx, handle, last);
    assert_eq!(
        world.kinds(cx, &group),
        [RightPanelTab::Device, addon("extra-11")]
    );
}
