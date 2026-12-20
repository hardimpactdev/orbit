//! Hosted web panel preview switching (8D-3): the explicit per-task opt-in, the health probe,
//! the profile's compare-and-set claim and its restoration on Finish, Cancel, start and
//! reconnect. A scripted Hub serves `GET /tasks/{id}` and the profile's versioned
//! `sections.panels`, so the real `OrbitProfileClient` compare-and-set runs against it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
use conn_desktop::orbit::{
    GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitProfileClient,
    OrbitTasksClient, TasksInvalidation,
};
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};
use serde_json::{Value, json};

use super::browser_tabs::{
    CACHED_PREVIEW, HubTasks, PREVIEW_ENV, PREVIEW_TASK, cached_preview, mount_preview_app,
    settle_preview,
};
use super::{open_thread_browser, render_frames};
use crate::app::ConnApp;
use crate::app::panel_route::{PreviewHealthProbe, PreviewProbeTransport, ProbeResponse};

const THREAD: &str = "thread-selected";
const PROFILE: i64 = 7;
const PROJECT: i64 = 7;
const OTHER_TASK: i64 = 630;

type Edit = Box<dyn FnOnce(&mut Value) + Send>;

/// The Hub's tasks and the bound profile's `panels` section.
#[derive(Default)]
struct RouteHubState {
    /// Each task's replies; the last one keeps answering.
    tasks: HashMap<i64, VecDeque<(u16, Value)>>,
    task_reads: Vec<i64>,
    version: i64,
    section: Value,
    patches: usize,
    always_conflict: bool,
    /// Another writer's edit, made just before the next PATCH arrives (so it conflicts).
    race: Option<Edit>,
}

struct RouteHub(Mutex<RouteHubState>);

