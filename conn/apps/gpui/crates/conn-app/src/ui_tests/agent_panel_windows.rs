//! What agents see, open, drive and close by id: the calling thread's tabs, and the panels in
//! windows, which belong to no thread.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use conn_contract::source::{OpenPanel, PanelGroupAnswer, PanelResponseFrame};
use conn_panel_browser::isolated_surface::SurfaceEvent;
use conn_panel_browser::panel_session::{AutoService, PanelSessions};
use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
use conn_state::thread_tabs::Destination;
use conn_state::{
    LINKED_ITEMS_ADDON_ID, MISSION_CONTROL_ADDON_ID, MacSeed, PanelOwner, RightPanelTab,
    WindowGroupId, WindowGroups, WindowPanelId,
};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, oneshot};

use super::panel_windows::{ENV, OTHER, THREAD, TOKENS, World, addon, of_a_thread, quit};
use super::{from_json, linked_mini_shell, panel_request};
use crate::app::panel_windows::PANEL_WINDOWS_FILE_NAME;
use crate::panels::addons::{API_CLIENT_ADDON_ID, MCP_ADDON_ID};
use crate::panels::web_panel::{PAGE_LOAD_WAIT_TIMEOUT, TestPanelPages, WebPanelHost};
use crate::window_buttons::ORDERED_FRONT;

const MINI: &str = "mini";
const MINI_THREAD: &str = "thread-mini";

/// Every call that reached a page, with the page's own key, and what lets a `hold` call end.
struct Pages {
    calls: Mutex<Vec<(String, String, Value)>>,
    go: Semaphore,
}

std::thread_local! {
    static PAGES: RefCell<Arc<Pages>> = RefCell::new(Arc::new(Pages::new()));
}

impl Pages {
    fn new() -> Self {
        Self {
            calls: Mutex::default(),
            go: Semaphore::new(0),
        }
    }

    /// Web pages answer with their own key, `loaded` at once or when the test says.
    fn script(cx: &mut TestAppContext, loaded: bool) -> Arc<Self> {
        cx.executor().allow_parking();
        let pages = Arc::new(Self::new());
        PAGES.with(|slot| *slot.borrow_mut() = Arc::clone(&pages));
        cx.update(|cx| {
            PanelSessions::install(AutoService::new(), None, cx);
            cx.set_global(TestPanelPages {
                make_page: |context| {
                    let pages = PAGES.with(|slot| Arc::clone(&slot.borrow()));
                    let key = context.owner_key.clone();
                    Arc::new(Page { key, pages })
                },
                loaded,
            });
        });
        pages
    }

    /// The pages that ran a tool, with the tool.
    fn ran(&self) -> Vec<(String, String)> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        let calls = calls.iter();
        calls
            .map(|(page, tool, _)| (page.clone(), tool.clone()))
            .collect()
    }
}

struct Page {
    key: String,
    pages: Arc<Pages>,
}

impl Cdp for Page {
    fn send(&self, _method: &str, params: Value) -> CdpFuture {
        let script = params["expression"].as_str().unwrap_or_default();
        let call = script
            .rfind("})(")
            .map(|at| script[at + 3..].trim_end_matches(')'))
            .and_then(|args| serde_json::from_str::<Vec<Value>>(&format!("[{args}]")).ok());
        let Some([Value::String(tool), args, ..]) = call.as_deref() else {
            return Box::pin(async { Ok(json!({"result": {"value": null}})) });
        };
        let (key, tool, args) = (self.key.clone(), tool.clone(), args.clone());
        let pages = Arc::clone(&self.pages);
        Box::pin(async move {
            if tool == "unregistered" {
                let thrown = json!({"exception": {"description": "Error: no tools here"}});
                return Ok(json!({"exceptionDetails": thrown}));
            }
            pages
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((key.clone(), tool.clone(), args));
            if tool == "hold" {
                pages.go.acquire().await.expect("open").forget();
            }
            Ok(json!({"result": {"value": {"page": key}}}))
        })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

type Reply = oneshot::Receiver<PanelResponseFrame>;

impl World {
    /// An agent of `thread` on `environment` (`None`: the primary) asks for `action`.
    fn agent(
        &self,
        cx: &mut TestAppContext,
        (environment, thread): (Option<&str>, &str),
        action: Value,
        focus: bool,
    ) -> Reply {
        let frame = json!({
            "requestId": "r", "threadId": thread, "panel": "addon", "focusWindow": focus,
            "groupAction": action,
        });
        let frame = from_json(frame).expect("a request");
        let reply = cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                app.dispatch_group_action_for_test(frame, environment, cx)
            })
        });
        self.settle(cx);
        reply
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "the error is the agent's, not the test's"
    )]
    fn wait(&self, cx: &mut TestAppContext, mut reply: Reply) -> Result<PanelGroupAnswer, String> {
        let began = std::time::Instant::now();
        let frame = loop {
            cx.run_until_parked();
            if let Ok(frame) = reply.try_recv() {
                break frame;
            }
            assert!(began.elapsed() < Duration::from_secs(10), "no answer");
            std::thread::sleep(Duration::from_millis(2));
        };
        self.settle(cx);
        let panel = frame.response.panel;
        assert_eq!(panel.request_id, "r");
        match frame.group_answer {
            Some(PanelGroupAnswer::UnknownId) => {
                assert!(!panel.ok, "unknown is no success");
                Ok(PanelGroupAnswer::UnknownId)
            }
            Some(answer) => {
                assert!(panel.ok && panel.error.is_none());
                Ok(answer)
            }
            None => {
                assert!(!panel.ok);
                Err(panel.error.expect("a reason"))
            }
        }
    }

    fn ask(
        &self,
        cx: &mut TestAppContext,
        caller: (Option<&str>, &str),
        action: Value,
    ) -> Result<PanelGroupAnswer, String> {
        let reply = self.agent(cx, caller, action, false);
        self.wait(cx, reply)
    }

    fn list(
        &self,
        cx: &mut TestAppContext,
        caller: (Option<&str>, &str),
    ) -> (Vec<OpenPanel>, Vec<conn_contract::source::OpenPanelGroup>) {
        match self.ask(cx, caller, json!({"kind": "list"})) {
            Ok(PanelGroupAnswer::Listed { tabs, groups }) => (tabs, groups),
            other => panic!("no list: {other:?}"),
        }
    }

    /// An agent opens `panel` in `window`, and gets the ids of it.
    fn opens(
        &self,
        cx: &mut TestAppContext,
        window: Value,
        panel: Value,
        focus: bool,
    ) -> (WindowGroupId, WindowPanelId) {
        let action = json!({"kind": "open", "window": window, "panel": panel});
        let reply = self.agent(cx, (None, OTHER), action, focus);
        match self.wait(cx, reply) {
            Ok(PanelGroupAnswer::Opened { panel_id, group_id }) => (
                WindowGroupId::parse(&group_id).expect("a group"),
                WindowPanelId::parse(&panel_id).expect("a panel"),
            ),
            other => panic!("not opened: {other:?}"),
        }
    }

    /// `thread`'s tab of `panel`, opened by its agent through the request that every version has.
    fn prepare(&self, cx: &mut TestAppContext, caller: (Option<&str>, &str), panel: &str) {
        let request = panel_request(json!({
            "requestId": "p", "threadId": caller.1, "panel": panel, "focusWindow": false,
        }));
        let reply = self.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(request, caller.0, cx)
        });
        let answer = cx
            .foreground_executor()
            .block_test(reply)
            .expect("an answer");
        assert!(answer.panel.ok, "{:?}", answer.panel.error);
        self.settle(cx);
    }

    fn page(
        &self,
        cx: &mut TestAppContext,
        group: &WindowGroupId,
        panel: &WindowPanelId,
    ) -> Option<Entity<WebPanelHost>> {
        let (_, view) = self.window(cx, group)?;
        cx.read(|cx| view.read(cx).web_page_for_test(panel))
    }

    fn tab_page(&self, cx: &mut TestAppContext, thread: &str) -> Option<Entity<WebPanelHost>> {
        cx.read(|cx| {
            let panel = self.app.read(cx).right_panel_for_test().read(cx);
            let owner = PanelOwner::new(ENV, thread);
            panel.owner_addon_host_for_test(&owner, MISSION_CONTROL_ADDON_ID)
        })
    }

    /// What the user has in front of them: the active window, what has its keyboard, the thread on
    /// screen and its tab.
    fn in_front(&self, cx: &mut TestAppContext) -> (Option<AnyWindowHandle>, Value) {
        let active = cx.update(|cx| cx.active_window());
        let focused = cx
            .update_window(self.main, |_, window, cx| {
                format!("{:?}", window.focused(cx))
            })
            .expect("the main window");
        let rest = cx.read(|cx| {
            let app = self.app.read(cx);
            let tab = app.right_panel_tabs().active_id();
            json!({
                "focused": focused,
                "thread": app.layout().selected_thread_id,
                "tab": tab.map(|tab| tab.as_str()),
                "open": app.layout().right_panel_open,
            })
        });
        (active, rest)
    }
}

