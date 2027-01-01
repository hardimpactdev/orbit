//! Pull requests open in Mission Control, from every place that offers one. A scripted page stands
//! in for Mission Control: it answers the verified contract, and a test can have it refuse, answer
//! something else, or wait.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use conn_panel_browser::panel_service::RuntimeEvent;
use conn_panel_browser::panel_session::{AutoService, PanelSessions};
use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
use conn_state::{
    LINKED_ITEMS_ADDON_ID, MISSION_CONTROL_ADDON_ID, PanelOwner, PanelSurface, RightPanelTab,
};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MouseButton, TestAppContext};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{
    click_row, from_json, labelled, make_thread_shell, mount_app, panel_request, render_frames,
    two_project_shell,
};
use crate::app::ConnMacApp;
use crate::panels::web_panel::{PAGE_LOAD_WAIT_TIMEOUT, TestPanelPages, WebPanelHost};

const ENV: &str = "env-a";
const THREAD: &str = "thread-selected";
const OTHER: &str = "thread-other";
/// A thread without a project.
const GENERAL: &str = "thread-general";
const RETRY: &str = "pull-request-failure-retry";
const DISMISS: &str = "pull-request-failure-dismiss";

/// What the page does with its next call.
enum Reply {
    /// It throws this.
    Throws(String),
    /// It answers this, whatever it was asked.
    Answers(Value),
    /// It draws what it was asked for at once, and its answer is late.
    AnswersLate(oneshot::Receiver<()>),
    /// It is slow to draw. By the contract, a newer request it gets meanwhile replaces this one,
    /// which then draws nothing and says so.
    DrawsLate(oneshot::Receiver<()>),
}

/// One thread's Mission Control document. It outlives its calls, as a page does.
#[derive(Default)]
pub(super) struct Document {
    /// What it shows: a pull request, or where it started.
    pub(super) shows: Option<String>,
    /// Every call that reached it, exactly as it arrived.
    pub(super) calls: Vec<(String, Value)>,
    next: VecDeque<Reply>,
}

type Documents = HashMap<String, Arc<Mutex<Document>>>;

std::thread_local! {
    static DOCUMENTS: RefCell<Documents> = RefCell::default();
}

pub(super) fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn document(thread: &str) -> Arc<Mutex<Document>> {
    DOCUMENTS.with(|documents| {
        let mut documents = documents.borrow_mut();
        Arc::clone(documents.entry(thread.to_owned()).or_default())
    })
}

struct Page(Arc<Mutex<Document>>);

/// Mission Control pages show the [`document`] of their thread, `loaded` at once or when the test
/// says.
pub(super) fn script_pages(cx: &mut TestAppContext, loaded: bool) {
    cx.executor().allow_parking();
    DOCUMENTS.with(|documents| documents.borrow_mut().clear());
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |context| {
                let thread = context.thread_id.clone().unwrap_or_default();
                Arc::new(Page(document(&thread)))
            },
            loaded,
        });
    });
}

/// What the contract answers once pull request `args` is drawn.
fn drawn(args: &Value) -> Value {
    let host = args.get("host").cloned().unwrap_or(json!("github.com"));
    json!({
        "ok": true, "tab": "pull-requests", "kind": "pull-request", "host": host,
        "repository": args["repository"], "number": args["number"], "projectSlug": "app",
        "title": "A change", "state": "open", "url": "https://github.com/acme/app/pull/7",
    })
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
        let (tool, args) = (tool.clone(), args.clone());
        let document = Arc::clone(&self.0);
        let draws = args["repository"].is_string();
        let what = format!("{}#{}", args["repository"], args["number"]);
        let (next, call) = {
            let mut document = locked(&document);
            document.calls.push((tool.clone(), args.clone()));
            (document.next.pop_front(), document.calls.len())
        };
        Box::pin(async move {
            match next {
                Some(Reply::Throws(error)) => {
                    let thrown = json!({"exception": {"description": error}});
                    return Ok(json!({"exceptionDetails": thrown}));
                }
                Some(Reply::Answers(answer)) => return Ok(json!({"result": {"value": answer}})),
                Some(Reply::AnswersLate(go)) => {
                    locked(&document).shows = Some(what);
                    let _ = go.await;
                    return Ok(json!({"result": {"value": drawn(&args)}}));
                }
                Some(Reply::DrawsLate(go)) => {
                    let _ = go.await;
                    if locked(&document).calls.len() != call {
                        let error = "Error: pull_request.superseded: a newer one was opened";
                        let thrown = json!({"exception": {"description": error}});
                        return Ok(json!({"exceptionDetails": thrown}));
                    }
                }
                None => {}
            }
            let mut document = locked(&document);
            if draws {
                document.shows = Some(what);
                return Ok(json!({"result": {"value": drawn(&args)}}));
            }
            document.shows = Some(
                args["kind"]
                    .as_str()
                    .or(args["tab"].as_str())
                    .unwrap_or(&tool)
                    .to_owned(),
            );
            Ok(json!({"result": {"value": {"ok": true}}}))
        })
    }

    fn on_event(&self, _: EventListener) -> Subscription {
        Subscription::new(|| {})
    }
}

struct World {
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    /// How often the profile was read.
    version: std::cell::Cell<i64>,
}

fn mission_control() -> RightPanelTab {
    RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned())
}

fn owner(thread: &str) -> PanelOwner {
    PanelOwner::new(ENV, thread)
}

fn row(id: &str) -> Value {
    json!({"id": id, "driver": "orbit", "url": format!("https://{id}.orbit.test/"),
           "capabilities": ["api.send"], "webmcp": true})
}

fn link(repository: &str, number: i64) -> Value {
    json!({
        "host": "github.com", "repository": repository, "number": number,
        "url": format!("https://github.com/{repository}/pull/{number}"), "source": "manual",
        "linkedAt": "2026-11-22T15:00:00.000Z", "snapshot": null, "stack": null
    })
}