impl RouteHub {
    fn new(items: Value) -> Arc<Self> {
        Arc::new(Self(Mutex::new(RouteHubState {
            version: 5,
            section: json!({ "schema": 2, "items": items }),
            ..RouteHubState::default()
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, RouteHubState> {
        self.0.lock().expect("hub")
    }

    fn set_task(&self, task_id: i64, replies: Vec<(u16, Value)>) {
        self.state().tasks.insert(task_id, replies.into());
    }

    fn rows(&self) -> Vec<Value> {
        self.state().section["items"]
            .as_array()
            .expect("items")
            .clone()
    }

    fn row(&self, id: &str) -> Value {
        self.rows()
            .into_iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("no row {id}"))
    }

    fn patches(&self) -> usize {
        self.state().patches
    }

    /// Edits the section as another writer would, moving its version on.
    fn edit(&self, edit: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        edit(&mut state.section);
        state.version += 1;
    }

    fn race(&self, edit: impl FnOnce(&mut Value) + Send + 'static) {
        self.state().race = Some(Box::new(edit));
    }

    /// The profile read a start or a reconnect would finish with.
    fn fetch(&self, profile_id: i64) -> crate::orbit_sync::OrbitFetchResult {
        let state = self.state();
        crate::orbit_sync::tests::panel_fetch(
            profile_id,
            state.version,
            state.section["items"].clone(),
        )
    }

    fn settings_body(state: &RouteHubState) -> String {
        json!({ "data": {
            "profile_id": PROFILE, "version": 100 + state.version, "updated_at": "now",
            "settings": { "workspaces": [], "panels": state.section },
            "sections": { "panels": { "version": state.version } }
        }})
        .to_string()
    }
}

impl GatewayTransport for RouteHub {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let mut state = self.state();
        let response = if let Some(id) = request.path.strip_prefix("/tasks/") {
            let id: i64 = id.parse().expect("task id");
            state.task_reads.push(id);
            let replies = state.tasks.entry(id).or_default();
            let (status, body) = if replies.len() > 1 {
                replies.pop_front().expect("reply")
            } else {
                replies.front().cloned().unwrap_or((
                    404,
                    json!({ "error": { "code": "http.404", "message": "gone" } }),
                ))
            };
            GatewayResponse {
                status,
                body: body.to_string(),
            }
        } else {
            assert_eq!(request.path, format!("/profiles/{PROFILE}/settings"));
            if request.method == GatewayMethod::Patch {
                if let Some(race) = state.race.take() {
                    race(&mut state.section);
                    state.version += 1;
                }
                let body: Value =
                    serde_json::from_str(request.body.as_deref().expect("body")).expect("json");
                let patch = &body["sections"]["panels"];
                if state.always_conflict || patch["version"] != json!(state.version) {
                    let conflict = json!({ "error": {
                        "code": "conn.settings_version_conflict", "message": "conflict"
                    }});
                    return Box::pin(async move {
                        Ok(GatewayResponse {
                            status: 409,
                            body: conflict.to_string(),
                        })
                    });
                }
                state.section = patch["value"].clone();
                state.version += 1;
                state.patches += 1;
            }
            GatewayResponse {
                status: 200,
                body: Self::settings_body(&state),
            }
        };
        Box::pin(async move { Ok(response) })
    }
}

/// `GET /tasks/{id}` of an interactive task whose agent runs in [`THREAD`], with its preview and
/// `interactive.phase`.
fn task(task_id: i64, preview: Option<&str>, phase: Option<&str>) -> (u16, Value) {
    let mut task = json!({
        "id": task_id, "title": "Preview task", "status": "running",
        "project": { "id": PROJECT, "slug": "conn", "name": "Conn", "code": "CON" },
        "agents": [{
            "id": 1, "role": "implementer", "current": true,
            "conn": { "environment_id": PREVIEW_ENV, "thread_id": THREAD }
        }]
    });
    let mut interactive = json!({});
    if let Some(url) = preview {
        interactive["preview"] = json!({ "url": url, "node": "nick" });
    }
    if let Some(phase) = phase {
        interactive["phase"] = json!(phase);
    }
    task["interactive"] = interactive;
    (200, json!({ "data": task }))
}

fn live(task_id: i64) -> (u16, Value) {
    task(task_id, Some(CACHED_PREVIEW), Some("working"))
}

fn hosted(id: &str, name: &str, project: i64) -> Value {
    json!({ "id": id, "driver": "orbit", "name": name, "url": format!("https://{id}.example.com/"),
            "orbitProjectId": project, "extra": { "keep": true } })
}

/// The probe's network: the page's answer, the WebSocket's, and an optional gate the page read
/// waits on.
struct Network {
    status: u16,
    body: &'static str,
    upgrade: Result<(), &'static str>,
    upgrades: Mutex<Vec<String>>,
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl Network {
    fn new(status: u16, body: &'static str, upgrade: Result<(), &'static str>) -> Arc<Self> {
        Arc::new(Self {
            status,
            body,
            upgrade,
            upgrades: Mutex::default(),
            gate: Mutex::default(),
        })
    }

    fn healthy() -> Arc<Self> {
        Self::new(
            200,
            "<html>app</html>",
            Err("no WebSocket for a plain page"),
        )
    }

    /// Holds the next page read until the returned sender fires.
    fn hold(&self) -> tokio::sync::oneshot::Sender<()> {
        let (release, gate) = tokio::sync::oneshot::channel();
        *self.gate.lock().expect("gate") = Some(gate);
        release
    }

    /// Whether a page read has taken the gate [`Self::hold`] set, so it now waits on it.
    fn held_read_started(&self) -> bool {
        self.gate.lock().expect("gate").is_none()
    }

    fn upgrades(&self) -> Vec<String> {
        self.upgrades.lock().expect("upgrades").clone()
    }
}

impl PreviewProbeTransport for Network {
    fn get(&self, _url: &str) -> BoxFuture<'static, Result<ProbeResponse, String>> {
        let response = ProbeResponse {
            status: self.status,
            body: self.body.to_owned(),
        };
        let gate = self.gate.lock().expect("gate").take();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Ok(response)
        })
    }

    fn upgrade(&self, url: &str) -> BoxFuture<'static, Result<(), String>> {
        self.upgrades.lock().expect("upgrades").push(url.to_owned());
        let upgrade = self.upgrade.map_err(str::to_owned);
        Box::pin(async move { upgrade })
    }
}

struct Fixture {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    hub: Arc<RouteHub>,
}