/// The page says which tools it has.
fn registers(cx: &mut TestAppContext, page: &Entity<WebPanelHost>, tools: &[&str]) {
    let tools: Vec<_> = tools
        .iter()
        .map(|name| json!({"name": name, "description": "Goes", "inputSchema": {"type": "object"}}))
        .collect();
    let message = json!({"type": "webmcp:tools_changed", "tools": tools});
    cx.update(|cx| page.update(cx, |page, cx| page.webmcp_message_for_test(&message, cx)));
}

fn loads(cx: &mut TestAppContext, page: &Entity<WebPanelHost>) {
    cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
}

fn call(id: &str, tool: &str) -> Value {
    json!({"kind": "callTool", "id": id, "tool": tool, "arguments": {"to": 1}})
}

fn close(id: &str) -> Value {
    json!({"kind": "close", "id": id})
}

fn ids(panels: &[OpenPanel]) -> Vec<&str> {
    panels.iter().map(|panel| panel.id.as_str()).collect()
}

fn answered(page: &str) -> Result<PanelGroupAnswer, String> {
    Ok(PanelGroupAnswer::Called {
        result: json!({"page": page}),
    })
}

const UNKNOWN: Result<PanelGroupAnswer, String> = Ok(PanelGroupAnswer::UnknownId);

/// Every action that takes the id of a tab or a panel.
fn each_action(id: &str) -> [Value; 4] {
    [
        json!({"kind": "show", "id": id}),
        json!({"kind": "listTools", "id": id}),
        call(id, "go"),
        close(id),
    ]
}