impl World {
    /// The app on [`THREAD`], which links pull request 7 of two repositories, with Mission Control
    /// and Linked items in its profile. A page is `loaded` at once, or when the test says.
    fn new(cx: &mut TestAppContext, loaded: bool) -> Self {
        script_pages(cx, loaded);
        let (window, app) = mount_app(cx);
        let mut shell = two_project_shell();
        for (id, project) in [(OTHER, "proj-other"), (GENERAL, "proj-scratch")] {
            shell.threads.push(make_thread_shell(super::ThreadSeedSpec {
                id,
                project_id: project,
                title: id,
                status: "completed",
                activity_run_status: None,
                pinned_at: None,
                settled_at: None,
                pending_kind: None,
            }));
        }
        for thread in shell.threads.iter_mut().filter(|t| t.id == THREAD) {
            // The latest link is listed first.
            let links = [link("acme/lib", 7), link("acme/app", 7)];
            thread.pull_requests = Some(links.map(|l| from_json(l).expect("a link")).into());
        }
        shell.synchronized = true;
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(shell, cx);
                app.set_scratch_project_for_test(Some("proj-scratch"));
                app.learn_primary_environment_for_test(ENV, cx);
                app.select_thread(THREAD, cx);
            });
        });
        let world = Self {
            window,
            app,
            version: std::cell::Cell::new(1),
        };
        world.register(cx, &[MISSION_CONTROL_ADDON_ID, LINKED_ITEMS_ADDON_ID]);
        world
    }

    /// The profile registers just these panels.
    fn register(&self, cx: &mut TestAppContext, ids: &[&str]) {
        self.version.set(self.version.get() + 1);
        let rows: Vec<_> = ids.iter().map(|id| row(id)).collect();
        let fetch = crate::orbit_sync::tests::panel_fetch(1, self.version.get(), json!(rows));
        self.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx)
        });
    }

    fn update<R>(
        &self,
        cx: &mut TestAppContext,
        change: impl FnOnce(&mut ConnMacApp, &mut gpui_kit::Context<'_, ConnMacApp>) -> R,
    ) -> R {
        let changed = cx.update(|cx| self.app.update(cx, change));
        render_frames(cx, self.window);
        changed
    }

    fn show(&self, cx: &mut TestAppContext, thread: &str) {
        self.update(cx, |app, cx| app.select_thread(thread, cx));
    }

    fn page(
        &self,
        cx: &mut TestAppContext,
        thread: &str,
        id: &str,
    ) -> Option<Entity<WebPanelHost>> {
        cx.read(|cx| {
            let panel = self.app.read(cx).right_panel_for_test().read(cx);
            panel.owner_addon_host_for_test(&owner(thread), id)
        })
    }

    /// The cold page of `thread` finished loading.
    fn load(&self, cx: &mut TestAppContext, thread: &str) {
        let page = self
            .page(cx, thread, MISSION_CONTROL_ADDON_ID)
            .expect("mounted for the request");
        cx.update(|cx| page.update(cx, |page, cx| page.page_loaded_for_test(cx)));
        self.pass(cx, Duration::from_millis(250));
    }

    fn pass(&self, cx: &mut TestAppContext, time: Duration) {
        cx.run_until_parked();
        cx.executor().advance_clock(time);
        render_frames(cx, self.window);
    }

    /// A pull request link in the thread was clicked.
    fn click_link(&self, cx: &mut TestAppContext, repository: &str, number: i64) {
        let chat = cx.read(|cx| self.app.read(cx).chat_for_test());
        let url = format!("https://github.com/{repository}/pull/{number}");
        let pr = crate::pr_link::parse_change_request_url(&url).expect("a pull request");
        cx.update(|cx| {
            chat.update(cx, |_, cx| {
                cx.emit(crate::chat::ChatEvent::OpenPullRequestLink(pr));
            });
        });
        render_frames(cx, self.window);
    }

    /// An agent of `thread` calls tool `name` of panel `id`.
    fn agent(
        &self,
        cx: &mut TestAppContext,
        thread: &str,
        id: &str,
        name: &str,
        args: Value,
    ) -> oneshot::Receiver<conn_contract::source::DesktopPanelResponse> {
        self.update(cx, |app, cx| {
            let request = panel_request(json!({
                "requestId": "open", "threadId": thread, "panel": "addon", "addonId": id,
                "addonAction": "call_tool", "addonTool": name, "addonArgs": args,
                "focusWindow": false,
            }));
            app.dispatch_agent_panel_request_for_test(request, None, cx)
        })
    }

    fn agent_opens(
        &self,
        cx: &mut TestAppContext,
        thread: &str,
        repository: &str,
    ) -> oneshot::Receiver<conn_contract::source::DesktopPanelResponse> {
        let args = json!({"kind": "pull-request", "repository": repository, "number": 7});
        self.agent(cx, thread, MISSION_CONTROL_ADDON_ID, "orbit_inspect", args)
    }

    /// Why the last pull request of the shown thread did not open, as its panel says.
    fn failure(&self, cx: &mut TestAppContext) -> Option<String> {
        render_frames(cx, self.window);
        let failure = cx.read(|cx| {
            let panel = self.app.read(cx).right_panel_for_test().read(cx);
            panel.pull_request_failure_for_test()
        });
        let shown = failure.map(|failure| failure.message().to_owned());
        if let Some(message) = &shown {
            assert!(labelled(cx, self.window, message), "drawn: {message}");
        }
        shown
    }

    fn tab(&self, cx: &mut TestAppContext) -> RightPanelTab {
        cx.read(|cx| self.app.read(cx).layout().right_panel_tab.clone())
    }

    fn tabs(&self, cx: &mut TestAppContext, thread: &str) -> Vec<PanelSurface> {
        cx.read(|cx| {
            let tabs = self.app.read(cx).tabs_of_for_test(&owner(thread));
            tabs.map(|tabs| tabs.tabs().to_vec()).unwrap_or_default()
        })
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .expect("window");
        render_frames(cx, self.window);
    }
}

/// Page calls run on the app's Tokio runtime: polls until `done` holds.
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
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn answer(
    cx: &mut TestAppContext,
    mut reply: oneshot::Receiver<conn_contract::source::DesktopPanelResponse>,
) -> Result<Value, String> {
    let mut answer = None;
    wait_for(cx, "answer", |_| {
        answer = reply.try_recv().ok();
        answer.is_some()
    });
    let answer = answer.expect("an answer").panel;
    if answer.ok {
        Ok(answer.addon_result.unwrap_or_default())
    } else {
        Err(answer.error.unwrap_or_default())
    }
}