impl Fixture {
    /// Mounts the app on [`THREAD`] with `items` on the bound profile, reading tasks and writing
    /// routes through one scripted Hub and checking previews over `network`.
    fn new(cx: &mut TestAppContext, items: Value, network: &Arc<Network>) -> Self {
        let (window, app) = mount_preview_app(cx, &HubTasks::new(Vec::new()));
        let hub = RouteHub::new(items);
        let probe = PreviewHealthProbe::new(network.clone(), Duration::from_secs(2));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_task_preview_client_for_test(OrbitTasksClient::new(hub.clone()));
                app.set_panel_route_client_for_test(OrbitProfileClient::new(hub.clone()));
                app.set_preview_probe_for_test(probe);
                app.select_thread(THREAD, cx);
            })
        });
        let fixture = Self { window, app, hub };
        fixture.read_profile(cx, PROFILE);
        fixture
    }

    /// A profile read (start, reconnect, profile change) lands, and its reconcile settles.
    fn read_profile(&self, cx: &mut TestAppContext, profile_id: i64) {
        let fetch = self.hub.fetch(profile_id);
        cx.update(|cx| {
            self.app
                .update(cx, |app, cx| app.finish_orbit_fetch_for_test(fetch, cx))
        });
        self.settle(cx);
    }

    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..400 {
            render_frames(cx, self.window);
            if cx.update(|cx| self.app.read(cx).panel_routes_idle_for_test()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("panel routes never settled");
    }

    fn owner(&self, cx: &mut TestAppContext) -> conn_state::PanelOwner {
        cx.update(|cx| self.app.read(cx).shown_panel_owner_for_test())
            .expect("a thread panel is shown")
    }

    fn offer(&self, cx: &mut TestAppContext, task_id: i64) {
        let owner = self.owner(cx);
        cx.update(|cx| {
            self.app.update(cx, |app, _| {
                app.offer_task_preview_for_test(owner, task_id, PROJECT, cached_preview());
            })
        });
    }

    fn offered(&self, cx: &mut TestAppContext) -> Option<(i64, Vec<String>)> {
        let owner = self.owner(cx);
        cx.update(|cx| self.app.read(cx).task_preview_offer_for_test(&owner))
    }

    /// Starts a switch without waiting for it.
    fn start_switch(&self, cx: &mut TestAppContext, task_id: i64, panel: &str) {
        let panel = panel.to_owned();
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                app.switch_hosted_panel_preview(task_id, panel, cx);
            })
        });
    }

    fn switch(&self, cx: &mut TestAppContext, task_id: i64, panel: &str) -> Result<String, String> {
        self.start_switch(cx, task_id, panel);
        self.settle(cx);
        self.last(cx).expect("the switch settled")
    }

    fn last(&self, cx: &mut TestAppContext) -> Option<Result<String, String>> {
        cx.update(|cx| self.app.read(cx).last_panel_switch_for_test())
    }

    fn claim(&self, cx: &mut TestAppContext, task_id: i64, panel: &str) {
        self.hub.set_task(task_id, vec![live(task_id)]);
        self.offer(cx, task_id);
        assert_eq!(
            self.switch(cx, task_id, panel),
            Ok(CACHED_PREVIEW.to_owned())
        );
    }

    fn invalidate(&self, cx: &mut TestAppContext, invalidation: TasksInvalidation) {
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                app.panel_routes_task_invalidated(&invalidation, cx);
            })
        });
        self.settle(cx);
    }

    fn tracked(&self, cx: &mut TestAppContext) -> Vec<(String, i64)> {
        cx.update(|cx| self.app.read(cx).tracked_panel_routes_for_test())
    }

    fn restores(&self, cx: &mut TestAppContext) -> Vec<(String, i64, &'static str)> {
        cx.update(|cx| self.app.read(cx).panel_restores_for_test())
    }

    /// The route the app's own panel catalogue shows for `panel`.
    fn local_route(&self, cx: &mut TestAppContext, panel: &str) -> Option<String> {
        cx.update(|cx| {
            self.app
                .read(cx)
                .orbit_profile_panels_for_test()
                .into_iter()
                .find(|descriptor| descriptor.id == panel)
                .map(|descriptor| descriptor.effective_url().to_owned())
        })
    }
}