#[gpui_kit::test]
fn any_thread_lists_its_tabs_and_all_windows(cx: &mut TestAppContext) {
    // The first window opens on the display that is second in the system's order later.
    cx.simulate_display_added(gpui_kit::DisplayId::new(7), None);
    let pages = Pages::script(cx, true);
    let world = World::new(cx);
    world.update(cx, |app, cx| {
        let shell = linked_mini_shell("/work/mini", "On the mini");
        app.add_linked_shell_for_test(MINI, MINI, shell, cx);
        app.open_browser_tab("https://secret.example/of-the-shown".to_owned(), false, cx);
        app.select_right_panel_tab(addon(MISSION_CONTROL_ADDON_ID), cx);
    });
    let (hidden, linked) = ((None, OTHER), (Some(MINI), MINI_THREAD));
    // A thread of the same id on another server has other tabs.
    let namesake = (Some(MINI), OTHER);
    world.prepare(cx, hidden, "files");
    world.prepare(cx, hidden, "devices");
    world.prepare(cx, linked, "database");
    world.prepare(cx, namesake, "diff");

    let first = world.open(cx, addon(TOKENS));
    world.add(cx, &first, RightPanelTab::Browser);
    let (panels, _) = world.panels(cx, &first);
    world.update(cx, |app, cx| {
        app.panel_groups_for_test().update(cx, |groups, cx| {
            groups.change(cx, |groups| groups.select(&panels[0].0));
        });
    });
    let primary = cx.update(|cx| cx.primary_display().expect("a display").id());
    cx.simulate_display_removed(primary);
    world.register_with(cx, 1, &[MCP_ADDON_ID]);
    let second = world.open(cx, addon(MCP_ADDON_ID));
    cx.simulate_display_added(primary, None);

    let (tabs, groups) = world.list(cx, hidden);
    let shape = |tabs: &[OpenPanel]| -> Vec<(String, String, bool)> {
        let tabs = tabs.iter();
        tabs.map(|tab| (tab.kind.clone(), tab.title.clone(), tab.active))
            .collect()
    };
    let row = |kind: &str, title: &str, active| (kind.to_owned(), title.to_owned(), active);
    assert_eq!(
        shape(&tabs),
        [row("files", "Files", false), row("devices", "Device", true)]
    );
    let (shown, same) = world.list(cx, (None, THREAD));
    assert_eq!(
        shape(&shown),
        [
            row("browser", "secret.example", false),
            row("addon", "Mission Control", true)
        ]
    );
    assert_eq!(shown[1].addon_id.as_deref(), Some(MISSION_CONTROL_ADDON_ID));
    let (theirs, linked_groups) = world.list(cx, linked);
    assert_eq!(shape(&theirs), [row("database", "Database", true)]);
    let (others, _) = world.list(cx, namesake);
    assert_eq!(shape(&others), [row("diff", "Diff", true)]);

    // Each tab has an id of its own, and nothing but the ids of tabs says so.
    let every: Vec<_> = [&tabs, &shown, &theirs, &others]
        .into_iter()
        .flatten()
        .collect();
    let unique: HashSet<_> = every.iter().map(|tab| tab.id.as_str()).collect();
    assert_eq!(unique.len(), every.len());
    assert!(unique.iter().all(|id| id.starts_with("tab-")), "{unique:?}");

    // The windows are the same for everyone.
    assert_eq!(groups, same);
    assert_eq!(groups, linked_groups);
    let (listed, last) = (&groups[1], &groups[0]);
    assert_eq!((&*listed.id, &*last.id), (first.as_str(), second.as_str()));
    assert_eq!(
        shape(&listed.panels),
        [
            row("addon", "Token usage", true),
            row("browser", "Browser", false)
        ]
    );
    assert_eq!(listed.panels[0].addon_id.as_deref(), Some(TOKENS));
    assert_eq!(
        ids(&listed.panels),
        [panels[0].0.as_str(), panels[1].0.as_str()]
    );
    assert_eq!(shape(&last.panels), [row("mcp", "MCP", true)]);
    assert_eq!(
        (listed.display.as_deref(), last.display.as_deref()),
        (Some("2"), Some("1")),
        "in the order the system has now"
    );

    // Whatever is not the caller's is unknown, and its name is not told.
    let seed = MacSeed::random();
    let tab = cx.read(|cx| {
        let tabs = world.app.read(cx).right_panel_tabs();
        tabs.active_id().expect("a tab").clone()
    });
    let elsewhere = seed.public_tab_id(&PanelOwner::new(ENV, THREAD), &tab);
    let cases = [
        (hidden, shown[0].id.as_str(), "the shown thread's"),
        (hidden, &others[0].id, "its namesake's on another server"),
        (namesake, &tabs[0].id, "its namesake's on the primary"),
        (linked, &tabs[0].id, "a primary thread's"),
        ((None, THREAD), elsewhere.as_str(), "another Mac's"),
        (hidden, "panel-00000000000000000000000000000000", "no panel"),
        (hidden, "tab-1", "no id"),
    ];
    let before = world.in_front(cx);
    for (caller, id, case) in cases {
        for action in each_action(id) {
            let reply = world.agent(cx, caller, action.clone(), true);
            let frame = cx
                .foreground_executor()
                .block_test(reply)
                .expect("an answer");
            assert_eq!(
                frame.group_answer,
                Some(PanelGroupAnswer::UnknownId),
                "{case}: {action}"
            );
            let told = conn_contract::to_json(&frame).to_string();
            for title in ["secret", "Mission", "Diff", "Files"] {
                assert!(!told.contains(title), "{case}: {told}");
            }
        }
    }
    // A window is no panel, and a panel no window.
    for action in &each_action(first.as_str())[..3] {
        assert_eq!(world.ask(cx, hidden, action.clone()), UNKNOWN, "{action}");
    }
    let into = json!({"kind": "open", "window": {"kind": "group", "id": panels[0].0.as_str()},
                      "panel": {"kind": "browser"}});
    assert_eq!(world.ask(cx, hidden, into), UNKNOWN);
    assert_eq!(world.in_front(cx), before);
    assert_eq!(world.list(cx, hidden), (tabs, groups), "nothing changed");
    assert!(pages.ran().is_empty());
}

/// The ids an agent has of a thread's tabs are good after a restart, also when no window was ever
/// open.
#[gpui_kit::test]
fn a_tab_keeps_its_id_over_a_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a folder");
    let file = dir.path().join(PANEL_WINDOWS_FILE_NAME);
    let world = World::saving(cx, dir.path());
    let caller = (None, OTHER);
    world.prepare(cx, caller, "files");
    let (tabs, _) = world.list(cx, caller);
    quit(cx, world);
    let saved = std::fs::read_to_string(file).expect("the seed is saved");
    let saved = WindowGroups::from_json(&saved).expect("readable");
    assert!(saved.groups().is_empty());

    let world = World::saving(cx, dir.path());
    world.prepare(cx, caller, "files");
    assert_eq!(ids(&world.list(cx, caller).0), ids(&tabs));
}