fn shows(thread: &str) -> Option<String> {
    locked(&document(thread)).shows.clone()
}

fn calls(thread: &str) -> Vec<(String, Value)> {
    locked(&document(thread)).calls.clone()
}

fn wait_until_it_shows(cx: &mut TestAppContext, thread: &str, what: &str) {
    let what = Some(what.to_owned());
    wait_for(cx, "pull request", |_| shows(thread) == what);
    cx.run_until_parked();
}

fn exact(repository: &str) -> (String, Value) {
    let args = json!({"kind": "pull-request", "host": "github.com", "repository": repository,
                      "number": 7});
    ("orbit_inspect".to_owned(), args)
}

/// A link in the thread, one in its details, one in Linked items and an agent's call each show
/// exactly their pull request, on a page that starts for it and on one that is there. The number
/// alone tells nothing: two repositories have a pull request 7.
#[gpui_kit::test]
fn mission_control_pr_open_shows_the_exact_pull_request_from_every_source(cx: &mut TestAppContext) {
    #[derive(Clone, Copy, Debug)]
    enum Source {
        Thread,
        Details,
        LinkedItems,
        Agent,
    }
    for source in [
        Source::Thread,
        Source::Details,
        Source::LinkedItems,
        Source::Agent,
    ] {
        let service = AutoService::new();
        cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
        let world = World::new(cx, false);
        for (repository, warm) in [("acme/app", false), ("acme/lib", true)] {
            let case = format!("{source:?}, warm: {warm}");
            let mut agents = None;
            let mut forwarded = None;
            match source {
                Source::Thread => world.click_link(cx, repository, 7),
                Source::Details => {
                    click_row(
                        cx,
                        world.window,
                        "Toggle thread details panel",
                        MouseButton::Left,
                    );
                    render_frames(cx, world.window);
                    // The latest link is the first row, and the only one until all show.
                    if warm {
                        let more = "Show 1 more pull requests";
                        click_row(cx, world.window, more, MouseButton::Left);
                        render_frames(cx, world.window);
                    }
                    let row = if repository == "acme/app" { 0_u64 } else { 1 };
                    cx.update_window(world.window, |_, window, cx| {
                        window.render_frame(cx);
                        window.click(("thread-details-pr", row), cx);
                    })
                    .expect("window");
                    render_frames(cx, world.window);
                }
                Source::LinkedItems => {
                    let tab = RightPanelTab::Addon(LINKED_ITEMS_ADDON_ID.to_owned());
                    world.update(cx, |app, cx| app.select_right_panel_tab(tab, cx));
                    let page = world
                        .page(cx, THREAD, LINKED_ITEMS_ADDON_ID)
                        .expect("mounted");
                    let session = cx
                        .read(|cx| page.read(cx).session_id())
                        .expect("its bridge");
                    let id = 1 + u64::from(warm);
                    forwarded = Some(id);
                    service.inject(&RuntimeEvent::Message(
                        forward(id, session, repository),
                        service.reply_handle(),
                    ));
                    render_frames(cx, world.window);
                }
                Source::Agent => agents = Some(world.agent_opens(cx, THREAD, repository)),
            }
            assert_eq!(world.tab(cx), mission_control(), "{case}");
            if !warm {
                assert!(
                    calls(THREAD).is_empty(),
                    "{case}: the page is not there yet"
                );
                world.load(cx, THREAD);
            }
            wait_until_it_shows(cx, THREAD, &format!("\"{repository}\"#7"));
            assert_eq!(calls(THREAD).last(), Some(&exact(repository)), "{case}");
            assert_eq!(
                calls(THREAD).len(),
                1 + usize::from(warm),
                "{case}: asked once"
            );
            if let Some(reply) = agents {
                let opened = answer(cx, reply).expect("it opened");
                assert_eq!(opened["repository"], repository, "{case}");
                assert_eq!(opened["number"], 7, "{case}");
            }
            if let Some(id) = forwarded {
                wait_for(cx, "reply", |_| forward_reply(&service, id).is_some());
                let replied = forward_reply(&service, id).expect("replied");
                assert_eq!(replied, (200, json!({"ok": true})), "{case}");
            }
            assert_eq!(world.failure(cx), None, "{case}");
            assert_eq!(world.tab(cx), mission_control(), "{case}");
        }
        // The Linked items page, and so its agent tool, hears of a failure and a bad request too.
        if let Source::LinkedItems = source {
            let page = world
                .page(cx, THREAD, LINKED_ITEMS_ADDON_ID)
                .expect("parked behind");
            let session = cx.read(|cx| page.read(cx).session_id()).expect("open");
            let gone = "Error: pull_request.not_found: https://mc.test/?token=synthetic-marker";
            for (id, repository, status, code) in [
                (8, "acme/app", 502, "pull_request.not_found: "),
                (9, "acme", 400, "pull_request.invalid: "),
            ] {
                let thrown = Reply::Throws(gone.to_owned());
                locked(&document(THREAD)).next.push_back(thrown);
                service.inject(&RuntimeEvent::Message(
                    forward(id, session, repository),
                    service.reply_handle(),
                ));
                wait_for(cx, "reply", |_| forward_reply(&service, id).is_some());
                let (answered, body) = forward_reply(&service, id).expect("replied");
                let error = body["error"].as_str().unwrap_or_default();
                assert_eq!(answered, status, "{body}");
                assert!(error.starts_with(code) && !error.contains("synthetic-marker"));
                assert!(world.failure(cx).is_some(), "{code}");
            }
        }
        assert!(crate::panels::external_opens::take().is_empty());
        cx.update(|cx| cx.remove_global::<TestPanelPages>());
    }
}

/// The Linked items page posts `openPullRequest` for pull request 7 of `repository`.
fn forward(
    id: u64,
    session_id: conn_panel_browser::panel_service::BridgeSessionId,
    repository: &str,
) -> conn_panel_browser::panel_service::ServiceToShell {
    forward_number(id, session_id, repository, 7)
}

fn open_action(repository: &str, number: i64) -> Value {
    json!({
        "action": "openPullRequest", "host": "github.com", "repository": repository,
        "number": number, "url": format!("https://github.com/{repository}/pull/{number}"),
    })
}