/// A thread that opened a task's preview in a Browser tab is offered the one enabled hosted
/// panel of the task's Project, by name. Choosing it probes the preview, reads the task again
/// and claims the route in one write; nothing switches before the choice.
#[gpui_kit::test]
fn panel_route_one_matching_panel_is_offered_and_switches_only_when_chosen(
    cx: &mut TestAppContext,
) {
    let items = json!([
        { "id": "legacy", "driver": "hologram" },
        hosted("web", "Web", PROJECT),
        hosted("elsewhere", "Elsewhere", 8),
        { "id": "off", "driver": "orbit", "url": "https://off.example.com/",
          "orbitProjectId": PROJECT, "enabled": false },
    ]);
    let network = Network::new(
        200,
        r#"<script type="module" src="/__orbit/vite/@vite/client"></script>"#,
        Ok(()),
    );
    let f = Fixture::new(cx, items, &network);
    assert_eq!(f.offered(cx), None, "no task preview, no offer");

    // The 8D-2 Browser open stays the default and is what makes the offer.
    f.hub.set_task(PREVIEW_TASK, vec![live(PREVIEW_TASK)]);
    let (tab, _) = open_thread_browser(cx, f.window, &f.app, THREAD);
    cx.update(|cx| {
        f.app.update(cx, |app, cx| {
            app.open_task_preview_from(Some(tab), PREVIEW_TASK, Some(cached_preview()), cx);
        })
    });
    assert_eq!(
        settle_preview(cx, f.window, &f.app),
        Ok(CACHED_PREVIEW.to_owned())
    );
    assert_eq!(f.offered(cx), Some((PREVIEW_TASK, vec!["web".to_owned()])));
    render_frames(cx, f.window);
    assert_eq!(f.hub.patches(), 0, "an offer switches nothing");
    assert!(f.hub.row("web").get("previewUrl").is_none());

    let reads = f.hub.state().task_reads.len();
    assert_eq!(
        f.switch(cx, PREVIEW_TASK, "web"),
        Ok(CACHED_PREVIEW.to_owned())
    );
    assert_eq!(
        f.hub.state().task_reads.len(),
        reads + 2,
        "a fresh read before and after the probe"
    );
    assert_eq!(
        network.upgrades(),
        ["wss://task-629.orbit.test/__orbit/vite/"],
        "a Vite page's HMR WebSocket was checked"
    );
    let row = f.hub.row("web");
    assert_eq!(row["previewUrl"], CACHED_PREVIEW);
    assert_eq!(row["routeGeneration"], 1);
    assert_eq!(
        row["routeOwner"],
        json!({ "taskId": PREVIEW_TASK, "routeGeneration": 1, "expectedRoute": CACHED_PREVIEW,
                "expectedOrigin": CACHED_PREVIEW })
    );
    assert_eq!(row["extra"], json!({ "keep": true }));
    assert_eq!(
        f.hub.row("legacy"),
        json!({ "id": "legacy", "driver": "hologram" })
    );
    assert_eq!(f.hub.patches(), 1);
    assert_eq!(f.tracked(cx), [("web".to_owned(), PREVIEW_TASK)]);
    assert_eq!(f.local_route(cx, "web").as_deref(), Some(CACHED_PREVIEW));

    // Another Project's panel, a disabled one and an unknown one are never switched.
    for panel in ["elsewhere", "off", "legacy", "missing"] {
        let outcome = f.switch(cx, PREVIEW_TASK, panel);
        assert!(
            outcome
                .as_ref()
                .is_err_and(|error| error.contains("not an enabled web panel")),
            "{panel}: {outcome:?}"
        );
    }
    assert_eq!(f.hub.patches(), 1);
}

/// Several matching panels are each listed by name behind an explicit picker; none is picked
/// for the user, and only the chosen one switches.
#[gpui_kit::test]
fn panel_route_several_matching_panels_are_listed_never_picked(cx: &mut TestAppContext) {
    let items = json!([
        hosted("web", "Web", PROJECT),
        hosted("admin", "Admin", PROJECT)
    ]);
    let f = Fixture::new(cx, items, &Network::healthy());
    f.offer(cx, PREVIEW_TASK);
    assert_eq!(
        f.offered(cx),
        Some((PREVIEW_TASK, vec!["web".to_owned(), "admin".to_owned()]))
    );
    assert!(!cx.update(|cx| f.app.read(cx).panel_route_picker_open()));
    cx.update(|cx| {
        f.app
            .update(cx, |app, cx| app.toggle_panel_route_picker(cx))
    });
    render_frames(cx, f.window);
    assert!(cx.update(|cx| f.app.read(cx).panel_route_picker_open()));
    assert_eq!(f.hub.patches(), 0);

    f.claim(cx, PREVIEW_TASK, "admin");
    assert_eq!(f.hub.row("admin")["previewUrl"], CACHED_PREVIEW);
    assert!(f.hub.row("web").get("previewUrl").is_none());

    // Another task's preview replaces the offer: it never carries over.
    f.offer(cx, OTHER_TASK);
    assert_eq!(f.offered(cx).map(|(task, _)| task), Some(OTHER_TASK));
    assert_eq!(f.last(cx), None);
}