#[gpui_kit::test]
fn a_tool_call_reaches_only_the_named_panel(cx: &mut TestAppContext) {
    let pages = Pages::script(cx, true);
    let world = World::new(cx);
    let mission_control = addon(MISSION_CONTROL_ADDON_ID);
    world.select_tab(cx, mission_control.clone());
    world.select_tab(cx, RightPanelTab::Files);
    let group = world.open(cx, mission_control.clone());
    world.add(cx, &group, mission_control);
    world.add(cx, &group, RightPanelTab::Device);
    let (panels, shown) = world.panels(cx, &group);
    let (one, two) = (panels[0].0.clone(), panels[1].0.clone());
    let caller = (None, THREAD);
    let (tabs, _) = world.list(cx, caller);
    let tab = tabs
        .iter()
        .find(|tab| tab.kind == "addon")
        .expect("its tab");

    let before = world.in_front(cx);
    ORDERED_FRONT.take();
    let key = format!("{ENV}:{THREAD}");
    for (id, page) in [
        (tab.id.as_str(), key.as_str()),
        (one.as_str(), one.as_str()),
        (two.as_str(), two.as_str()),
        (one.as_str(), one.as_str()),
    ] {
        // `focusWindow` changes nothing: a call neither selects nor shows.
        let ran = pages.ran().len();
        let reply = world.agent(cx, caller, call(id, "go"), true);
        assert_eq!(world.wait(cx, reply), answered(page), "{id}");
        let now = pages.ran();
        assert_eq!(now[ran..], [(page.to_owned(), "go".to_owned())], "{id}");
    }
    assert_eq!(world.in_front(cx), before);
    assert_eq!(world.panels(cx, &group).1, shown, "Devices still shows");
    assert_eq!(ORDERED_FRONT.take(), [], "and no window came forward");

    // The tab's page is its thread's. The windows' know no thread, whoever calls.
    let page = world.tab_page(cx, THREAD).expect("its page");
    let context = cx.read(|cx| page.read(cx).context_for_test().clone());
    assert_eq!(context.thread_id.as_deref(), Some(THREAD));
    assert!(context.project_id.is_some());
    for panel in [&one, &two] {
        let page = world.page(cx, &group, panel).expect("its page");
        let context = cx.read(|cx| page.read(cx).context_for_test().clone());
        assert_eq!(of_a_thread(&context), [const { None }; 6]);
    }

    // What the page registered is what can be called and listed.
    let first = world.page(cx, &group, &one).expect("its page");
    registers(cx, &first, &["go", "look"]);
    let ran = pages.ran();
    let unknown = world.ask(cx, caller, call(one.as_str(), "jump"));
    let error = unknown.expect_err("no such tool");
    assert!(
        error.contains("'jump'") && error.contains("go, look"),
        "{error}"
    );
    let listed = world.ask(cx, caller, json!({"kind": "listTools", "id": one.as_str()}));
    let Ok(PanelGroupAnswer::Tools { panel }) = listed else {
        panic!("no tools: {listed:?}");
    };
    let names: Vec<_> = panel.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        (&*panel.title, names),
        ("Mission Control", vec!["go", "look"])
    );
    // A page that registers nothing says so itself.
    let error = world.ask(cx, caller, call(two.as_str(), "unregistered"));
    assert!(error.expect_err("no tools").contains("no tools here"));
    // Devices has no page to call.
    let devices = world.ask(cx, caller, call(shown.as_str(), "go"));
    assert!(
        devices
            .expect_err("no tools")
            .contains("Devices has no tools")
    );
    assert_eq!(pages.ran(), ran, "nothing ran in another page");
}

/// A thread that is not on screen calls its own tab's page, which was not made yet.
#[gpui_kit::test]
fn a_cold_page_answers_once_it_registered_its_tools(cx: &mut TestAppContext) {
    let pages = Pages::script(cx, false);
    let world = World::new(cx);
    let mission_control = addon(MISSION_CONTROL_ADDON_ID);
    let group = world.open(cx, mission_control.clone());
    world.add(cx, &group, RightPanelTab::Device);
    let (_, shown) = world.panels(cx, &group);
    // Behind Devices, as after a restart: it never showed.
    let cold = world.update(cx, |app, cx| {
        app.panel_groups_for_test().update(cx, |groups, cx| {
            groups.change(cx, |groups| {
                let cold = groups.open(&group, mission_control.clone(), None);
                groups.select(&shown);
                cold.expect("a panel")
            })
        })
    });
    assert!(world.page(cx, &group, &cold).is_none());
    world.select_tab(cx, mission_control);
    world.update(cx, |app, cx| app.select_thread(OTHER, cx));
    let caller = (None, THREAD);
    let (tabs, _) = world.list(cx, caller);

    let mut replies = Vec::new();
    for id in [cold.as_str(), tabs[0].id.as_str()] {
        replies.push(world.agent(cx, caller, call(id, "go"), true));
    }
    let page = world.page(cx, &group, &cold).expect("made for the call");
    let tab = world.tab_page(cx, THREAD).expect("made for the call");
    for page in [&page, &tab] {
        assert!(
            !cx.read(|cx| page.read(cx).is_visible(cx)),
            "it starts hidden"
        );
        assert!(cx.read(|cx| page.read(cx).busy()));
    }
    // The tab closes only once its call is done.
    let refused = world.ask(cx, caller, close(&tabs[0].id));
    assert!(
        refused
            .expect_err("busy")
            .contains("a tool call is running in it")
    );
    assert!(pages.ran().is_empty());
    for page in [&page, &tab] {
        registers(cx, page, &["go"]);
        cx.run_until_parked();
        assert!(pages.ran().len() < 2, "its document is not there yet");
        loads(cx, page);
    }
    let tab_reply = replies.pop().expect("two");
    assert_eq!(world.wait(cx, replies.remove(0)), answered(cold.as_str()));
    assert_eq!(
        world.wait(cx, tab_reply),
        answered(&format!("{ENV}:{THREAD}"))
    );
    assert_eq!(world.panels(cx, &group).1, shown);

    // One that never loads, and one that closes meanwhile, end with an error.
    let (group, never) = world.opens(
        cx,
        json!({"kind": "new"}),
        json!({"kind": "addon", "addonId": TOKENS}),
        false,
    );
    world.add(cx, &group, addon(TOKENS));
    let (_, closing) = world.panels(cx, &group);
    let ran = pages.ran();
    let waits = world.agent(cx, caller, call(never.as_str(), "go"), false);
    let closed = world.agent(cx, caller, call(closing.as_str(), "go"), false);
    let (handle, view) = world.window(cx, &group).expect("its window");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.close(&closing, window, cx));
    })
    .expect("its window");
    let error = world.wait(cx, closed).expect_err("it is gone");
    assert!(error.contains("closed"), "{error}");
    cx.executor()
        .advance_clock(PAGE_LOAD_WAIT_TIMEOUT + Duration::from_millis(1));
    let error = world.wait(cx, waits).expect_err("it never loaded");
    assert!(
        error.contains("did not finish loading within 12s"),
        "{error}"
    );
    assert_eq!(pages.ran(), ran, "and nothing ran elsewhere");
}