fn forward_number(
    id: u64,
    session_id: conn_panel_browser::panel_service::BridgeSessionId,
    repository: &str,
    number: i64,
) -> conn_panel_browser::panel_service::ServiceToShell {
    let action = open_action(repository, number);
    from_json(json!({
        "type": "forward_request", "forward_id": id, "session_id": session_id,
        "request": {"kind": "host_action", "action": action},
    }))
    .expect("the service's message")
}

/// What that page hears back: the status and the body.
pub(super) fn forward_reply(service: &AutoService, id: u64) -> Option<(u16, Value)> {
    use conn_panel_browser::panel_service::ShellToService;
    service
        .sent()
        .into_iter()
        .find_map(|command| match command {
            ShellToService::ForwardReply {
                forward_id,
                outcome,
            } if forward_id.0 == id => Some(outcome.envelope(true)),
            _ => None,
        })
}

/// A thread without a project opens a pull request like any other.
#[gpui_kit::test]
fn mission_control_pr_open_needs_no_project(cx: &mut TestAppContext) {
    let world = World::new(cx, true);
    world.show(cx, GENERAL);
    world.click_link(cx, "acme/app", 7);
    wait_until_it_shows(cx, GENERAL, "\"acme/app\"#7");
    assert_eq!(calls(GENERAL), [exact("acme/app")]);
    assert_eq!(world.tab(cx), mission_control());
    assert_eq!(world.failure(cx), None);
}

/// Whatever goes wrong, the caller gets a stable code, the panel says so, and the page stays on what
/// it showed with its typed text. Nothing else is asked of it: no overview, no reload. The next try
/// succeeds, and the failure is gone.
#[gpui_kit::test]
fn mission_control_pr_open_failures_show_and_reach_the_caller(cx: &mut TestAppContext) {
    use conn_panel_browser::isolated_surface::SurfaceEvent;

    let secret = "https://mc.test/?bridge=x&token=synthetic-marker";
    let throws = |code: &str| {
        let thrown = format!("Error: {code}: at {secret}\n    at open ({secret}:1:1)");
        (Reply::Throws(thrown), code.to_owned())
    };
    let mut other = drawn(&json!({"repository": "acme/lib", "number": 7}));
    let failed = || "pull_request.failed".to_owned();
    let mut cases = vec![
        (Reply::Answers(other.clone()), failed()),
        (Reply::Answers(json!({"ok": true})), failed()),
        (
            Reply::Answers(json!({"ok": true, "tab": "pull-requests"})),
            failed(),
        ),
        (Reply::Answers(Value::Null), failed()),
        (
            Reply::Throws("Error: Unknown WebMCP tool: orbit_inspect".to_owned()),
            failed(),
        ),
        (
            Reply::Throws("Tool call 'orbit_inspect' timed out after 30s".to_owned()),
            "pull_request.timeout".to_owned(),
        ),
    ];
    other["repository"] = json!("acme/app");
    other["ok"] = json!(false);
    cases.push((Reply::Answers(other), failed()));
    for code in [
        "pull_request.invalid",
        "pull_request.not_found",
        "pull_request.no_access",
        "pull_request.rate_limited",
        "pull_request.offline",
        "pull_request.failed",
        "pull_request.timeout",
    ] {
        cases.push(throws(code));
    }

    let world = World::new(cx, true);
    // The page shows a task, and text is typed in it.
    let task = json!({"kind": "task", "id": 42});
    let id = MISSION_CONTROL_ADDON_ID;
    let reply = world.agent(cx, THREAD, id, "orbit_inspect", task);
    answer(cx, reply).expect("a task still opens");
    let page = world.page(cx, THREAD, id).expect("mounted");
    let typed = SurfaceEvent::UserInput { typed: true };
    cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&typed, cx)));
    for (reply, code) in cases {
        locked(&document(THREAD)).next.push_back(reply);
        let before = calls(THREAD).len();
        let reply = world.agent_opens(cx, THREAD, "acme/app");
        let error = answer(cx, reply).expect_err("it did not open");
        assert!(error.starts_with(&format!("{code}: ")), "{error}");
        assert!(!error.contains("synthetic-marker"), "{error}");
        let message = world.failure(cx).expect("the panel says so");
        assert!(
            error.ends_with(&message) && !message.contains("pull_request."),
            "{message}"
        );
        assert_eq!(
            shows(THREAD).as_deref(),
            Some("task"),
            "{code}: it stays there"
        );
        assert_eq!(
            calls(THREAD).len(),
            before + 1,
            "{code}: nothing else is asked"
        );
        let (same, unsent, reloads) = cx.read(|cx| {
            let now = page.read(cx);
            (
                now.is_visible(cx),
                now.has_unsaved_work(cx),
                now.reloads_for_test(),
            )
        });
        assert_eq!(
            (same, unsent, reloads),
            (true, true, 0),
            "{code}: the text is there"
        );
        assert_eq!(world.page(cx, THREAD, id).as_ref(), Some(&page), "{code}");
    }

    // Dismiss, then a failed link and its Retry.
    world.click(cx, DISMISS);
    assert_eq!(world.failure(cx), None);
    let (reply, _) = throws("pull_request.offline");
    locked(&document(THREAD)).next.push_back(reply);
    world.click_link(cx, "acme/app", 7);
    wait_for(cx, "failure", |cx| world.failure(cx).is_some());
    world.click(cx, RETRY);
    wait_until_it_shows(cx, THREAD, "\"acme/app\"#7");
    assert_eq!(world.failure(cx), None);
    assert_eq!(calls(THREAD).last(), Some(&exact("acme/app")));
}