/// A preview whose page fails, or whose Vite live reload does not upgrade, switches nothing and
/// says why; a page that does not load Vite is checked over HTTP alone.
#[gpui_kit::test]
fn task_preview_probe_gates_the_switch(cx: &mut TestAppContext) {
    let items = json!([hosted("web", "Web", PROJECT)]);
    for (network, expected) in [
        (
            Network::new(
                200,
                r#"<script src="/@vite/client"></script>"#,
                Err("refused"),
            ),
            Err("live reload"),
        ),
        (Network::new(502, "bad gateway", Ok(())), Err("HTTP 502")),
        (
            Network::new(200, "<html>Laravel</html>", Err("never opened")),
            Ok(CACHED_PREVIEW),
        ),
    ] {
        let f = Fixture::new(cx, items.clone(), &network);
        f.hub.set_task(PREVIEW_TASK, vec![live(PREVIEW_TASK)]);
        f.offer(cx, PREVIEW_TASK);
        let outcome = f.switch(cx, PREVIEW_TASK, "web");
        match expected {
            Ok(url) => {
                assert_eq!(outcome, Ok(url.to_owned()));
                assert!(network.upgrades().is_empty(), "HTTP only for a plain page");
                assert_eq!(f.hub.patches(), 1);
            }
            Err(reason) => {
                assert!(
                    outcome.as_ref().is_err_and(|error| error.contains(reason)),
                    "{outcome:?} names {reason:?}"
                );
                assert_eq!(f.hub.patches(), 0, "a failed probe writes nothing");
                assert!(f.hub.row("web").get("previewUrl").is_none());
                assert!(f.tracked(cx).is_empty());
                let chat = cx.update(|cx| f.app.read(cx).chat_for_test().read(cx).error_for_test());
                assert!(
                    chat.is_some_and(|error| error.contains(reason)),
                    "shown in the chat"
                );
            }
        }
    }
}

/// The task, its preview, the panel and the bound profile are checked again after the probe:
/// a change while it ran switches nothing.
#[gpui_kit::test]
fn task_preview_revalidates_after_the_probe(cx: &mut TestAppContext) {
    let items = json!([hosted("web", "Web", PROJECT)]);
    let network = Network::healthy();
    let f = Fixture::new(cx, items, &network);
    f.offer(cx, PREVIEW_TASK);

    // The preview moved between the two reads.
    f.hub.set_task(
        PREVIEW_TASK,
        vec![
            live(PREVIEW_TASK),
            task(
                PREVIEW_TASK,
                Some("https://task-631.orbit.test"),
                Some("working"),
            ),
        ],
    );
    let outcome = f.switch(cx, PREVIEW_TASK, "web");
    assert!(outcome.is_err_and(|error| error.contains("changed")));

    // The task was finished between the two reads.
    f.hub.set_task(
        PREVIEW_TASK,
        vec![
            live(PREVIEW_TASK),
            task(PREVIEW_TASK, Some(CACHED_PREVIEW), Some("finishing")),
        ],
    );
    let outcome = f.switch(cx, PREVIEW_TASK, "web");
    assert!(outcome.is_err_and(|error| error.contains("finishing")));

    // The panel was disabled while the probe ran.
    f.hub.set_task(PREVIEW_TASK, vec![live(PREVIEW_TASK)]);
    let release = network.hold();
    f.start_switch(cx, PREVIEW_TASK, "web");
    f.until_probe_holds(cx, &network);
    f.hub
        .edit(|section| section["items"][0]["enabled"] = json!(false));
    f.read_profile_without_settling(cx, PROFILE);
    let _ = release.send(());
    f.settle(cx);
    let outcome = f.last(cx).expect("settled");
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("panel changed")),
        "{outcome:?}"
    );
    assert_eq!(f.hub.patches(), 0);
    assert!(f.tracked(cx).is_empty());
}

impl Fixture {
    /// Waits until the switch's probe is parked on `network`'s held page read, so the first
    /// fresh read and its panel check have passed and a change now lands during the probe.
    fn until_probe_holds(&self, cx: &mut TestAppContext, network: &Network) {
        for _ in 0..400 {
            render_frames(cx, self.window);
            if network.held_read_started() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the switch never reached its probe");
    }

    fn read_profile_without_settling(&self, cx: &mut TestAppContext, profile_id: i64) {
        let fetch = self.hub.fetch(profile_id);
        cx.update(|cx| {
            self.app
                .update(cx, |app, cx| app.finish_orbit_fetch_for_test(fetch, cx))
        });
    }
}

/// Binding another profile while the probe runs refuses the switch.
#[gpui_kit::test]
fn orbit_sync_profile_rebinding_during_a_switch_refuses_it(cx: &mut TestAppContext) {
    let items = json!([hosted("web", "Web", PROJECT)]);
    let network = Network::healthy();
    let f = Fixture::new(cx, items, &network);
    f.hub.set_task(PREVIEW_TASK, vec![live(PREVIEW_TASK)]);
    f.offer(cx, PREVIEW_TASK);
    let release = network.hold();
    f.start_switch(cx, PREVIEW_TASK, "web");
    f.until_probe_holds(cx, &network);
    f.read_profile_without_settling(cx, PROFILE + 1);
    let _ = release.send(());
    f.settle(cx);
    let outcome = f.last(cx).expect("settled");
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("profile changed")),
        "{outcome:?}"
    );
    assert_eq!(f.hub.patches(), 0);
}