/// `requestUserInteraction`: the page is selected and its window shows, without the keyboard.
#[gpui_kit::test]
fn a_page_asks_for_the_user_and_its_window_shows(cx: &mut TestAppContext) {
    let pages = Pages::script(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    let (_, panel) = world.panels(cx, &group);
    world.add(cx, &group, RightPanelTab::Device);
    let page = world.page(cx, &group, &panel).expect("its page");
    cx.update_window(world.main, |_, window, _| window.activate_window())
        .expect("the main window");
    let running = world.agent(cx, (None, OTHER), call(panel.as_str(), "hold"), false);
    let before = world.in_front(cx);
    ORDERED_FRONT.take();
    let asks = json!({"type": "webmcp:focus_requested"});
    cx.update(|cx| page.update(cx, |page, cx| page.webmcp_message_for_test(&asks, cx)));
    world.settle(cx);
    let (handle, _) = world.window(cx, &group).expect("its window");
    assert_eq!(world.panels(cx, &group).1, panel, "selected");
    assert_eq!(ORDERED_FRONT.take(), [handle], "and in front");
    assert_eq!(world.in_front(cx), before, "without the keyboard");
    pages.go.add_permits(1);
    assert_eq!(world.wait(cx, running), answered(panel.as_str()));
}

#[gpui_kit::test]
fn agents_manage_windows_without_focus(cx: &mut TestAppContext) {
    Pages::script(cx, true);
    let world = World::new(cx);
    world.select_tab(cx, RightPanelTab::Files);
    cx.update_window(world.main, |_, window, _| window.activate_window())
        .expect("the main window");
    world.settle(cx);
    let (hidden, shown) = ((None, OTHER), (None, THREAD));
    let before = world.in_front(cx);
    assert_eq!(before.0, Some(world.main));
    ORDERED_FRONT.take();
    let front = |cx: &mut TestAppContext, group: &WindowGroupId, case: &str| {
        let (handle, _) = world.window(cx, group).expect("its window");
        assert_eq!(ORDERED_FRONT.take(), [handle], "{case}: in front");
        assert_eq!(world.in_front(cx), before, "{case}: nothing else changed");
    };

    // `focusWindow` of a thread that is not on screen counts for nothing.
    let new = json!({"kind": "new"});
    let mission_control = json!({"kind": "addon", "addonId": MISSION_CONTROL_ADDON_ID});
    let (group, first) = world.opens(cx, new.clone(), mission_control, true);
    front(cx, &group, "a new window");
    let page = world.page(cx, &group, &first).expect("its page");
    let context = cx.read(|cx| page.read(cx).context_for_test().clone());
    assert_eq!(
        of_a_thread(&context),
        [const { None }; 6],
        "nothing of the caller's"
    );

    let into = json!({"kind": "group", "id": group.as_str()});
    let url = json!({"kind": "browser", "url": "localhost:5173/a"});
    let (same, second) = world.opens(cx, into, url, true);
    assert_eq!(same, group);
    front(cx, &group, "an open window");
    let (panels, active) = world.panels(cx, &group);
    assert_eq!(panels.len(), 2);
    assert_eq!(active, second, "a new panel shows, as from the menus");
    let (_, view) = world.window(cx, &group).expect("its window");
    let browser = cx.read(|cx| view.read(cx).browser_for_test(&second));
    let browser = browser.expect("its page");
    cx.read(|cx| {
        assert_eq!(browser.read(cx).target_url(), "http://localhost:5173/a");
        assert!(browser.read(cx).is_used(), "opened, not restored");
    });

    let show = |id: &str| json!({"kind": "show", "id": id});
    let reply = world.agent(cx, hidden, show(first.as_str()), true);
    assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
    assert_eq!(world.panels(cx, &group).1, first);
    front(cx, &group, "shown");

    // A thread's own tab waits for its thread.
    world.prepare(cx, hidden, "files");
    world.prepare(cx, hidden, "devices");
    let (tabs, _) = world.list(cx, hidden);
    assert_eq!(
        world.ask(cx, hidden, show(&tabs[0].id)),
        Ok(PanelGroupAnswer::Shown)
    );
    assert!(world.list(cx, hidden).0[0].active);
    let closed = |window_closed| Ok(PanelGroupAnswer::Closed { window_closed });
    assert_eq!(world.ask(cx, hidden, close(&tabs[1].id)), closed(false));
    assert_eq!(ids(&world.list(cx, hidden).0), [tabs[0].id.as_str()]);
    assert_eq!(world.in_front(cx), before);

    // The thread on screen may ask for the keyboard, and gets it only when it does.
    let reply = world.agent(cx, shown, show(second.as_str()), false);
    assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
    front(cx, &group, "without focusWindow");
    let reply = world.agent(cx, shown, show(first.as_str()), true);
    assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
    let (handle, _) = world.window(cx, &group).expect("its window");
    let now = world.in_front(cx);
    assert_eq!((now.0, &now.1), (Some(handle), &before.1));
    cx.update_window(world.main, |_, window, _| window.activate_window())
        .expect("the main window");
    world.settle(cx);
    ORDERED_FRONT.take();

    // Closing: one panel, then the window with its last one, then a whole one.
    assert_eq!(world.ask(cx, hidden, close(second.as_str())), closed(false));
    assert_eq!(world.ask(cx, hidden, close(first.as_str())), closed(true));
    assert!(
        !cx.update(|cx| cx.windows().contains(&handle)),
        "its window went"
    );
    let (group, _) = world.opens(cx, new.clone(), json!({"kind": "devices"}), true);
    world.add(cx, &group, RightPanelTab::Device);
    cx.update_window(world.main, |_, window, _| window.activate_window())
        .expect("the main window");
    assert_eq!(world.ask(cx, hidden, close(group.as_str())), closed(true));
    assert_eq!(world.open_windows(cx), 0);
    assert_eq!(world.in_front(cx), before);
    assert_eq!(world.ask(cx, hidden, close(group.as_str())), UNKNOWN);

    // What no window can have is refused, and leaves none.
    for (panel, reason) in [
        (
            json!({"kind": "addon", "addonId": LINKED_ITEMS_ADDON_ID}),
            "belongs to a thread",
        ),
        (
            json!({"kind": "addon", "addonId": "gone-panel"}),
            "not installed",
        ),
        (
            json!({"kind": "browser", "url": "file:///etc/hosts"}),
            "http or https",
        ),
    ] {
        let action = json!({"kind": "open", "window": new, "panel": panel});
        let error = world.ask(cx, hidden, action).expect_err("refused");
        assert!(error.contains(reason), "{panel}: {error}");
        assert_eq!((world.open_windows(cx), world.groups(cx).len()), (0, 0));
    }
    for kind in [
        RightPanelTab::Terminal,
        RightPanelTab::Files,
        RightPanelTab::Diff,
    ] {
        let app = world.app.downgrade();
        let target = crate::panels::header::WindowTarget::New;
        let error = cx
            .update(|cx| {
                crate::app::panel_windows::open_panel(&app, &kind, None, &target, false, cx)
            })
            .err()
            .expect("refused");
        assert!(error.contains("belongs to a thread"), "{kind:?}: {error}");
        assert!(world.groups(cx).is_empty());
    }
}

/// The profile is known and has no row for a panel whose id Conn keeps: it opens nowhere, from a menu
/// neither. With a row it opens, before its page has loaded.
#[gpui_kit::test]
fn a_panel_the_profile_does_not_register_opens_in_no_window(cx: &mut TestAppContext) {
    Pages::script(cx, false);
    let world = World::new(cx);
    let group = world.open(cx, RightPanelTab::Device);
    let before = world.panels(cx, &group);
    let caller = (None, OTHER);
    let into = json!({"kind": "group", "id": group.as_str()});
    let api = json!({"kind": "addon", "addonId": API_CLIENT_ADDON_ID});
    let offered = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let (_, view) = world
                .app
                .read(cx)
                .panel_window_for_test(&group)
                .expect("it");
            let rows =
                crate::panels::window::window_menu_items(&view.read(cx).links_for_test().addons);
            let row = rows
                .iter()
                .find(|row| row.tab == addon(API_CLIENT_ADDON_ID));
            row.expect("the row stays").available
        })
    };
    assert!(!offered(cx));
    for window in [json!({"kind": "new"}), into.clone()] {
        for panel in [&api, &json!({"kind": "mcp"})] {
            let action = json!({"kind": "open", "window": window, "panel": panel});
            let error = world.ask(cx, caller, action).expect_err("not registered");
            assert!(error.contains("does not register"), "{error}");
            assert_eq!(world.groups(cx), std::slice::from_ref(&group));
            assert_eq!(world.open_windows(cx), 1);
            assert_eq!(world.panels(cx, &group), before);
        }
    }

    world.register_with(cx, 1, &[API_CLIENT_ADDON_ID]);
    assert!(offered(cx));
    for window in [json!({"kind": "new"}), into] {
        let (group, panel) = world.opens(cx, window, api.clone(), false);
        let page = world.page(cx, &group, &panel).expect("its page");
        assert!(cx.read(|cx| page.read(cx).is_loading(cx)));
    }
}