/// Without Mission Control, without its tool, or with a page that never loads, there is an error
/// and no call, and the next try works once that is mended.
#[gpui_kit::test]
fn mission_control_pr_open_without_a_page_or_tool_says_so(cx: &mut TestAppContext) {
    let world = World::new(cx, false);
    world.register(cx, &[LINKED_ITEMS_ADDON_ID]);
    let reply = world.agent_opens(cx, THREAD, "acme/app");
    let error = answer(cx, reply).expect_err("there is no Mission Control");
    assert!(
        error.starts_with("pull_request.failed: Mission Control is not installed"),
        "{error}"
    );
    world.click_link(cx, "acme/app", 7);
    wait_for(cx, "failure", |cx| world.failure(cx).is_some());

    // The page does not load in time.
    world.register(cx, &[MISSION_CONTROL_ADDON_ID, LINKED_ITEMS_ADDON_ID]);
    let reply = world.agent_opens(cx, THREAD, "acme/app");
    world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
    world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
    let error = answer(cx, reply).expect_err("it never loaded");
    assert!(error.starts_with("pull_request.timeout: "), "{error}");
    assert!(world.failure(cx).is_some());

    // It loads later. What was given up is not asked of it then.
    world.load(cx, THREAD);
    assert!(calls(THREAD).is_empty());
    let page = world
        .page(cx, THREAD, MISSION_CONTROL_ADDON_ID)
        .expect("mounted");
    let offer = |cx: &mut TestAppContext, kinds: &[&str]| {
        let tools = json!({"type": "webmcp:tools_changed", "tools": [{
            "name": "orbit_inspect", "description": "",
            "inputSchema": {"type": "object", "properties": {"kind": {"enum": kinds}}},
        }]});
        cx.update(|cx| page.update(cx, |page, cx| page.webmcp_message_for_test(&tools, cx)));
    };
    offer(cx, &["node", "task"]);
    let reply = world.agent_opens(cx, THREAD, "acme/app");
    let error = answer(cx, reply).expect_err("it is too old");
    assert!(error.contains("Update the Orbit panel"), "{error}");
    assert!(
        calls(THREAD).is_empty(),
        "never called with a kind it does not take"
    );
    offer(cx, &["node", "task", "pull-request"]);
    world.click(cx, RETRY);
    wait_until_it_shows(cx, THREAD, "\"acme/app\"#7");
    assert_eq!(world.failure(cx), None);
}

/// A request belongs to the thread it was made in. Another thread that shows before the page is
/// there gets neither the pull request nor its failure, and stays on screen.
#[gpui_kit::test]
fn mission_control_pr_open_stays_with_the_thread_that_asked(cx: &mut TestAppContext) {
    for fails in [false, true] {
        let world = World::new(cx, false);
        let reply = world.agent_opens(cx, THREAD, "acme/app");
        world.show(cx, OTHER);
        let before = world.tab(cx);
        if fails {
            let error = "Error: pull_request.not_found: gone".to_owned();
            locked(&document(THREAD))
                .next
                .push_back(Reply::Throws(error));
        }
        world.load(cx, THREAD);
        assert_eq!(answer(cx, reply).is_err(), fails);
        assert_eq!(world.failure(cx), None, "not this thread's");
        assert!(calls(OTHER).is_empty());
        assert_eq!(world.tab(cx), before);
        assert!(
            !world
                .tabs(cx, OTHER)
                .contains(&PanelSurface::Kind(mission_control()))
        );
        let selected = cx.read(|cx| world.app.read(cx).layout().selected_thread_id.clone());
        assert_eq!(selected.as_deref(), Some(OTHER));

        // Back in its thread, it is there, or its failure is.
        world.show(cx, THREAD);
        assert_eq!(world.failure(cx).is_some(), fails);
        assert_eq!(world.tab(cx), mission_control());
        let there = (!fails).then(|| "\"acme/app\"#7".to_owned());
        assert_eq!(shows(THREAD), there);

        // An agent in a thread that does not show opens it there, tab and all, once it is there.
        let tab = PanelSurface::Kind(mission_control());
        let reply = world.agent_opens(cx, OTHER, "acme/lib");
        assert!(!world.tabs(cx, OTHER).contains(&tab), "not before it shows");
        if fails {
            let error = "Error: pull_request.no_access: no".to_owned();
            locked(&document(OTHER))
                .next
                .push_back(Reply::Throws(error));
        }
        world.load(cx, OTHER);
        assert_eq!(answer(cx, reply).is_err(), fails);
        cx.run_until_parked();
        assert_eq!(world.tabs(cx, OTHER).contains(&tab), !fails);
        assert_eq!(shows(THREAD), (!fails).then(|| "\"acme/app\"#7".to_owned()));
    }
}

/// Of two requests in one thread only the later one counts, whichever is answered first, and also
/// when neither page call was made yet. The earlier caller hears that it was replaced.
#[gpui_kit::test]
fn mission_control_pr_open_a_later_request_replaces_an_earlier_one(cx: &mut TestAppContext) {
    // On a cold page the first is never even asked for.
    let world = World::new(cx, false);
    let first = world.agent_opens(cx, THREAD, "acme/app");
    let second = world.agent_opens(cx, THREAD, "acme/lib");
    world.load(cx, THREAD);
    let error = answer(cx, first).expect_err("replaced");
    assert!(error.starts_with("pull_request.superseded: "), "{error}");
    assert_eq!(answer(cx, second).expect("open")["repository"], "acme/lib");
    let asked: Vec<_> = calls(THREAD)
        .into_iter()
        .map(|(_, args)| args["repository"].clone())
        .collect();
    assert_eq!(asked, ["acme/lib"]);

    // On a page that is there, the first one's late answer changes nothing, whether it was drawn
    // before the second or never got to.
    for late in ["answer", "draw"] {
        let (go, waits) = oneshot::channel();
        let reply = match late {
            "answer" => Reply::AnswersLate(waits),
            _ => Reply::DrawsLate(waits),
        };
        locked(&document(THREAD)).next.push_back(reply);
        let before = calls(THREAD).len();
        let first = world.agent_opens(cx, THREAD, "acme/app");
        wait_for(cx, "call", |_| calls(THREAD).len() == before + 1);
        let second = world.agent_opens(cx, THREAD, "acme/lib");
        assert!(answer(cx, second).is_ok());
        let _ = go.send(());
        let error = answer(cx, first).expect_err("replaced");
        assert!(
            error.starts_with("pull_request.superseded: "),
            "{late}: {error}"
        );
        assert_eq!(world.failure(cx), None, "{late}");
        assert_eq!(shows(THREAD).as_deref(), Some("\"acme/lib\"#7"), "{late}");
        let asked = calls(THREAD).split_off(before);
        assert_eq!(asked, [exact("acme/app"), exact("acme/lib")], "{late}");
    }

    // Closing the tab gives the request up, and reopening it starts clean.
    let (_go, waits) = oneshot::channel();
    locked(&document(THREAD))
        .next
        .push_back(Reply::AnswersLate(waits));
    let before = calls(THREAD).len();
    let reply = world.agent_opens(cx, THREAD, "acme/app");
    wait_for(cx, "call", |_| calls(THREAD).len() == before + 1);
    world.update(cx, |app, cx| {
        app.close_right_panel_tab(&PanelSurface::Kind(mission_control()), cx);
    });
    drop(_go);
    let error = answer(cx, reply).expect_err("given up");
    assert!(error.starts_with("pull_request.superseded: "), "{error}");
    world.update(cx, |app, cx| {
        app.select_right_panel_tab(mission_control(), cx)
    });
    assert_eq!(world.failure(cx), None);
}