/// A competing claim that lands first wins: the reread sees the newer generation and refuses.
/// Endless conflicts give up with the route unchanged, and an unrelated concurrent edit is kept.
#[gpui_kit::test]
fn panel_route_claims_compete_retry_and_keep_unrelated_edits(cx: &mut TestAppContext) {
    let items = json!([hosted("web", "Web", PROJECT), hosted("docs", "Docs", 9)]);
    let f = Fixture::new(cx, items, &Network::healthy());
    f.hub.set_task(PREVIEW_TASK, vec![live(PREVIEW_TASK)]);
    f.offer(cx, PREVIEW_TASK);

    f.hub.race(|section| {
        section["items"][0]["previewUrl"] = json!("https://task-630.orbit.test");
        section["items"][0]["routeGeneration"] = json!(1);
        section["items"][0]["routeOwner"] = json!({ "taskId": OTHER_TASK, "routeGeneration": 1,
            "expectedRoute": "https://task-630.orbit.test",
            "expectedOrigin": "https://task-630.orbit.test" });
    });
    let outcome = f.switch(cx, PREVIEW_TASK, "web");
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("changed meanwhile")),
        "{outcome:?}"
    );
    assert_eq!(f.hub.row("web")["routeOwner"]["taskId"], OTHER_TASK);
    assert!(f.tracked(cx).is_empty());

    // Back to a free row, then a writer that always wins the race.
    f.hub
        .edit(|section| section["items"][0] = hosted("web", "Web", PROJECT));
    f.read_profile(cx, PROFILE);
    f.hub.state().always_conflict = true;
    let outcome = f.switch(cx, PREVIEW_TASK, "web");
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("kept changing")),
        "{outcome:?}"
    );
    assert!(f.hub.row("web").get("previewUrl").is_none());
    assert!(f.tracked(cx).is_empty());
    f.hub.state().always_conflict = false;

    // Another device renames an unrelated panel just before the claim lands.
    f.hub
        .race(|section| section["items"][1]["name"] = json!("Handbook"));
    f.claim(cx, PREVIEW_TASK, "web");
    assert_eq!(f.hub.row("docs")["name"], "Handbook");
    assert_eq!(f.hub.row("web")["previewUrl"], CACHED_PREVIEW);
}

/// Finish (`finishing`) and Cancel (`ended`) each restore the route the claim replaced, as soon
/// as a fresh read shows them, while the preview is still listed.
#[gpui_kit::test]
fn panel_route_finish_and_cancel_restore_the_previous_route(cx: &mut TestAppContext) {
    let mut web = hosted("web", "Web", PROJECT);
    web["previewUrl"] = json!("https://staging.example.com/");
    let f = Fixture::new(cx, json!([web]), &Network::healthy());

    for (task_id, phase) in [(PREVIEW_TASK, "finishing"), (OTHER_TASK, "ended")] {
        f.claim(cx, task_id, "web");
        assert_eq!(
            f.hub.row("web")["routeOwner"]["previousRoute"],
            "https://staging.example.com/"
        );
        f.hub.set_task(
            task_id,
            vec![task(task_id, Some(CACHED_PREVIEW), Some(phase))],
        );
        f.invalidate(cx, TasksInvalidation::Task(task_id));
        let row = f.hub.row("web");
        assert_eq!(row["previewUrl"], "https://staging.example.com/", "{phase}");
        assert!(row.get("routeOwner").is_none());
        assert!(f.tracked(cx).is_empty());
        assert_eq!(
            f.local_route(cx, "web").as_deref(),
            Some("https://staging.example.com/")
        );
        assert_eq!(f.offered(cx), None, "a finished task is no longer offered");
    }
    assert_eq!(
        f.restores(cx),
        [
            ("web".to_owned(), PREVIEW_TASK, "restored"),
            ("web".to_owned(), OTHER_TASK, "restored")
        ]
    );
}