/// A thread's own tab shows in the main window, which comes to the front for it as a panel's window
/// does, and takes the keyboard only when it is asked to.
#[gpui_kit::test]
fn showing_a_tab_brings_the_main_window_forward(cx: &mut TestAppContext) {
    Pages::script(cx, true);
    let world = World::new(cx);
    world.select_tab(cx, RightPanelTab::Files);
    world.select_tab(cx, RightPanelTab::Diff);
    let (shown, hidden) = ((None, THREAD), (None, OTHER));
    world.prepare(cx, hidden, "files");
    world.prepare(cx, hidden, "devices");
    let group = world.open(cx, RightPanelTab::Device);
    let (handle, _) = world.window(cx, &group).expect("its window");
    let before = world.in_front(cx);
    assert_eq!(before.0, Some(handle), "the user works in the window");
    let show = |id: &str| json!({"kind": "show", "id": id});
    let tabs = world.list(cx, shown).0;
    let theirs = world.list(cx, hidden).0;
    ORDERED_FRONT.take();

    // A thread that is not on screen changes nothing there, whatever it asks for.
    for focus in [false, true] {
        let reply = world.agent(cx, hidden, show(&theirs[0].id), focus);
        assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
        assert!(
            world.list(cx, hidden).0[0].active,
            "it waits for its thread"
        );
        assert_eq!(ORDERED_FRONT.take(), []);
        assert_eq!(world.in_front(cx), before);
    }

    let active = |cx: &mut TestAppContext| {
        let tabs = world.list(cx, shown).0;
        tabs.into_iter().find(|tab| tab.active).map(|tab| tab.id)
    };
    let reply = world.agent(cx, shown, show(&tabs[0].id), false);
    assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
    assert_eq!(active(cx), Some(tabs[0].id.clone()));
    assert_eq!(ORDERED_FRONT.take(), [world.main], "in front");
    let now = world.in_front(cx);
    assert_eq!(now.0, Some(handle), "without the keyboard");
    assert_eq!(now.1["focused"], before.1["focused"]);
    assert_eq!(now.1["thread"], before.1["thread"]);

    let reply = world.agent(cx, shown, show(&tabs[1].id), true);
    assert_eq!(world.wait(cx, reply), Ok(PanelGroupAnswer::Shown));
    assert_eq!(active(cx), Some(tabs[1].id.clone()));
    assert_eq!(ORDERED_FRONT.take(), [world.main]);
    let now = world.in_front(cx);
    assert_eq!(now.0, Some(world.main), "with it");
    assert_eq!(now.1["thread"], before.1["thread"]);
}