/// An agent's malformed call is refused before the page hears of it. Its overview and task calls
/// are the page's own business, as before, and the retired panel takes none.
#[gpui_kit::test]
fn mission_control_pr_open_leaves_other_agent_calls_alone(cx: &mut TestAppContext) {
    let world = World::new(cx, true);
    let id = MISSION_CONTROL_ADDON_ID;
    let bad = json!({"tab": "pull-requests", "repository": "acme/app"});
    let reply = world.agent(cx, THREAD, id, "orbit_navigate", bad);
    let error = answer(cx, reply).expect_err("no number");
    assert!(error.starts_with("pull_request.invalid: "), "{error}");
    assert!(calls(THREAD).is_empty());

    for (tool, args) in [
        ("orbit_navigate", json!({"tab": "pull-requests"})),
        (
            "orbit_navigate",
            json!({"tab": "pull-requests", "query": "mine"}),
        ),
        ("orbit_inspect", json!({"kind": "task", "id": 42})),
    ] {
        let reply = world.agent(cx, THREAD, id, tool, args.clone());
        answer(cx, reply).expect("it opened");
        assert_eq!(
            calls(THREAD).last(),
            Some(&(tool.to_owned(), args)),
            "as written"
        );
    }
    // One pull request gets the contract's fields and no others, whatever else the agent wrote.
    let inspect = json!({"kind": "pull-request", "repository": "acme/app", "number": 7});
    let navigate = json!({"tab": "pull-requests", "repository": "acme/app", "number": 7});
    let with = |args: &Value, more: Value| {
        let mut args = args.clone();
        let fields = args.as_object_mut().expect("fields");
        fields.extend(more.as_object().expect("fields").clone());
        args
    };
    let more = json!({"logs": true, "subroute": "checks", "id": 7, "name": "acme/app"});
    let filters = json!({"query": "x", "node": "n", "project": "p", "status": "open",
                         "subroute": "checks", "host": "GitHub.com"});
    for (tool, args, sent) in [
        ("orbit_inspect", inspect.clone(), &inspect),
        ("orbit_inspect", with(&inspect, more), &inspect),
        ("orbit_navigate", navigate.clone(), &navigate),
        ("orbit_navigate", with(&navigate, filters), &navigate),
    ] {
        let sent = with(sent, json!({"host": "github.com"}));
        let reply = world.agent(cx, THREAD, id, tool, args);
        answer(cx, reply).expect("it opened");
        assert_eq!(calls(THREAD).last(), Some(&(tool.to_owned(), sent)));
    }
    // A field that names something else is a contradiction, not an extra.
    let before = calls(THREAD).len();
    for other in [json!({"id": 8}), json!({"name": "acme/lib"})] {
        let reply = world.agent(cx, THREAD, id, "orbit_inspect", with(&inspect, other));
        let error = answer(cx, reply).expect_err("which one is meant?");
        assert!(error.starts_with("pull_request.invalid: "), "{error}");
    }
    assert_eq!(calls(THREAD).len(), before);

    let args = json!({"repository": "acme/app", "number": 7});
    let retired = conn_state::RETIRED_PULL_REQUEST_ADDON_ID;
    let reply = world.agent(cx, THREAD, retired, "open_pull_request", args);
    let error = answer(cx, reply).expect_err("it is gone");
    assert!(error.contains("is not installed"), "{error}");
}

/// A task that still had to open does not take the page away from a pull request asked for later, and
/// a task opened later clears its failure.
#[gpui_kit::test]
fn mission_control_pr_open_and_tasks_take_turns(cx: &mut TestAppContext) {
    let world = World::new(cx, false);
    cx.update_window(world.window, |_, window, cx| {
        world.app.update(cx, |app, cx| {
            assert!(app.handle_deep_link("orbit://task/42", cx));
            app.open_pull_request_link(None, "acme/app", 7, "", window, cx);
        });
    })
    .expect("window");
    render_frames(cx, world.window);
    world.load(cx, THREAD);
    wait_until_it_shows(cx, THREAD, "\"acme/app\"#7");
    world.pass(cx, Duration::from_secs(1));
    assert_eq!(shows(THREAD).as_deref(), Some("\"acme/app\"#7"));

    let error = "Error: pull_request.not_found: gone".to_owned();
    locked(&document(THREAD))
        .next
        .push_back(Reply::Throws(error));
    world.click_link(cx, "acme/lib", 7);
    wait_for(cx, "failure", |cx| world.failure(cx).is_some());
    world.update(cx, |app, cx| {
        assert!(app.handle_deep_link("orbit://task/42", cx));
    });
    wait_until_it_shows(cx, THREAD, "task");
    assert_eq!(world.failure(cx), None);
}