/// A task read that fails, is refused, or shows a live or unknown phase restores nothing and
/// keeps the claim.
#[gpui_kit::test]
fn panel_route_unknown_state_never_restores(cx: &mut TestAppContext) {
    let f = Fixture::new(
        cx,
        json!([hosted("web", "Web", PROJECT)]),
        &Network::healthy(),
    );
    f.claim(cx, PREVIEW_TASK, "web");
    let patches = f.hub.patches();
    for reply in [
        (
            503,
            json!({ "error": { "code": "unavailable", "message": "down" } }),
        ),
        (
            403,
            json!({ "error": { "code": "node_access.required", "message": "no" } }),
        ),
        task(PREVIEW_TASK, None, Some("paused")),
        task(PREVIEW_TASK, None, None),
        task(PREVIEW_TASK, None, Some("working")),
        task(PREVIEW_TASK + 1, None, Some("ended")),
    ] {
        f.hub.set_task(PREVIEW_TASK, vec![reply]);
        f.invalidate(cx, TasksInvalidation::List);
        assert_eq!(f.hub.patches(), patches);
        assert_eq!(f.hub.row("web")["previewUrl"], CACHED_PREVIEW);
        assert_eq!(f.tracked(cx), [("web".to_owned(), PREVIEW_TASK)]);
    }
    assert!(f.restores(cx).is_empty());
}

/// A manual route edit supersedes the claim, and so does a writer that only changes the URL:
/// the restore finds the claim gone and writes nothing.
#[gpui_kit::test]
fn panel_route_manual_and_legacy_edits_supersede_the_claim(cx: &mut TestAppContext) {
    let f = Fixture::new(
        cx,
        json!([hosted("web", "Web", PROJECT)]),
        &Network::healthy(),
    );
    let client = OrbitProfileClient::new(f.hub.clone());

    f.claim(cx, PREVIEW_TASK, "web");
    let manual = crate::live::RT
        .block_on(client.set_panel_preview_url(
            PROFILE,
            "web",
            Some("https://mine.example.com/".into()),
        ))
        .expect("manual edit")
        .expect("row");
    assert!(manual.panels_json.is_some());
    assert!(f.hub.row("web").get("routeOwner").is_none());
    f.hub.set_task(
        PREVIEW_TASK,
        vec![task(PREVIEW_TASK, Some(CACHED_PREVIEW), Some("ended"))],
    );
    let patches = f.hub.patches();
    f.invalidate(cx, TasksInvalidation::Task(PREVIEW_TASK));
    assert_eq!(f.hub.patches(), patches);
    assert_eq!(f.hub.row("web")["previewUrl"], "https://mine.example.com/");
    assert!(f.tracked(cx).is_empty());

    // A writer that does not know `routeOwner` moves the URL and leaves the owner behind.
    f.hub
        .edit(|section| section["items"][0] = hosted("web", "Web", PROJECT));
    f.read_profile(cx, PROFILE);
    f.claim(cx, OTHER_TASK, "web");
    f.hub
        .edit(|section| section["items"][0]["previewUrl"] = json!("https://legacy.example.com/"));
    f.hub.set_task(
        OTHER_TASK,
        vec![task(OTHER_TASK, Some(CACHED_PREVIEW), Some("finishing"))],
    );
    let patches = f.hub.patches();
    f.invalidate(cx, TasksInvalidation::Task(OTHER_TASK));
    assert_eq!(f.hub.patches(), patches);
    assert_eq!(
        f.hub.row("web")["previewUrl"],
        "https://legacy.example.com/"
    );
    assert_eq!(
        f.restores(cx),
        [
            ("web".to_owned(), PREVIEW_TASK, "not-owner"),
            ("web".to_owned(), OTHER_TASK, "not-owner")
        ]
    );
}