/// A results page is an address like any other. Words are not one.
#[gpui_kit::test]
fn a_search_page_opens_by_its_address(cx: &mut TestAppContext) {
    Pages::script(cx, true);
    let world = World::new(cx);
    let url = "https://duckduckgo.com/?q=rust";
    let results = json!({"kind": "browser", "url": url});
    let (group, first) = world.opens(cx, json!({"kind": "new"}), results.clone(), false);
    let into = json!({"kind": "group", "id": group.as_str()});
    let (_, second) = world.opens(cx, into.clone(), results, false);
    let (_, view) = world.window(cx, &group).expect("its window");
    for panel in [&first, &second] {
        let page = cx.read(|cx| view.read(cx).browser_for_test(panel));
        let page = page.expect("its page");
        assert_eq!(cx.read(|cx| page.read(cx).target_url().to_owned()), url);
    }
    for text in ["rust lifetimes", "file:///etc/hosts", "data:text/html,x"] {
        let action = json!({"kind": "open", "window": into,
                            "panel": {"kind": "browser", "url": text}});
        let error = world.ask(cx, (None, OTHER), action).expect_err("refused");
        assert!(error.contains("http or https"), "{text}: {error}");
    }
    assert_eq!(world.panels(cx, &group).0.len(), 2);
}

/// While an update takes over, a call is refused whole. What this Mac does not have stays unknown,
/// so that another Mac can answer.
#[gpui_kit::test]
fn a_call_while_the_app_hands_over_is_refused(cx: &mut TestAppContext) {
    let _state = crate::handover::TestHandover::outgoing();
    let pages = Pages::script(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    let (_, panel) = world.panels(cx, &group);
    let caller = (None, OTHER);
    // A running call holds the update back.
    let running = world.agent(cx, caller, call(panel.as_str(), "hold"), false);
    assert_eq!(crate::handover::in_flight_agent_calls(), 1);
    crate::handover::drain_agent_calls();
    let open = json!({"kind": "open", "window": {"kind": "new"}, "panel": {"kind": "devices"}});
    for action in each_action(panel.as_str())
        .into_iter()
        .chain([open, close(group.as_str())])
    {
        let error = world.ask(cx, caller, action.clone()).expect_err("refused");
        assert_eq!(
            error,
            conn_panel_browser::agent_calls::DRAINING_MESSAGE,
            "{action}"
        );
    }
    assert_eq!(
        world.ask(cx, caller, close("tab-0000000000000000")),
        UNKNOWN
    );
    assert_eq!(world.groups(cx), [group]);
    assert_eq!(pages.ran().len(), 1);
    pages.go.add_permits(1);
    assert_eq!(world.wait(cx, running), answered(panel.as_str()));
    assert_eq!(crate::handover::in_flight_agent_calls(), 0);
}

#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn a_group_with_work_in_one_panel_stays_whole(cx: &mut TestAppContext) {
    use conn_panel_browser::browser::BrowserPanel;
    use conn_panel_database::DatabasePanel;

    let pages = Pages::script(cx, true);
    let world = World::new(cx);
    let group = world.open(cx, addon(MISSION_CONTROL_ADDON_ID));
    world.add(cx, &group, RightPanelTab::Browser);
    world.add(cx, &group, RightPanelTab::Database);
    let (panels, active) = world.panels(cx, &group);
    let (web, tab, sql) = (&panels[0].0, &panels[1].0, &panels[2].0);
    let (handle, view) = world.window(cx, &group).expect("its window");
    let page = world.page(cx, &group, web).expect("its page");
    let browser: Entity<BrowserPanel> = cx
        .read(|cx| view.read(cx).browser_for_test(tab))
        .expect("its page");
    let database = |cx: &mut TestAppContext| -> Entity<DatabasePanel> {
        cx.read(|cx| view.read(cx).database_for_test(sql))
            .expect("its page")
    };
    let first = database(cx);
    let caller = (None, OTHER);
    let stays = |cx: &mut TestAppContext, id: &WindowPanelId, reason: &str| {
        for target in [group.as_str(), id.as_str()] {
            let error = world.ask(cx, caller, close(target)).expect_err(reason);
            assert!(error.contains(reason), "{error}");
            for (panel, _) in &panels {
                let named = error.contains(panel.as_str());
                assert_eq!(named, panel == id, "only the one with work: {error}");
            }
        }
        assert_eq!(
            world.panels(cx, &group),
            (panels.clone(), active.clone()),
            "{reason}"
        );
        assert_eq!(world.page(cx, &group, web), Some(page.clone()), "{reason}");
        cx.read(|cx| {
            assert_eq!(
                view.read(cx).browser_for_test(tab),
                Some(browser.clone()),
                "{reason}"
            );
            assert_eq!(
                view.read(cx).database_for_test(sql),
                Some(first.clone()),
                "{reason}"
            );
        });
    };

    // Another caller's tool call.
    let running = world.agent(cx, (None, THREAD), call(web.as_str(), "hold"), false);
    stays(cx, web, "a tool call is running in it");
    pages.go.add_permits(1);
    assert_eq!(world.wait(cx, running), answered(web.as_str()));

    // Typed text, in either kind of page, until its next document. The pages of another profile
    // would go too.
    let surface = |cx: &mut TestAppContext, event: SurfaceEvent| {
        cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&event, cx)));
    };
    surface(cx, SurfaceEvent::UserInput { typed: true });
    stays(cx, web, "it has text that was typed");
    world.register(cx, 2);
    for target in [group.as_str(), web.as_str()] {
        let error = world.ask(cx, caller, close(target)).expect_err("put away");
        assert!(error.contains("it has text that was typed"), "{error}");
    }
    world.register(cx, 1);
    stays(cx, web, "it has text that was typed");
    let url = "https://orbit.orbit.test/".to_owned();
    surface(cx, SurfaceEvent::PageLoaded { url });

    // A Database panel: a query that runs, its form, and SQL that would go with it.
    cx.update_window(handle, |_, window, cx| {
        first.update(cx, |database, cx| database.open_form_for_test(window, cx));
    })
    .expect("its window");
    stays(cx, sql, "its connection form is open");
    cx.update(|cx| first.update(cx, |database, cx| database.close_form_for_test(cx)));
    cx.update(|cx| {
        first.update(cx, |database, cx| {
            database.add_connection_for_test("shop", cx);
            database.edit_sql_for_test("select 'mine'", cx);
        });
    });
    stays(cx, sql, "it has SQL that is not saved");
    cx.update(|cx| first.update(cx, |database, cx| database.edit_sql_for_test(" ", cx)));
    cx.update(|cx| first.update(cx, |database, _| database.hold_query_for_test()));
    stays(cx, sql, "a query is running in it");
    cx.update(|cx| first.update(cx, |database, _| database.end_queries_for_test()));

    // Last, as a test cannot take the text back.
    cx.update(|cx| browser.update(cx, |browser, _| browser.type_text_for_test()));
    stays(cx, tab, "it has text that was typed");
    let closed = |window_closed| Ok(PanelGroupAnswer::Closed { window_closed });
    assert_eq!(world.ask(cx, caller, close(web.as_str())), closed(false));
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.close(tab, window, cx));
    })
    .expect("its window");
    assert_eq!(world.ask(cx, caller, close(group.as_str())), closed(true));
    assert!(world.groups(cx).is_empty());
}