/// An agent opens a pull request in a thread that does not show, and the user goes there before the
/// page has loaded. The pull request has its one tab there, as if the thread had stayed behind.
#[gpui_kit::test]
fn mission_control_pr_open_has_a_tab_in_a_thread_shown_meanwhile(cx: &mut TestAppContext) {
    let tab = PanelSurface::Kind(mission_control());
    for back_again in [false, true] {
        let world = World::new(cx, false);
        let before = world.tabs(cx, THREAD);
        let reply = world.agent_opens(cx, OTHER, "acme/app");
        world.show(cx, OTHER);
        if back_again {
            world.show(cx, THREAD);
        }
        world.load(cx, OTHER);
        let opened = answer(cx, reply).expect("it opened");
        assert_eq!(opened["repository"], "acme/app");
        let page = world
            .page(cx, OTHER, MISSION_CONTROL_ADDON_ID)
            .expect("kept");
        let route = "/#/pull-requests/app/7";
        let address = cx.read(|cx| page.read(cx).resting_url());
        let address = format!("{}{route}", address.trim_end_matches('/'));
        cx.update(|cx| page.update(cx, |page, cx| page.address_changed_for_test(&address, cx)));
        cx.run_until_parked();

        let count = |tabs: Vec<PanelSurface>| tabs.into_iter().filter(|t| *t == tab).count();
        assert_eq!(count(world.tabs(cx, OTHER)), 1, "back again: {back_again}");
        assert_eq!(
            world.tabs(cx, THREAD),
            before,
            "the other thread is as it was"
        );
        world.show(cx, OTHER);
        assert_eq!(world.tab(cx), mission_control(), "back again: {back_again}");
        assert_eq!(world.page(cx, OTHER, MISSION_CONTROL_ADDON_ID), Some(page));
        let shared = cx.read(|cx| world.app.read(cx).shared_tabs_for_test(&owner(OTHER)));
        let place = shared.expect("shared").tabs[0].destination.clone();
        assert_eq!(place, conn_state::thread_tabs::Destination::route(route));
        assert_eq!(shows(OTHER).as_deref(), Some("\"acme/app\"#7"));
        assert!(calls(THREAD).is_empty());
    }
}

/// The page failed to load, so it cannot answer. Retry above it loads it again and opens the same
/// pull request once, however often the load failed before. A page that is there is not reloaded.
#[gpui_kit::test]
fn mission_control_pr_open_retry_recovers_a_page_that_did_not_load(cx: &mut TestAppContext) {
    use super::panels_load_errors::{deliver, load, net_failure};

    let world = World::new(cx, false);
    world.click_link(cx, "acme/app", 7);
    let page = world
        .page(cx, THREAD, MISSION_CONTROL_ADDON_ID)
        .expect("mounted");
    let address = cx.read(|cx| page.read(cx).resting_url());
    deliver(cx, &page, net_failure(&address, -106));
    let give_up = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
        }
        wait_for(cx, "failure", |cx| world.failure(cx).is_some());
    };
    give_up(cx);
    for attempt in 1..=2 {
        world.click(cx, RETRY);
        let reloads = cx.read(|cx| page.read(cx).reloads_for_test());
        assert_eq!(reloads, attempt, "Retry loads the page");
        if attempt == 1 {
            // The network is still away.
            deliver(cx, &page, net_failure(&address, -106));
            give_up(cx);
        }
    }
    assert!(calls(THREAD).is_empty(), "nothing was there to ask");
    load(cx, &page, &address);
    world.pass(cx, Duration::from_millis(250));
    wait_until_it_shows(cx, THREAD, "\"acme/app\"#7");
    world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
    assert_eq!(calls(THREAD), [exact("acme/app")], "once");
    assert_eq!(world.failure(cx), None);
    assert!(cx.read(|cx| page.read(cx).load_failure().is_none()));

    // The page is fine and holds text now, and Mission Control refuses the next one.
    let typed = conn_panel_browser::isolated_surface::SurfaceEvent::UserInput { typed: true };
    cx.update(|cx| page.update(cx, |page, cx| page.surface_event_for_test(&typed, cx)));
    let gone = "Error: pull_request.offline: away".to_owned();
    locked(&document(THREAD))
        .next
        .push_back(Reply::Throws(gone));
    world.click_link(cx, "acme/lib", 7);
    wait_for(cx, "failure", |cx| world.failure(cx).is_some());
    world.click(cx, RETRY);
    wait_until_it_shows(cx, THREAD, "\"acme/lib\"#7");
    let (reloads, unsent) = cx.read(|cx| {
        let page = page.read(cx);
        (page.reloads_for_test(), page.has_unsaved_work(cx))
    });
    assert_eq!((reloads, unsent), (2, true), "left alone");
}

/// The page takes longer than one wait to load, and another pull request is asked for by then. Only
/// that one reaches the page, also when it fails there.
#[gpui_kit::test]
fn mission_control_pr_open_never_sends_a_replaced_request(cx: &mut TestAppContext) {
    for newer_fails in [false, true] {
        let world = World::new(cx, false);
        let first = world.agent_opens(cx, THREAD, "acme/app");
        world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
        let second = world.agent_opens(cx, THREAD, "acme/lib");
        world.pass(cx, Duration::from_secs(1));
        if newer_fails {
            let gone = "Error: pull_request.not_found: gone".to_owned();
            locked(&document(THREAD))
                .next
                .push_back(Reply::Throws(gone));
        }
        world.load(cx, THREAD);
        let error = answer(cx, first).expect_err("replaced");
        assert!(error.starts_with("pull_request.superseded: "), "{error}");
        assert_eq!(answer(cx, second).is_err(), newer_fails);
        world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
        assert_eq!(
            calls(THREAD),
            [exact("acme/lib")],
            "newer fails: {newer_fails}"
        );
        let there = (!newer_fails).then(|| "\"acme/lib\"#7".to_owned());
        assert_eq!(shows(THREAD), there);
        let failure = world.failure(cx);
        assert_eq!(failure.is_some(), newer_fails);
        assert!(failure.is_none_or(|failure| failure.contains("acme/lib#7")));
    }
}

/// A page reports its tools while it still loads. The pull request waits for the page, and is not
/// given up as late.
#[gpui_kit::test]
fn mission_control_pr_open_waits_for_a_page_that_reports_tools_early(cx: &mut TestAppContext) {
    let world = World::new(cx, false);
    let reply = world.agent_opens(cx, THREAD, "acme/app");
    let page = world
        .page(cx, THREAD, MISSION_CONTROL_ADDON_ID)
        .expect("mounted");
    let tools = json!({"type": "webmcp:tools_changed", "tools": [{
        "name": "orbit_inspect", "description": "",
        "inputSchema": {"type": "object", "properties": {"kind": {"enum": ["pull-request"]}}},
    }]});
    cx.update(|cx| page.update(cx, |page, cx| page.webmcp_message_for_test(&tools, cx)));
    world.pass(cx, Duration::from_secs(3));
    assert!(calls(THREAD).is_empty(), "it is not there yet");
    world.load(cx, THREAD);
    answer(cx, reply).expect("it opened");
    assert_eq!(calls(THREAD), [exact("acme/app")]);
    assert_eq!(world.failure(cx), None);
}