/// A disabled or deleted row drops the claim without writing; a restore that runs out of
/// conflict retries keeps it and succeeds on a later reconcile.
#[gpui_kit::test]
fn panel_route_missing_rows_drop_and_exhausted_restores_retry(cx: &mut TestAppContext) {
    let items = json!([
        hosted("web", "Web", PROJECT),
        hosted("admin", "Admin", PROJECT)
    ]);
    let f = Fixture::new(cx, items, &Network::healthy());
    f.claim(cx, PREVIEW_TASK, "web");
    f.claim(cx, PREVIEW_TASK, "admin");
    f.hub.edit(|section| {
        section["items"][0]["enabled"] = json!(false);
        section["items"].as_array_mut().expect("items").remove(1);
    });
    f.hub.set_task(
        PREVIEW_TASK,
        vec![task(PREVIEW_TASK, Some(CACHED_PREVIEW), Some("ended"))],
    );
    let patches = f.hub.patches();
    f.invalidate(cx, TasksInvalidation::Task(PREVIEW_TASK));
    assert_eq!(f.hub.patches(), patches, "nothing written for gone rows");
    assert!(f.tracked(cx).is_empty());
    let mut restores = f.restores(cx);
    restores.sort();
    assert_eq!(
        restores,
        [
            ("admin".to_owned(), PREVIEW_TASK, "dropped"),
            ("web".to_owned(), PREVIEW_TASK, "dropped")
        ]
    );

    f.hub
        .edit(|section| section["items"][0]["enabled"] = json!(true));
    f.read_profile(cx, PROFILE);
    f.claim(cx, OTHER_TASK, "web");
    f.hub.set_task(
        OTHER_TASK,
        vec![task(OTHER_TASK, Some(CACHED_PREVIEW), Some("ended"))],
    );
    f.hub.state().always_conflict = true;
    f.invalidate(cx, TasksInvalidation::Task(OTHER_TASK));
    assert_eq!(
        f.tracked(cx),
        [("web".to_owned(), OTHER_TASK)],
        "kept to retry"
    );
    assert_eq!(f.hub.row("web")["previewUrl"], CACHED_PREVIEW);
    f.hub.state().always_conflict = false;
    f.invalidate(cx, TasksInvalidation::List);
    assert!(f.hub.row("web").get("previewUrl").is_none());
    assert!(f.tracked(cx).is_empty());
    assert_eq!(
        f.restores(cx).last(),
        Some(&("web".to_owned(), OTHER_TASK, "restored"))
    );
}

/// A claim persisted on the profile before this app started (or by another device) is
/// reconciled on start and on each reconnect's profile read: restored once its task ended,
/// kept while it runs, and a malformed owner is no owner at all.
#[gpui_kit::test]
fn orbit_sync_start_and_reconnect_reconcile_persisted_route_owners(cx: &mut TestAppContext) {
    let owned = |id: &str, task: i64| {
        let mut row = hosted(id, id, PROJECT);
        row["previewUrl"] = json!(CACHED_PREVIEW);
        row["routeGeneration"] = json!(4);
        row["routeOwner"] = json!({ "taskId": task, "routeGeneration": 4,
            "previousRoute": "https://before.example.com/",
            "expectedRoute": CACHED_PREVIEW, "expectedOrigin": CACHED_PREVIEW });
        row
    };
    let mut malformed = owned("broken", PREVIEW_TASK);
    malformed["routeOwner"]["expectedOrigin"] = json!(7);
    let items = json!([
        owned("web", PREVIEW_TASK),
        owned("admin", OTHER_TASK),
        malformed
    ]);
    let hub = RouteHub::new(items);
    hub.set_task(PREVIEW_TASK, vec![task(PREVIEW_TASK, None, Some("ended"))]);
    hub.set_task(OTHER_TASK, vec![live(OTHER_TASK)]);

    // The start: the app's first profile read.
    let (window, app) = mount_preview_app(cx, &HubTasks::new(Vec::new()));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_task_preview_client_for_test(OrbitTasksClient::new(hub.clone()));
            app.set_panel_route_client_for_test(OrbitProfileClient::new(hub.clone()));
            app.select_thread(THREAD, cx);
        })
    });
    let f = Fixture { window, app, hub };
    f.read_profile(cx, PROFILE);
    assert_eq!(
        f.hub.row("web")["previewUrl"],
        "https://before.example.com/"
    );
    assert!(f.hub.row("web").get("routeOwner").is_none());
    assert_eq!(
        f.hub.row("admin")["previewUrl"],
        CACHED_PREVIEW,
        "a live task keeps its route"
    );
    assert_eq!(
        f.hub.row("broken")["previewUrl"],
        CACHED_PREVIEW,
        "no owner, no restore"
    );
    assert_eq!(f.tracked(cx), [("admin".to_owned(), OTHER_TASK)]);

    // Cancelled while offline; the reconnect's profile read restores it.
    f.hub
        .set_task(OTHER_TASK, vec![task(OTHER_TASK, None, Some("ended"))]);
    f.read_profile(cx, PROFILE);
    assert_eq!(
        f.hub.row("admin")["previewUrl"],
        "https://before.example.com/"
    );
    assert!(f.tracked(cx).is_empty());
    assert_eq!(f.hub.row("broken")["previewUrl"], CACHED_PREVIEW);
    let reads = f.hub.state().task_reads.clone();
    assert!(
        reads
            .iter()
            .all(|id| *id == PREVIEW_TASK || *id == OTHER_TASK)
    );
}