/// The same for a thread's own tabs, and for what a panel held before a restart.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn a_tab_with_work_stays_open(cx: &mut TestAppContext) {
    Pages::script(cx, true);
    let world = World::new(cx);
    world.select_tab(cx, RightPanelTab::Database);
    let (shown, hidden) = ((None, THREAD), (None, OTHER));
    world.prepare(cx, hidden, "database");
    let mine = world.list(cx, shown).0.remove(0);
    let theirs = world.list(cx, hidden).0.remove(0);
    let database = cx
        .read(|cx| {
            let panel = world.app.read(cx).right_panel_for_test().read(cx);
            panel.database_for_test()
        })
        .expect("Database");
    cx.update(|cx| database.update(cx, |database, _| database.hold_query_for_test()));
    let error = world.ask(cx, shown, close(&mine.id)).expect_err("it runs");
    assert!(error.contains("a query is running in it"), "{error}");
    // Another thread's tab of the same panel has none of it.
    let closed = Ok(PanelGroupAnswer::Closed {
        window_closed: false,
    });
    assert_eq!(world.ask(cx, hidden, close(&theirs.id)), closed);
    assert_eq!(world.list(cx, shown).0, [mine]);

    // SQL of a window's panel that did not show since the start.
    let group = world.open(cx, RightPanelTab::Database);
    let (_, sql) = world.panels(cx, &group);
    let (_, view) = world.window(cx, &group).expect("its window");
    let page = cx
        .read(|cx| view.read(cx).database_for_test(&sql))
        .expect("its page");
    cx.update(|cx| {
        page.update(cx, |page, cx| {
            page.add_connection_for_test("shop", cx);
            page.edit_sql_for_test("select 1", cx);
        });
    });
    cx.update(|cx| view.update(cx, |view, _| view.forget_page_for_test(&sql)));
    let error = world
        .ask(cx, hidden, close(sql.as_str()))
        .expect_err("it has SQL");
    assert!(error.contains("SQL that is not saved"), "{error}");
}

/// The route every pull request takes, by id: in that page, which proves it, and nothing is selected.
#[gpui_kit::test]
fn a_pull_request_by_id_opens_in_that_panel(cx: &mut TestAppContext) {
    use super::mission_control_pr::{document, locked, script_pages};
    cx.update(|cx| PanelSessions::install(AutoService::new(), None, cx));
    script_pages(cx, true);
    let world = World::new(cx);
    let mission_control = addon(MISSION_CONTROL_ADDON_ID);
    world.select_tab(cx, mission_control.clone());
    world.select_tab(cx, RightPanelTab::Files);
    let group = world.open(cx, mission_control);
    let (_, panel) = world.panels(cx, &group);
    world.add(cx, &group, RightPanelTab::Device);
    let caller = (None, THREAD);
    let (tabs, _) = world.list(cx, caller);
    let before = world.in_front(cx);
    let inspect = |id: &str, number: i64| {
        json!({"kind": "callTool", "id": id, "tool": "orbit_inspect", "arguments":
               {"kind": "pull-request", "repository": "acme/app", "number": number}})
    };
    for (id, thread, number) in [(panel.as_str(), "", 7), (tabs[0].id.as_str(), THREAD, 8)] {
        let reply = world.agent(cx, caller, inspect(id, number), true);
        cx.executor().advance_clock(Duration::from_millis(250));
        assert!(matches!(
            world.wait(cx, reply),
            Ok(PanelGroupAnswer::Called { .. })
        ));
        let shows = locked(&document(thread)).shows.clone();
        assert_eq!(shows, Some(format!("\"acme/app\"#{number}")));
    }
    assert_eq!(world.in_front(cx), before, "Files still shows");
    assert_ne!(world.panels(cx, &group).1, panel, "Devices still shows");
}

/// A new window loads the address it was asked for, also when that is not safe to save.
#[gpui_kit::test]
fn a_new_window_loads_the_address_it_was_asked_for(cx: &mut TestAppContext) {
    Pages::script(cx, true);
    let world = World::new(cx);
    // An address that is not safe to save opens all the same.
    let url = "https://user:pass@docs.example/?token=synthetic";
    let browser = json!({"kind": "browser", "url": url});
    let (group, panel) = world.opens(cx, json!({"kind": "new"}), browser, false);
    let (_, view) = world.window(cx, &group).expect("its window");
    let page = cx
        .read(|cx| view.read(cx).browser_for_test(&panel))
        .expect("its page");
    assert_eq!(cx.read(|cx| page.read(cx).target_url().to_owned()), url);
    let saved = cx.read(|cx| {
        let groups = world.app.read(cx).panel_groups_for_test();
        let groups = groups.read(cx).get();
        groups.groups()[0].active().destination().cloned()
    });
    assert_eq!(saved, Destination::url(url));
}