/// The bridge itself refuses an `openPullRequest` that names no pull request, before anything opens
/// or any page is asked.
#[gpui_kit::test]
fn mission_control_pr_open_with_number_zero_stops_at_the_bridge(cx: &mut TestAppContext) {
    use conn_panel_browser::web_host_bridge::{HostPanelAction, validate_host_action};

    let service = AutoService::new();
    cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
    let world = World::new(cx, true);
    let linked = RightPanelTab::Addon(LINKED_ITEMS_ADDON_ID.to_owned());
    world.update(cx, |app, cx| app.select_right_panel_tab(linked.clone(), cx));
    let page = world
        .page(cx, THREAD, LINKED_ITEMS_ADDON_ID)
        .expect("mounted");
    let session = cx
        .read(|cx| page.read(cx).session_id())
        .expect("its bridge");
    let tabs = world.tabs(cx, THREAD);
    let capabilities = ["api.send".to_owned()].into_iter().collect();
    for (id, number) in [(1, 0), (2, -1)] {
        let action = open_action("acme/app", number);
        let decoded: HostPanelAction = from_json(action).expect("decodes");
        let refused = Err((400, "Invalid pull request target"));
        assert_eq!(validate_host_action(&capabilities, &decoded), refused);
        service.inject(&RuntimeEvent::Message(
            forward_number(id, session, "acme/app", number),
            service.reply_handle(),
        ));
        render_frames(cx, world.window);
        let reply = forward_reply(&service, id).expect("refused at once");
        assert_eq!(
            reply,
            (400, json!({"error": "Invalid pull request target"}))
        );
        assert_eq!(world.tab(cx), linked, "{number}");
        assert_eq!(world.tabs(cx, THREAD), tabs, "{number}");
        assert_eq!(world.failure(cx), None);
        assert!(world.page(cx, THREAD, MISSION_CONTROL_ADDON_ID).is_none());
        assert!(calls(THREAD).is_empty());
        assert!(crate::panels::external_opens::take().is_empty());
    }
}

/// The first pull request in a thread asks for Mission Control's page before the panel service made
/// its session, when there is only a placeholder. It waits for the session and the page, shown or in
/// a thread that does not show, and is sent once. A later one asked for meanwhile replaces it.
#[gpui_kit::test]
fn mission_control_pr_open_waits_for_a_fresh_pages_session(cx: &mut TestAppContext) {
    use conn_panel_browser::isolated_surface::TestViewOpener;

    for (thread, replaced) in [
        (THREAD, false),
        (OTHER, false),
        (THREAD, true),
        (OTHER, true),
    ] {
        let case = format!("{thread}, replaced: {replaced}");
        let service = AutoService::new();
        cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
        let world = World::new(cx, false);
        let views = std::rc::Rc::new(std::cell::Cell::new(0));
        let made = views.clone();
        cx.update(|cx| {
            cx.set_global(TestViewOpener(std::rc::Rc::new(move |_, _| {
                made.set(made.get() + 1);
                Err(conn_web::WebError::Profile("no Chromium here".to_owned()))
            })));
        });
        service.set_manual(true);
        let mut first = world.agent_opens(cx, thread, "acme/app");
        world.pass(cx, Duration::from_secs(1));
        assert!(first.try_recv().is_err(), "{case}: no session yet");
        let second = replaced.then(|| world.agent_opens(cx, thread, "acme/lib"));
        world.pass(cx, Duration::from_secs(1));
        assert_eq!(world.failure(cx), None, "{case}");
        assert_eq!(views.get(), 0, "{case}: nothing to show yet");

        service.set_manual(false);
        service.release_held();
        render_frames(cx, world.window);
        assert_eq!(views.get(), 1, "{case}: its page is made, hidden or not");
        assert!(first.try_recv().is_err(), "{case}: it still loads");
        assert!(calls(thread).is_empty(), "{case}");
        world.load(cx, thread);
        let repository = if let Some(second) = second {
            let error = answer(cx, first).expect_err("replaced");
            assert!(error.starts_with("pull_request.superseded: "), "{error}");
            answer(cx, second).expect("open");
            "acme/lib"
        } else {
            answer(cx, first).expect("open");
            "acme/app"
        };
        world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
        assert_eq!(calls(thread), [exact(repository)], "{case}: once");
        assert_eq!(world.failure(cx), None, "{case}");
        cx.update(|cx| cx.remove_global::<TestViewOpener>());
    }
}

/// A session that never comes ends in a timeout, and one that cannot come in an error at once. The
/// next try works once the service does.
#[gpui_kit::test]
fn mission_control_pr_open_without_a_session_is_bounded(cx: &mut TestAppContext) {
    for refused in [false, true] {
        let service = AutoService::new();
        cx.update(|cx| PanelSessions::install(service.clone(), None, cx));
        let world = World::new(cx, false);
        service.set_connect_fails(refused);
        service.set_manual(true);
        let mut reply = world.agent_opens(cx, THREAD, "acme/app");
        if refused {
            // Another panel opened the connection already: this one ends.
            service.inject(&RuntimeEvent::Lost);
        } else {
            world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
            assert!(reply.try_recv().is_err(), "still in time");
            world.pass(cx, PAGE_LOAD_WAIT_TIMEOUT);
        }
        let error = answer(cx, reply).expect_err("no page");
        let code = if refused { "failed" } else { "timeout" };
        assert!(
            error.starts_with(&format!("pull_request.{code}: ")),
            "{error}"
        );
        assert!(world.failure(cx).is_some());

        service.set_connect_fails(false);
        service.set_manual(false);
        service.release_held();
        world.click(cx, RETRY);
        world.load(cx, THREAD);
        wait_until_it_shows(cx, THREAD, "\"acme/app\"#7");
        assert_eq!(calls(THREAD), [exact("acme/app")]);
        assert_eq!(world.failure(cx), None);
    }
}
