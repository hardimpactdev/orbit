//! Only the Hub supplies screen rows, even when connected Conn Servers offer usable screens.

use std::sync::Arc;
use std::time::{Duration, Instant};

use conn_client::{ConnectionStatus, ServerConfig};
use conn_desktop::orbit::{
    HubError, HubRequest, HubResponse, HubTransport, OrbitFleet, OrbitFleetClient, hub::BoxFuture,
};
use conn_state::RightPanelTab;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, MouseButton, TestAppContext};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{
    kitchen_sink_shell, mount_app, node_target, server_config_of, silent_config, unlinked_instance,
};
use crate::live::RT;
use crate::ui_tests::{click_row, labelled, linked_mini_shell, panel_request, render_frames};

#[path = "../../../../conn-panel-device/src/tests/mac_screen.rs"]
mod mac_screen;

struct Server {
    config: ServerConfig,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    fn new(env: &'static str) -> Self {
        let listener = RT.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let http_base_url =
            url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let task = RT.spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0; 4096];
                let Ok(n) = tcp.peek(&mut buf).await else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if head.starts_with("get /ws") {
                    held.push(tokio_tungstenite::accept_async(tcp).await.unwrap());
                    continue;
                }
                let _ = tcp.read(&mut buf).await;
                let body = if head.starts_with("get /.well-known/conn/environment ") {
                    json!({"environmentId":env})
                } else {
                    json!({})
                }
                .to_string();
                let _ = tcp.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).as_bytes()).await;
            }
        });
        Self {
            config: ServerConfig {
                http_base_url,
                ..silent_config()
            },
            task,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Hub;

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let data = match request.path.as_str() {
            "/nodes" => json!([
                {"name":"studio","platform":"macos","host":"studio","online":true,
                    "settings":{"remote_control":true},"remote_control":"ready"},
                {"name":"nick","platform":"macos","host":"nick.test","online":true,
                    "settings":{"remote_control":true},"remote_control":"ready"},
                {"name":"mini","platform":"macos","host":"mini.local","online":true,
                    "settings":{"remote_control":true},"remote_control":"ready"},
                {"name":"opted-out","platform":"macos","host":"off.local","online":true,
                    "settings":{"remote_control":false},"remote_control":"ready"}
            ]),
            "/projects" => json!([]),
            "/instances" => json!([{"id":42,"name":"task-42","node":"studio","status":"active",
                "power":"awake","remote_control":"ready",
                "conn":{"environment_id":"factory","url":"http://127.0.0.1:9"}}]),
            "/instances/42/remote-control/token" | "/nodes/mini/remote-control/token" => {
                return Box::pin(async {
                    Ok(HubResponse {
                        status: 403,
                        body: String::new(),
                    })
                });
            }
            _ => panic!("unexpected Hub request"),
        };
        Box::pin(async move {
            Ok(HubResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        })
    }
}

fn wait_until(cx: &mut TestAppContext, mut ready: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.run_until_parked();
        if ready(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for Devices");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Lets everything on its way arrive and be answered, while the clock stands still. Every test shares the runtime's few
/// threads, so each round waits until they came around, however busy they are, instead of for a time.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..20 {
        cx.run_until_parked();
        RT.block_on(RT.spawn(async {})).unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

fn mini_rows(cx: &mut TestAppContext, window: AnyWindowHandle) -> usize {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .into_iter()
            .filter(|row| {
                row.label()
                    .is_some_and(|label| label.starts_with("Open mini screen"))
            })
            .count()
    })
    .expect("Devices frame")
}

#[gpui_kit::test]
fn hub_host_excludes_local_mac_once_known_but_keeps_its_vm(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let hub = OrbitFleetClient::new(Arc::new(Hub));
    let (_events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.follow_fleet_for_test(hub.clone(), rx, cx);
        })
    });

    for (local, show_studio, show_nick) in [
        (None, true, true),
        (Some("STUDIO"), false, true),
        (Some("nick"), true, false),
    ] {
        let fleet = RT.block_on(hub.list_fleet(local)).unwrap();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_fleet_for_test(fleet);
                app.select_right_panel_tab(RightPanelTab::Device, cx);
            })
        });
        cx.run_until_parked();
        assert_eq!(labelled(cx, window, "Open studio screen"), show_studio);
        assert_eq!(labelled(cx, window, "Open nick screen"), show_nick);
        assert!(labelled(cx, window, "Open mini screen"));
        assert!(labelled(cx, window, "Open task-42 screen"));
    }
}

#[gpui_kit::test]
fn hub_host_device_row_needs_no_connection_or_vm_and_coexists_with_both(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let hub = OrbitFleetClient::new(Arc::new(Hub));
    let registry = RT.block_on(hub.list_nodes(None)).unwrap();
    assert!(registry.nodes.is_empty() && registry.inventory.is_empty());
    let (_events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.follow_fleet_for_test(hub.clone(), rx, cx);
            app.set_fleet_for_test(registry);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    wait_until(cx, |cx| labelled(cx, window, "Open mini screen"));
    assert!(!labelled(cx, window, "Open opted-out screen"));
    assert_eq!(mini_rows(cx, window), 1);
    assert!(!labelled(cx, window, "Open task-42 screen"));

    let mini = Server::new("mini-config");
    let mut fleet = RT.block_on(hub.list_fleet(None)).unwrap();
    fleet.nodes.push(node_target("mini"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_fleet_for_test(fleet);
            app.connect_linked_for_test("mini", mini.config.clone(), cx);
            app.set_linked_config_for_test("mini", server_config_of("mini-config"));
        })
    });
    wait_until(cx, |cx| {
        cx.read(|cx| app.read(cx).linked_connected_for_test("mini"))
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Device, cx)
        })
    });
    wait_until(cx, |cx| labelled(cx, window, "Open task-42 screen"));
    assert_eq!(mini_rows(cx, window), 1);
    assert!(labelled(cx, window, "Open mini screen"));
    assert!(!labelled(cx, window, "Open opted-out screen"));
    click_row(cx, window, "Open mini screen", MouseButton::Left);
    wait_until(cx, |cx| labelled(cx, window, "access removed"));
}

#[gpui_kit::test]
fn device_ignores_connected_servers_until_hub_supplies_screens(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let mini = Server::new("mini-config");
    let factory = Server::new("factory");
    let mut node = node_target("mini");
    node.label = "custom label".into();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(OrbitFleet::from_targets(
                vec![node.clone(), unlinked_instance("factory")],
                None,
            ));
            for (id, server, configured) in [
                ("mini", &mini, "mini-config"),
                ("factory", &factory, "factory"),
            ] {
                app.connect_linked_for_test(id, server.config.clone(), cx);
                app.set_linked_config_for_test(id, server_config_of(configured));
            }
        })
    });
    wait_until(cx, |cx| {
        cx.read(|cx| {
            let app = app.read(cx);
            app.linked_connected_for_test("mini") && app.linked_connected_for_test("factory")
        })
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Device, cx)
        })
    });
    cx.run_until_parked();
    assert_eq!(mini_rows(cx, window), 0);

    let hub = OrbitFleetClient::new(Arc::new(Hub));
    let mut fleet = RT.block_on(hub.list_fleet(None)).unwrap();
    fleet.nodes.push(node);
    let (_events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_fleet_for_test(fleet.clone());
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    // The test app has inventory but no Hub client until we install it below.
    assert_eq!(mini_rows(cx, window), 0);
    assert!(!labelled(cx, window, "Open task-42 screen"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.follow_fleet_for_test(hub, rx, cx);
            app.set_fleet_for_test(fleet);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    wait_until(cx, |cx| labelled(cx, window, "Open task-42 screen"));
    assert_eq!(mini_rows(cx, window), 1);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_status_for_test(
                "mini",
                ConnectionStatus::Reconnecting { attempt: 1 },
                cx,
            );
        })
    });
    cx.run_until_parked();
    assert_eq!(
        mini_rows(cx, window),
        1,
        "Hub row survives a Conn reconnect"
    );
    assert!(labelled(cx, window, "Open task-42 screen"));
    click_row(cx, window, "Open task-42 screen", MouseButton::Left);
    wait_until(cx, |cx| labelled(cx, window, "access removed"));
}

#[gpui_kit::test]
fn device_never_probes_the_primary_server_even_when_it_is_a_node(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let server = Server::new("configured");
    let url = server.config.http_base_url.clone();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_primary_for_test(url.clone(), "primary", cx);
            app.set_server_config_for_test(server_config_of("configured"), cx);
        })
    });
    wait_until(cx, |cx| cx.read(|cx| app.read(cx).connected_for_test()));
    let mut instance = unlinked_instance("factory");
    instance.url = url.to_string();
    let mut node = node_target("mini");
    node.url = url.to_string();
    for targets in [vec![], vec![instance], vec![node]] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_fleet_for_test(OrbitFleet::from_targets(targets, None));
                app.select_right_panel_tab(RightPanelTab::Device, cx);
            })
        });
        cx.run_until_parked();
        assert_eq!(mini_rows(cx, window), 0);
    }
}

/// A Hub with one Mac that comes and goes, and Simulators on without an SDK, so its relay lists nothing. Its Instance
/// registry is down throughout, which says nothing about the Mac.
struct OneMac(std::sync::atomic::AtomicBool);

impl HubTransport for OneMac {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let online = self.0.load(std::sync::atomic::Ordering::SeqCst);
        let status = |missing: &str| {
            if online {
                missing.to_owned()
            } else {
                "offline".to_owned()
            }
        };
        let data = match request.path.as_str() {
            "/nodes" => json!([
                {"name": "mini", "platform": "macos", "host": "mini.local", "online": online,
                    "settings": {"remote_control": true, "devices": true}, "remote_control": "ready",
                    "devices": {"ios": status("xcode_missing"), "android": status("android_sdk_missing")}},
                {"name": "studio", "platform": "macos", "host": "studio", "online": true,
                    "settings": {"remote_control": false, "devices": false}}
            ]),
            _ => json!([]),
        };
        let status = if request.path == "/instances" {
            503
        } else {
            200
        };
        Box::pin(async move {
            Ok(HubResponse {
                status,
                body: json!({"data": data}).to_string(),
            })
        })
    }
}

/// The panel needs the node registry only, and every `node.updated` moves it: a Mac that goes away takes its rows along,
/// and they return with it.
#[gpui_kit::test]
fn devices_native_rows_follow_node_updates_without_a_server_or_vm(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let mac = Arc::new(OneMac(true.into()));
    let hub = OrbitFleetClient::new(mac.clone());
    let (events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.follow_fleet_for_test(hub, rx, cx);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    let screen = "Open mini screen";
    let xcode = "Install Xcode to use iOS simulators";
    wait_until(cx, |cx| labelled(cx, window, screen));
    assert!(labelled(cx, window, xcode));
    assert!(
        labelled(cx, window, "Manage device nodes") && !labelled(cx, window, "studio"),
        "a Mac that is off is only under Manage"
    );
    for online in [false, true] {
        mac.0.store(online, std::sync::atomic::Ordering::SeqCst);
        events
            .send(conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged)
            .unwrap();
        wait_until(cx, |cx| labelled(cx, window, screen) == online);
        assert_eq!(labelled(cx, window, xcode), online);
        assert_eq!(labelled(cx, window, "Last seen recently"), !online);
    }
}

/// How [`Outage`] answers.
#[derive(Clone, Copy, PartialEq)]
enum Answers {
    /// It lists one Mac of this name.
    Lists(&'static str),
    /// It lists one Mac that sets its simulators up, so Devices reads its Tools every 5 seconds.
    SetsUp(&'static str),
    /// It refuses this device its notices at once. The Mac of this name is granted to it, simulators included, and is
    /// listed once [`Outage::opens`].
    Grants(&'static str),
    /// It cannot be reached.
    Nothing,
    /// It refuses this device with this code.
    Refuses(&'static str),
}

/// A Hub that goes away, comes back and refuses, and keeps every path it was asked for. It offers no realtime.
struct Outage {
    answers: std::sync::Mutex<Answers>,
    /// Lets the answers of [`Answers::Grants`] but the refusal go.
    opens: tokio::sync::watch::Sender<bool>,
    /// Whether `/realtime` is answered. Until then it is only asked for.
    decides: tokio::sync::watch::Sender<bool>,
    /// The panels of the profile this device is bound to, if it is.
    panels: std::sync::Mutex<Option<serde_json::Value>>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl Outage {
    fn answer(&self, answers: Answers) {
        *self.answers.lock().unwrap() = answers;
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn asked_for(&self, path: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|asked| *asked == path).count()
    }
}

impl HubTransport for Outage {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let project = request.query.get("project");
        self.asked.lock().unwrap().push(match project {
            Some(project) => format!("{}?project={project}", request.path),
            None => request.path.clone(),
        });
        let answer = |status, body: serde_json::Value| {
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        };
        let answers = *self.answers.lock().unwrap();
        let waits = matches!(answers, Answers::Grants(_)) && request.path != "/realtime";
        let mut opens = self.opens.subscribe();
        let decides = (request.path == "/realtime").then(|| self.decides.subscribe());
        let answer = match answers {
            Answers::Grants(_) if request.path == "/realtime" => answer(
                403,
                json!({"error": {"code": "node_access.required", "message": "refused"}}),
            ),
            Answers::Grants(_) if request.path == "/nodes/mini/devices/token" => {
                assert_eq!(request.query["scope"], "read");
                answer(
                    200,
                    json!({"data": {"token": "synthetic", "url": "http://10.44.0.9:3790",
                        "expires_at": 2_000_000_000}}),
                )
            }
            Answers::Nothing => Err(HubError::Timeout),
            Answers::Refuses(code) => {
                answer(403, json!({"error": {"code": code, "message": "refused"}}))
            }
            listed @ (Answers::Lists(mac) | Answers::SetsUp(mac) | Answers::Grants(mac)) => {
                match request.path.as_str() {
                    "/nodes" => {
                        let mut node = json!({"name": mac, "platform": "macos", "host": mac, "online": true,
                        "settings": {"remote_control": true}, "remote_control": "ready"});
                        if matches!(listed, Answers::SetsUp(_)) {
                            node["settings"]["devices"] = json!(true);
                            node["devices"] = json!({"ios": "starting", "android": "starting"});
                        }
                        if matches!(listed, Answers::Grants(_)) {
                            node["settings"]["devices"] = json!(true);
                            node["devices"] =
                                json!({"ios": "ready", "android": "android_sdk_missing"});
                        }
                        answer(200, json!({"data": [node]}))
                    }
                    "/instances" if project.is_some() => answer(
                        200,
                        json!({"data": [{"id": 1, "name": mac, "project": project, "status": "active",
                        "url": format!("https://{mac}.site.test")}]}),
                    ),
                    "/profiles/1/settings" => {
                        let panels = json!({"schema": 2, "items": *self.panels.lock().unwrap()});
                        answer(
                            200,
                            json!({"data": {"profile_id": 1, "version": 2, "updated_at": "now",
                            "settings": {"workspaces": [], "panels": panels},
                            "sections": {"panels": {"version": 2}}}}),
                        )
                    }
                    "/me" => {
                        let contract: serde_json::Value = serde_json::from_str(include_str!(
                            "../../../../../../../../contracts/conn-me.json"
                        ))
                        .unwrap();
                        let bound = self.panels.lock().unwrap().is_some();
                        answer(
                            200,
                            contract[if bound { "bound" } else { "unbound" }].clone(),
                        )
                    }
                    // It admits this device, and has nothing to follow it with.
                    "/realtime" => answer(
                        200,
                        json!({"data": {"auth_endpoint": "/api/v1/realtime/auth", "url": null}}),
                    ),
                    _ => answer(200, json!({"data": []})),
                }
            }
        };
        Box::pin(async move {
            if waits {
                let _ = opens.wait_for(|open| *open).await;
            }
            if let Some(mut decides) = decides {
                let _ = decides.wait_for(|decides| *decides).await;
            }
            answer
        })
    }
}

/// Conn with Devices open, and Mini in it from a first whole read.
struct Away {
    hub: Arc<Outage>,
    events: tokio::sync::broadcast::Sender<conn_desktop::orbit::OrbitRealtimeEvent>,
    window: AnyWindowHandle,
    app: gpui_kit::Entity<crate::app::ConnMacApp>,
}

impl Away {
    fn open(cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        let (window, app) = mount_app(cx);
        let hub = Arc::new(Outage {
            answers: std::sync::Mutex::new(Answers::Lists("mini")),
            opens: tokio::sync::watch::channel(false).0,
            decides: tokio::sync::watch::channel(true).0,
            panels: std::sync::Mutex::default(),
            asked: std::sync::Mutex::default(),
        });
        let (events, rx) = tokio::sync::broadcast::channel(16);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.select_thread("thread-selected", cx);
                app.follow_fleet_for_test(OrbitFleetClient::new(hub.clone()), rx, cx);
                app.select_right_panel_tab(RightPanelTab::Device, cx);
            })
        });
        let away = Self {
            hub,
            events,
            window,
            app,
        };
        away.reconnects();
        wait_until(cx, |cx| {
            labelled(cx, window, "Open mini screen") && away.reads() == 1
        });
        away.settle(cx);
        away
    }

    /// The follower is on the bus again: after sleep, a bus move or a Hub restart it asks for all.
    fn reconnects(&self) {
        self.events
            .send(conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged)
            .unwrap();
    }

    /// Whole fleet reads so far: only those ask for the Projects.
    fn reads(&self) -> usize {
        self.hub.asked_for("/projects")
    }

    fn settle(&self, cx: &mut TestAppContext) {
        settle(cx);
    }

    /// One read comes on top of `before`, however long it takes, and is answered.
    fn reads_once(&self, cx: &mut TestAppContext, before: usize, when: &str) {
        wait_until(cx, |_| self.reads() > before);
        self.settle(cx);
        assert_eq!(self.reads(), before + 1, "one read {when}");
    }

    /// [`Self::reconnects`], and the fleet is read at once.
    fn reconnects_and_reads(&self, cx: &mut TestAppContext) {
        let before = self.reads();
        self.reconnects();
        self.reads_once(cx, before, "at once");
    }

    /// The next read comes after exactly `pause`.
    fn reads_after(&self, cx: &mut TestAppContext, pause: u64) {
        let before = self.reads();
        let almost = Duration::from_secs(pause) - Duration::from_millis(1);
        cx.executor().advance_clock(almost);
        self.settle(cx);
        assert_eq!(self.reads(), before, "read before {pause} s");
        cx.executor().advance_clock(Duration::from_millis(1));
        self.reads_once(cx, before, &format!("after {pause} s"));
    }

    /// Reads the profile from the Hub too. No follower runs, so only Conn itself asks.
    fn reads_the_profile(&self, cx: &mut TestAppContext) {
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                let tasks = conn_desktop::orbit::OrbitTasksClient::new(self.hub.clone());
                let runtime = crate::orbit_tasks::OrbitTasksRuntime::for_test_client(tasks);
                app.follow_orbit_for_test(self.hub.clone(), runtime, cx);
            })
        });
    }

    /// The Hub refuses this device, and Conn's next read finds out.
    fn is_refused(&self, cx: &mut TestAppContext) {
        use conn_desktop::orbit::TasksErrorReason::AccessRequired;
        self.hub.answer(Answers::Refuses("node_access.required"));
        self.reconnects();
        wait_until(cx, |cx| {
            self.says(cx) == crate::orbit_sync::OrbitSyncStatus::Refused(AccessRequired)
        });
        self.settle(cx);
    }

    /// The user has Conn ask again.
    fn sync_now(&self, cx: &mut TestAppContext) {
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                let trigger = crate::orbit_sync::ProfileTrigger::Settings;
                app.sync_orbit_profile(false, trigger, cx);
            })
        });
        self.settle(cx);
    }

    fn select(&self, cx: &mut TestAppContext, tab: RightPanelTab) {
        cx.update(|cx| {
            self.app
                .update(cx, |app, cx| app.select_right_panel_tab(tab, cx))
        });
        render_frames(cx, self.window);
        self.settle(cx);
    }

    /// Opens Settings over the panel, or closes it.
    fn toggle_settings(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            self.app.update(cx, |app, cx| app.open_settings(window, cx));
        })
        .expect("window");
        render_frames(cx, self.window);
        self.settle(cx);
    }

    /// Nothing is asked for in two minutes, eight times the longest pause.
    fn is_quiet(&self, cx: &mut TestAppContext) {
        let before = self.hub.asked();
        for _ in 0..8 {
            cx.executor().advance_clock(Duration::from_secs(15));
            self.settle(cx);
        }
        let asked = self.hub.asked.lock().unwrap();
        assert_eq!(asked[before..], [""; 0], "the Hub was asked again");
    }

    fn says(&self, cx: &TestAppContext) -> crate::orbit_sync::OrbitSyncStatus {
        cx.read(|cx| self.app.read(cx).orbit_status_for_test().clone())
    }
}

/// The Mac woke, or the Hub restarted: the one notice of it comes before the Hub answers.
#[gpui_kit::test]
fn a_reconnect_reads_the_fleet_until_the_hub_answers_and_then_stops(cx: &mut TestAppContext) {
    let away = Away::open(cx);
    let tasks = conn_desktop::orbit::OrbitTasksClient::new(away.hub.clone());
    let mut task_views = tasks.subscribe();
    let runtime = crate::orbit_tasks::OrbitTasksRuntime::for_test_client(tasks);
    cx.update(|cx| {
        away.app.update(cx, |app, cx| {
            app.follow_orbit_for_test(away.hub.clone(), runtime, cx)
        })
    });

    away.hub.answer(Answers::Nothing);
    away.reconnects_and_reads(cx);
    for pause in [1, 2, 4, 8, 15, 15] {
        away.reads_after(cx, pause);
        assert!(
            labelled(cx, away.window, "Open mini screen"),
            "the last fleet stays"
        );
    }
    assert_eq!(away.hub.asked_for("/me"), 0);
    assert!(task_views.try_recv().is_err());

    away.hub.answer(Answers::Lists("nick"));
    away.reads_after(cx, 15);
    assert!(labelled(cx, away.window, "Open nick screen"));
    assert!(!labelled(cx, away.window, "Open mini screen"));
    // The tasks and the profile were asked for while the Hub was away as well.
    assert_eq!(
        task_views.try_recv(),
        Ok(conn_desktop::orbit::TasksInvalidation::List)
    );
    wait_until(cx, |_| away.hub.asked_for("/me") > 0);
    away.settle(cx);
    assert_eq!(away.hub.asked_for("/me"), 1);
    away.is_quiet(cx);

    // With the Hub there, a notice is one read and nothing else.
    away.reconnects_and_reads(cx);
    assert!(task_views.try_recv().is_err());
    assert_eq!(away.hub.asked_for("/me"), 1);
    away.is_quiet(cx);
}

/// A newer refresh takes over from the one that waits: there is one row of retries, from its start.
#[gpui_kit::test]
fn a_newer_fleet_read_replaces_the_one_that_waits(cx: &mut TestAppContext) {
    let away = Away::open(cx);
    away.hub.answer(Answers::Nothing);
    away.reconnects_and_reads(cx);
    for pause in [1, 2] {
        away.reads_after(cx, pause);
    }
    away.reconnects_and_reads(cx);
    // The former one would have read 4 seconds after its last.
    for pause in [1, 2, 4] {
        away.reads_after(cx, pause);
    }
    away.hub.answer(Answers::Lists("mini"));
    away.reads_after(cx, 8);
    away.is_quiet(cx);
}

/// Closing Conn's window ends the retries.
#[gpui_kit::test]
fn a_closed_app_reads_no_fleet(cx: &mut TestAppContext) {
    let away = Away::open(cx);
    away.hub.answer(Answers::Nothing);
    away.reconnects_and_reads(cx);
    away.reads_after(cx, 1);
    let Away {
        hub, window, app, ..
    } = away;
    let weak = app.downgrade();
    drop(app);
    cx.update_window(window, |_, window, _| window.remove_window())
        .expect("window");
    cx.run_until_parked();
    assert!(weak.upgrade().is_none(), "the app is gone");
    let before = hub.asked();
    for _ in 0..60 {
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(hub.asked(), before);
}

/// The follower's refusal stops the fleet's retries and every notice's read. Sync now asks again, with the follower Conn
/// has.
#[gpui_kit::test]
fn a_refused_device_says_so_and_asks_nothing_until_its_access_is_refreshed(
    cx: &mut TestAppContext,
) {
    use crate::orbit_sync::OrbitSyncStatus;
    use conn_desktop::orbit::{OrbitRealtimeEvent, TasksErrorReason};
    let away = Away::open(cx);
    away.hub.answer(Answers::Nothing);
    away.reconnects_and_reads(cx);
    away.reads_after(cx, 1);

    // The next read waits. The follower hears the refusal first.
    away.hub.answer(Answers::Refuses("node_access.required"));
    cx.update(|cx| {
        away.app.update(cx, |app, cx| {
            let tasks = conn_desktop::orbit::OrbitTasksClient::new(away.hub.clone());
            let runtime = crate::orbit_tasks::OrbitTasksRuntime::following(tasks);
            app.follow_orbit_for_test(away.hub.clone(), runtime, cx);
        })
    });
    let refused = OrbitSyncStatus::Refused(TasksErrorReason::AccessRequired);
    wait_until(cx, |cx| away.says(cx) == refused);
    assert_eq!(away.hub.asked_for("/realtime"), 1);
    let quiet = |cx: &mut TestAppContext| {
        for event in [
            OrbitRealtimeEvent::FleetChanged,
            OrbitRealtimeEvent::ProfileChanged,
        ] {
            away.events.send(event).unwrap();
        }
        away.is_quiet(cx);
        assert_eq!(away.says(cx), refused);
        assert!(
            labelled(cx, away.window, "Open mini screen"),
            "the last fleet stays"
        );
    };
    quiet(cx);

    cx.update_window(away.window, |_, window, cx| {
        away.app.update(cx, |app, cx| {
            let page = crate::settings::SettingsPage::Connections;
            app.open_settings_page(Some(page), window, cx);
        });
    })
    .expect("window");
    render_frames(cx, away.window);
    assert!(labelled(cx, away.window, "Access refused"));
    let sync_now = |cx: &mut TestAppContext| {
        let button = "Sync Orbit profile and fleet now";
        click_row(cx, away.window, button, MouseButton::Left);
    };

    // Still refused: the profile and the follower ask once each.
    let before = away.hub.asked();
    sync_now(cx);
    wait_until(cx, |cx| {
        away.hub.asked_for("/realtime") == 2 && away.says(cx) == refused
    });
    away.settle(cx);
    assert_eq!(away.hub.asked(), before + 2);
    quiet(cx);

    // Refreshed: one follower asks, and the views follow.
    away.hub.answer(Answers::Lists("nick"));
    sync_now(cx);
    wait_until(cx, |cx| {
        matches!(away.says(cx), OrbitSyncStatus::Unbound { .. })
    });
    away.settle(cx);
    assert_eq!(away.hub.asked_for("/realtime"), 3);
    assert!(!labelled(cx, away.window, "Access refused"));
    away.reconnects_and_reads(cx);
}

/// Conn's own reads may meet the refusal before the follower does.
#[gpui_kit::test]
fn a_refused_fleet_or_profile_read_stops_conn_as_well(cx: &mut TestAppContext) {
    use crate::orbit_sync::OrbitSyncStatus;
    use conn_desktop::orbit::{OrbitRealtimeEvent, TasksErrorReason};
    for event in [
        OrbitRealtimeEvent::FleetChanged,
        OrbitRealtimeEvent::ProfileChanged,
    ] {
        let away = Away::open(cx);
        cx.update(|cx| {
            away.app.update(cx, |app, cx| {
                let tasks = conn_desktop::orbit::OrbitTasksClient::new(away.hub.clone());
                let runtime = crate::orbit_tasks::OrbitTasksRuntime::for_test_client(tasks);
                app.follow_orbit_for_test(away.hub.clone(), runtime, cx);
            })
        });
        away.hub.answer(Answers::Refuses("peer.identity_unknown"));
        away.events.send(event).unwrap();
        let refused = OrbitSyncStatus::Refused(TasksErrorReason::NotANode);
        wait_until(cx, |cx| away.says(cx) == refused);
        away.settle(cx);
        away.hub.answer(Answers::Lists("nick"));
        away.reconnects();
        away.is_quiet(cx);
        assert_eq!(away.says(cx), refused);
        assert!(labelled(cx, away.window, "Open mini screen"));
    }
}

/// Devices reads the Hub by itself when it appears and while a Mac sets itself up. A refusal ends both until the user has
/// Conn ask again.
#[gpui_kit::test]
fn a_refused_devices_panel_asks_nothing_when_it_shows_again(cx: &mut TestAppContext) {
    let away = Away::open(cx);
    away.reads_the_profile(cx);
    away.hub.answer(Answers::SetsUp("mini"));
    away.reconnects();
    away.settle(cx);
    let polled = |cx: &mut TestAppContext| {
        let before = away.hub.asked_for("/tools");
        cx.executor().advance_clock(Duration::from_secs(5));
        away.settle(cx);
        away.hub.asked_for("/tools") > before
    };
    assert!(polled(cx) && polled(cx), "the setup is followed");
    let read = away.hub.asked_for("/nodes");
    away.toggle_settings(cx);
    away.toggle_settings(cx);
    assert!(away.hub.asked_for("/nodes") > read, "read as it appears");

    away.is_refused(cx);
    let asked = away.hub.asked();
    assert!(!polled(cx), "the setup poll ends");
    for _ in 0..2 {
        away.toggle_settings(cx);
        away.toggle_settings(cx);
        assert_eq!(away.hub.asked(), asked, "uncovered");
        away.select(cx, RightPanelTab::Files);
        away.select(cx, RightPanelTab::Device);
        assert_eq!(away.hub.asked(), asked, "shown again");
        away.is_quiet(cx);
        assert!(
            labelled(cx, away.window, "Open mini screen"),
            "the last rows stay"
        );
    }

    away.hub.answer(Answers::SetsUp("nick"));
    away.sync_now(cx);
    assert!(labelled(cx, away.window, "Open nick screen"));
    assert!(polled(cx), "the setup is followed again");
    let read = away.hub.asked_for("/nodes");
    away.toggle_settings(cx);
    away.toggle_settings(cx);
    assert!(away.hub.asked_for("/nodes") > read, "read as it appears");
}

/// Refresh in Devices is the user asking the Hub again.
#[gpui_kit::test]
fn refreshing_devices_asks_a_hub_that_refused_again(cx: &mut TestAppContext) {
    let away = Away::open(cx);
    away.reads_the_profile(cx);
    away.is_refused(cx);
    away.hub.answer(Answers::Lists("nick"));
    click_row(cx, away.window, "Refresh devices", MouseButton::Left);
    away.settle(cx);
    assert!(labelled(cx, away.window, "Open nick screen"));
    assert_eq!(away.hub.asked_for("/me"), 1, "access was asked for once");
}

/// The device relay of a Mac with one simulator. While `drops`, it closes each connection instead of listing it.
fn simulator_relay(
    drops: Arc<std::sync::atomic::AtomicBool>,
) -> (url::Url, tokio::task::JoinHandle<()>) {
    use futures::{SinkExt as _, StreamExt as _};
    let listener = RT.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = RT.spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let drops = drops.load(std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                if drops {
                    return;
                }
                while let Some(Ok(message)) = socket.next().await {
                    if message.is_text() {
                        let list = json!({"type": "inventory", "devices": [{"id": "UDID-1",
                            "name": "iPhone 16", "platform": "ios", "running": true}]});
                        let list = tokio_tungstenite::tungstenite::Message::text(list.to_string());
                        let _ = socket.send(list).await;
                    }
                }
            });
        }
    });
    (url::Url::parse(&url).unwrap(), task)
}

/// This device is granted one Mac and not the Hub, so its follower is refused each time, before the Mac is listed.
/// Refresh in Devices lists that Mac's simulators all the same. A relay that drops the list costs one token for each
/// Refresh, shown or hidden: Conn does not try again by itself.
#[gpui_kit::test]
fn refreshing_devices_lists_the_simulators_of_a_granted_mac(cx: &mut TestAppContext) {
    const TOKEN: &str = "/nodes/mini/devices/token";
    let away = Away::open(cx);
    let drops = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (relay, relay_task) = simulator_relay(drops.clone());
    cx.update(|cx| {
        let panel = away.app.read(cx).right_panel_for_test().clone();
        let device = panel.read(cx).device_for_test().expect("Devices").clone();
        device.update(cx, |device, _| device.set_relay_for_test(relay));
    });
    away.hub.answer(Answers::Grants("mini"));
    cx.update(|cx| {
        away.app.update(cx, |app, cx| {
            let tasks = conn_desktop::orbit::OrbitTasksClient::new(away.hub.clone());
            let runtime = crate::orbit_tasks::OrbitTasksRuntime::following(tasks);
            app.follow_orbit_for_test(away.hub.clone(), runtime, cx);
        })
    });
    let refused = crate::orbit_sync::OrbitSyncStatus::Refused(
        conn_desktop::orbit::TasksErrorReason::AccessRequired,
    );
    wait_until(cx, |cx| away.says(cx) == refused);
    let quiet = |cx: &mut TestAppContext| {
        away.reconnects();
        away.toggle_settings(cx);
        away.toggle_settings(cx);
        away.select(cx, RightPanelTab::Files);
        away.select(cx, RightPanelTab::Device);
        away.is_quiet(cx);
    };
    let asked = away.hub.asked();
    quiet(cx);
    assert_eq!((away.hub.asked(), away.hub.asked_for(TOKEN)), (asked, 0));

    click_row(cx, away.window, "Refresh devices", MouseButton::Left);
    wait_until(cx, |cx| {
        away.hub.asked_for("/realtime") == 2 && away.says(cx) == refused
    });
    away.settle(cx);
    away.hub.opens.send_replace(true);
    wait_until(cx, |_| away.hub.asked_for(TOKEN) == 1);
    // Longer than all the waits between attempts, which are short in tests.
    let every_delay = |cx: &mut TestAppContext| {
        for _ in 0..4 {
            away.settle(cx);
        }
    };
    every_delay(cx);
    assert_eq!(away.hub.asked_for(TOKEN), 1, "tried again by itself");
    click_row(cx, away.window, "Refresh devices", MouseButton::Left);
    wait_until(cx, |_| away.hub.asked_for(TOKEN) == 2);
    away.select(cx, RightPanelTab::Files);
    every_delay(cx);
    assert_eq!(away.hub.asked_for(TOKEN), 2, "tried again while hidden");
    away.select(cx, RightPanelTab::Device);
    every_delay(cx);
    assert_eq!(away.hub.asked_for(TOKEN), 2);

    drops.store(false, std::sync::atomic::Ordering::SeqCst);
    click_row(cx, away.window, "Refresh devices", MouseButton::Left);
    wait_until(cx, |cx| labelled(cx, away.window, "Open iPhone 16 on mini"));
    away.settle(cx);
    assert_eq!(away.says(cx), refused);
    assert_eq!(away.hub.asked_for(TOKEN), 3);

    let asked = away.hub.asked();
    quiet(cx);
    assert_eq!(away.hub.asked(), asked, "nobody asked");
    assert!(labelled(cx, away.window, "Open iPhone 16 on mini"));
    relay_task.abort();
}

/// Refresh asks for access again, and the profile and the fleet may come before the Hub decides. Until it has, the refusal
/// stands: the one list of the Refresh is not read again, nor retried, and nothing else is asked.
#[gpui_kit::test]
fn a_refresh_leaves_the_refusal_until_the_hub_decides(cx: &mut TestAppContext) {
    use crate::orbit_sync::OrbitSyncStatus;
    const TOKEN: &str = "/nodes/mini/devices/token";
    let away = Away::open(cx);
    let drops = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (relay, relay_task) = simulator_relay(drops.clone());
    cx.update(|cx| {
        let panel = away.app.read(cx).right_panel_for_test().clone();
        let device = panel.read(cx).device_for_test().expect("Devices").clone();
        device.update(cx, |device, _| device.set_relay_for_test(relay));
    });
    away.hub.answer(Answers::Grants("mini"));
    away.hub.opens.send_replace(true);
    cx.update(|cx| {
        away.app.update(cx, |app, cx| {
            let tasks = conn_desktop::orbit::OrbitTasksClient::new(away.hub.clone());
            // The Hub's decision is held for longer than the follower waits for one on a busy computer.
            let runtime = crate::orbit_tasks::OrbitTasksRuntime::following_patiently(tasks);
            app.follow_orbit_for_test(away.hub.clone(), runtime, cx);
        })
    });
    let refused = OrbitSyncStatus::Refused(conn_desktop::orbit::TasksErrorReason::AccessRequired);
    wait_until(cx, |cx| away.says(cx) == refused);
    let refresh = |cx: &mut TestAppContext| {
        away.hub.decides.send_replace(false);
        let read = away.hub.asked_for("/me");
        click_row(cx, away.window, "Refresh devices", MouseButton::Left);
        wait_until(cx, |cx| {
            away.hub.asked_for("/me") > read
                && matches!(away.says(cx), OrbitSyncStatus::Unbound { .. })
        });
        for _ in 0..3 {
            away.settle(cx);
        }
    };
    let look_around = |cx: &mut TestAppContext| {
        away.reconnects();
        away.toggle_settings(cx);
        away.toggle_settings(cx);
        away.is_quiet(cx);
    };
    for (round, relay_drops) in [false, true].into_iter().enumerate() {
        drops.store(relay_drops, std::sync::atomic::Ordering::SeqCst);
        refresh(cx);
        assert_eq!(away.hub.asked_for(TOKEN), round + 1, "one list each");
        let asked = away.hub.asked();
        look_around(cx);
        assert_eq!(away.hub.asked(), asked, "undecided");
        away.hub.decides.send_replace(true);
        wait_until(cx, |cx| away.says(cx) == refused);
        away.settle(cx);
        assert_eq!(away.hub.asked_for(TOKEN), round + 1, "refused again");
    }

    // The Hub admits it: everything goes on by itself.
    away.hub.answer(Answers::Lists("nick"));
    refresh(cx);
    assert!(labelled(cx, away.window, "Open nick screen"));
    let asked = away.hub.asked();
    look_around(cx);
    assert_eq!(away.hub.asked(), asked, "undecided");
    away.hub.decides.send_replace(true);
    wait_until(cx, |_| away.hub.asked() > asked);
    away.settle(cx);
    away.reconnects_and_reads(cx);
    relay_task.abort();
}

/// The route menu of a hosted panel lists the Instances of its Project, read at each opening. After a refusal it shows
/// the ones it had.
#[gpui_kit::test]
fn a_refused_route_menu_keeps_its_choices_and_asks_nothing(cx: &mut TestAppContext) {
    const LIST: &str = "/instances?project=site";
    let away = Away::open(cx);
    away.reads_the_profile(cx);
    let id = crate::panels::addons::API_CLIENT_ADDON_ID;
    let mut row = crate::panels::addons::hosted_panel_row_for_test(id);
    row["orbitProject"] = json!("site");
    *away.hub.panels.lock().unwrap() = Some(json!([row]));
    away.sync_now(cx);
    away.select(cx, RightPanelTab::Addon(id.to_owned()));
    let menu_is_open = |cx: &mut TestAppContext| {
        cx.update_window(away.window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("right-panel-route-menu").is_some()
        })
        .expect("window")
    };
    let lists = |cx: &mut TestAppContext| {
        cx.update_window(away.window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find("right-panel-route-inst-1").is_some()
        })
        .expect("window")
    };
    let toggle = |cx: &mut TestAppContext, opens: bool| {
        cx.update_window(away.window, |_, window, cx| {
            window.render_frame(cx);
            let button = format!("right-panel-route-btn-{id}");
            window.click(gpui_kit::SharedString::from(button), cx);
        })
        .expect("window");
        away.settle(cx);
        assert_eq!(menu_is_open(cx), opens);
    };
    toggle(cx, true);
    assert_eq!(away.hub.asked_for(LIST), 1);
    assert!(lists(cx));
    toggle(cx, false);

    away.is_refused(cx);
    let asked = away.hub.asked();
    for _ in 0..3 {
        toggle(cx, true);
        assert!(lists(cx), "the choices it had");
        toggle(cx, false);
    }
    assert_eq!(away.hub.asked(), asked);

    away.hub.answer(Answers::Lists("nick"));
    away.sync_now(cx);
    toggle(cx, true);
    assert_eq!(away.hub.asked_for(LIST), 2, "read again");
}

/// The environment of Mini's Conn Server. Neither its name nor its label says which Mac it is on.
const MINI_ENV: &str = "0b0f-environment";

/// A Hub that lists studio, mini and nick, and grants the Screen of `mini` and `nick` unless it `denies`.
struct Screens {
    /// Where the Screens of `mini` and `nick` answer.
    urls: [(&'static str, String); 2],
    /// `mini` as the registry has it: offline, or not at all.
    mini: std::sync::Mutex<Option<bool>>,
    denies: std::sync::atomic::AtomicBool,
    /// The Macs a token was asked for.
    asked: std::sync::Mutex<Vec<String>>,
}

impl HubTransport for Screens {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let answer = |status, body: serde_json::Value| HubResponse {
            status,
            body: body.to_string(),
        };
        let response = if let Some(node) = request
            .path
            .strip_prefix("/nodes/")
            .and_then(|path| path.strip_suffix("/remote-control/token"))
        {
            self.asked.lock().unwrap().push(node.to_owned());
            if self.denies.load(std::sync::atomic::Ordering::SeqCst) {
                answer(403, json!({"message": "synthetic-secret"}))
            } else {
                let (_, url) = self
                    .urls
                    .iter()
                    .find(|(name, _)| *name == node)
                    .expect("a Mac with a Screen");
                answer(
                    200,
                    json!({"data": {"url": url, "token": "synthetic-secret", "expires_at": 2_000_000_000}}),
                )
            }
        } else if request.path == "/nodes" {
            let node = |name: &str| {
                json!({"id": format!("node-{name}"), "name": name, "platform": "macos", "host": name,
                    "online": true, "settings": {"remote_control": true}, "remote_control": "ready"})
            };
            let mut nodes = vec![node("studio"), node("nick")];
            let mut mini = node("mini");
            mini["conn"] = json!({"environment_id": MINI_ENV, "url": "http://127.0.0.1:9",
                "label": "nick"});
            if let Some(online) = *self.mini.lock().unwrap() {
                mini["online"] = json!(online);
                nodes.push(mini);
            }
            answer(200, json!({"data": nodes}))
        } else {
            answer(200, json!({"data": []}))
        };
        Box::pin(async move { Ok(response) })
    }
}

/// Conn on studio with Mini's thread open and the user typing in its composer.
struct Studio {
    screen: mac_screen::MacScreen,
    nick: mac_screen::MacScreen,
    hub: Arc<Screens>,
    window: AnyWindowHandle,
    app: gpui_kit::Entity<crate::app::ConnMacApp>,
}

type Answer = tokio::sync::oneshot::Receiver<conn_contract::source::DesktopPanelResponse>;

impl Studio {
    fn open(cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        let screen = RT.block_on(mac_screen::MacScreen::start("mini"));
        let nick = RT.block_on(mac_screen::MacScreen::start("nick"));
        let hub = Arc::new(Screens {
            urls: [("mini", screen.url.clone()), ("nick", nick.url.clone())],
            mini: std::sync::Mutex::new(Some(true)),
            denies: false.into(),
            asked: std::sync::Mutex::default(),
        });
        let client = OrbitFleetClient::new(hub.clone());
        let fleet = RT.block_on(client.list_fleet(Some("studio"))).unwrap();
        let (window, app) = mount_app(cx);
        let (_events, rx) = tokio::sync::broadcast::channel(4);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.add_linked_shell_for_test(
                    MINI_ENV,
                    "nick",
                    linked_mini_shell("/work/mini", "Mini diagnostics"),
                    cx,
                );
                app.follow_fleet_for_test(client, rx, cx);
                app.set_fleet_for_test(fleet);
                app.select_thread("thread-mini", cx);
            })
        });
        render_frames(cx, window);
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        cx.update_window(window, |_, window, cx| {
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("mine".to_owned()));
        })
        .expect("window");
        Self {
            screen,
            nick,
            hub,
            window,
            app,
        }
    }

    /// An agent of `thread-mini`, on the server `environment`, opens Devices.
    fn ask(
        &self,
        cx: &mut TestAppContext,
        environment: &str,
        target: Option<serde_json::Value>,
    ) -> Answer {
        let mut request = json!({"requestId": "r", "threadId": "thread-mini", "panel": "devices",
            "focusWindow": true});
        if let Some(target) = target {
            request["target"] = target;
        }
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(
                    panel_request(request),
                    Some(environment),
                    cx,
                )
            })
        })
    }

    /// `ask`'s answer: how Devices stands, or why it failed.
    fn answer(
        &self,
        cx: &mut TestAppContext,
        answer: Answer,
    ) -> Result<conn_contract::AgentPanelDevicesStatus, String> {
        let response = self.response(cx, answer);
        response
            .devices_status
            .ok_or_else(|| response.error.unwrap_or_default())
    }

    /// Waits for `ask`'s response, which has a status or a reason and no session detail.
    fn response(
        &self,
        cx: &mut TestAppContext,
        mut answer: Answer,
    ) -> conn_contract::AgentPanelResponse {
        let mut got = None;
        wait_until(cx, |cx| {
            render_frames(cx, self.window);
            got = answer.try_recv().ok();
            got.is_some()
        });
        let response = got.expect("an answer").panel;
        assert_eq!(response.ok, response.devices_status.is_some());
        assert_eq!(response.ok, response.error.is_none());
        let text = conn_contract::to_json(&response).to_string();
        for private in ["synthetic-secret", &self.screen.url] {
            assert!(!text.contains(private), "{text}");
        }
        response
    }

    /// The Hub lists `mini` as given from now on, and the app has read it.
    fn list_mini(&self, cx: &mut TestAppContext, mini: Option<bool>) {
        *self.hub.mini.lock().unwrap() = mini;
        let client = OrbitFleetClient::new(self.hub.clone());
        let fleet = RT.block_on(client.list_fleet(Some("studio"))).unwrap();
        cx.update(|cx| {
            self.app.update(cx, |app, _| app.set_fleet_for_test(fleet));
        });
    }

    fn select_tab(&self, cx: &mut TestAppContext, tab: RightPanelTab) {
        cx.update(|cx| {
            self.app
                .update(cx, |app, cx| app.select_right_panel_tab(tab, cx));
        });
        render_frames(cx, self.window);
    }

    /// Time for a connection nobody may start to show itself.
    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..20 {
            render_frames(cx, self.window);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn asked(&self) -> Vec<String> {
        self.hub.asked.lock().unwrap().clone()
    }

    fn viewers(&self) -> usize {
        self.screen
            .viewers
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn focus(&self, cx: &mut TestAppContext) -> Option<gpui_kit::FocusHandle> {
        cx.update_window(self.window, |_, window, cx| window.focused(cx))
            .expect("window")
    }

    fn shown_thread(&self, cx: &mut TestAppContext) -> Option<String> {
        super::open_thread(cx, &self.app)
    }

    fn shows_devices(&self, cx: &TestAppContext) -> bool {
        cx.read(|cx| {
            let app = self.app.read(cx);
            app.layout().right_panel_open
                && app.right_panel_tabs().active()
                    == Some(&conn_state::PanelSurface::Kind(RightPanelTab::Device))
        })
    }
}

fn thread_host() -> Option<serde_json::Value> {
    Some(json!({"kind": "thread_host"}))
}

fn node(name: &str) -> Option<serde_json::Value> {
    Some(json!({"kind": "node", "name": name}))
}

/// "Open Devices and connect me to your machine", from a thread on Mini with Conn on studio.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn an_agent_on_mini_shows_minis_live_screen_on_studio(cx: &mut TestAppContext) {
    use conn_contract::AgentPanelDevicesStatus::{Live, Opening};
    let studio = Studio::open(cx);
    let focus = studio.focus(cx);
    assert!(focus.is_some());

    let alone = studio.ask(cx, MINI_ENV, None);
    assert_eq!(studio.answer(cx, alone), Ok(Opening));
    assert!(studio.shows_devices(cx) && labelled(cx, studio.window, "Open mini screen"));
    assert_eq!(studio.asked(), Vec::<String>::new(), "only the panel");

    let mut screen = studio.ask(cx, MINI_ENV, thread_host());
    wait_until(cx, |cx| labelled(cx, studio.window, "Connected"));
    render_frames(cx, studio.window);
    assert!(screen.try_recv().is_err(), "connected, and no frame yet");
    studio.screen.show_picture();
    assert_eq!(studio.answer(cx, screen), Ok(Live));
    assert!(studio.shows_devices(cx));
    assert_eq!(
        (studio.asked(), studio.viewers()),
        (vec!["mini".to_owned()], 1)
    );

    // What the user was doing goes on.
    assert_eq!(studio.shown_thread(cx).as_deref(), Some("thread-mini"));
    assert_eq!(studio.focus(cx), focus);
    let clipboard = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(clipboard.as_deref(), Some("mine"));

    // The row's own button takes the same path.
    click_row(cx, studio.window, "Disconnect", MouseButton::Left);
    wait_until(cx, |cx| labelled(cx, studio.window, "Open mini screen"));
    click_row(cx, studio.window, "Open mini screen", MouseButton::Left);
    wait_until(cx, |_| studio.viewers() == 2);
    assert_eq!(studio.asked(), ["mini", "mini"]);
}

/// The Hub refuses studio its notices and grants it Mini. An agent's request from a thread on another tab shows Mini's
/// screen with one grant. Neither the screen the thread had before nor Mini connects by coming into view.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn an_agent_shows_a_granted_mac_after_a_refusal_from_another_tab(cx: &mut TestAppContext) {
    use conn_contract::AgentPanelDevicesStatus::Live;
    let studio = Studio::open(cx);
    studio.nick.show_picture();
    studio.screen.show_picture();
    let before = studio.ask(cx, MINI_ENV, node("nick"));
    assert_eq!(studio.answer(cx, before), Ok(Live));
    studio.select_tab(cx, RightPanelTab::Files);
    let expire = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_mins(6));
        cx.run_until_parked();
    };
    expire(cx);

    let refusing = Arc::new(Outage {
        answers: std::sync::Mutex::new(Answers::Refuses("node_access.required")),
        opens: tokio::sync::watch::channel(false).0,
        decides: tokio::sync::watch::channel(true).0,
        panels: std::sync::Mutex::default(),
        asked: std::sync::Mutex::default(),
    });
    cx.update(|cx| {
        studio.app.update(cx, |app, cx| {
            let tasks = conn_desktop::orbit::OrbitTasksClient::new(refusing.clone());
            let runtime = crate::orbit_tasks::OrbitTasksRuntime::following(tasks);
            app.follow_orbit_for_test(refusing.clone(), runtime, cx);
        })
    });
    wait_until(cx, |cx| {
        let status = cx.read(|cx| studio.app.read(cx).orbit_status_for_test().clone());
        matches!(status, crate::orbit_sync::OrbitSyncStatus::Refused(_))
    });
    studio.select_tab(cx, RightPanelTab::Device);
    studio.settle(cx);
    assert_eq!(studio.asked(), ["nick"], "coming into view asks nothing");
    studio.select_tab(cx, RightPanelTab::Files);

    let screen = studio.ask(cx, MINI_ENV, node("mini"));
    assert_eq!(studio.answer(cx, screen), Ok(Live));
    assert!(studio.shows_devices(cx));
    assert_eq!(studio.asked(), ["nick", "mini"], "one grant, for Mini");
    assert_eq!(studio.viewers(), 1);

    studio.select_tab(cx, RightPanelTab::Files);
    expire(cx);
    studio.select_tab(cx, RightPanelTab::Device);
    studio.settle(cx);
    assert_eq!(studio.asked(), ["nick", "mini"], "coming into view");
}

/// A stream slower than the wait answers `connecting`, and still arrives.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn an_agents_slow_screen_is_connecting(cx: &mut TestAppContext) {
    use conn_contract::AgentPanelDevicesStatus::{Connecting, Live};
    let studio = Studio::open(cx);
    let screen = studio.ask(cx, MINI_ENV, node("mini"));
    wait_until(cx, |cx| labelled(cx, studio.window, "Connected"));
    cx.executor()
        .advance_clock(conn_panel_device::HOST_SCREEN_WAIT);
    assert_eq!(studio.answer(cx, screen), Ok(Connecting));
    studio.screen.show_picture();
    let again = studio.ask(cx, MINI_ENV, node("mini"));
    assert_eq!(studio.answer(cx, again), Ok(Live));
}

/// A thread whose host is unknown or ambiguous, and a Mac that refuses: the reason, and no other Mac.
#[gpui_kit::test]
fn an_agents_screen_fails_without_trying_another_mac(cx: &mut TestAppContext) {
    let studio = Studio::open(cx);
    // Its threads are listed, but Orbit names no node for the server.
    let fleet = |targets| {
        let client = OrbitFleetClient::new(studio.hub.clone());
        let mut fleet = RT.block_on(client.list_fleet(Some("studio"))).unwrap();
        fleet.nodes = targets;
        fleet
    };
    let set = |cx: &mut TestAppContext, targets| {
        let fleet = fleet(targets);
        cx.update(|cx| {
            studio
                .app
                .update(cx, |app, _| app.set_fleet_for_test(fleet))
        });
    };
    let on = |name: &str| {
        let mut target = node_target(name);
        target.server_id = MINI_ENV.to_owned();
        target
    };
    set(cx, vec![node_target("mini")]);
    let unknown = studio.ask(cx, MINI_ENV, thread_host());
    let why = studio.answer(cx, unknown).unwrap_err();
    assert!(why.starts_with("Orbit does not say which Mac"), "{why}");
    set(cx, vec![on("mini"), on("nick")]);
    let ambiguous = studio.ask(cx, MINI_ENV, thread_host());
    let why = studio.answer(cx, ambiguous).unwrap_err();
    assert!(why.contains("more than one machine"), "{why}");
    let own = studio.ask(cx, MINI_ENV, node("studio"));
    let why = studio.answer(cx, own).unwrap_err();
    assert!(why.starts_with("Conn runs on studio itself"), "{why}");
    let missing = studio.ask(cx, MINI_ENV, node("Mini"));
    let why = studio.answer(cx, missing).unwrap_err();
    assert_eq!(why, "Devices lists no Mac named Mini.");
    assert_eq!(studio.asked(), Vec::<String>::new());

    set(cx, vec![on("mini")]);
    studio
        .hub
        .denies
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for (target, name) in [(thread_host(), "mini"), (node("nick"), "nick")] {
        let denied = studio.ask(cx, MINI_ENV, target);
        assert_eq!(
            studio.answer(cx, denied),
            Err(format!(
                "Conn could not show {name}'s screen: access removed."
            ))
        );
        assert_eq!(studio.asked().last().map(String::as_str), Some(name));
    }
    assert_eq!(studio.asked(), ["mini", "nick"], "each asked once");
}

/// The user looks at another thread: the tab waits in the agent's thread, and nothing connects or switches.
#[gpui_kit::test]
fn an_agents_devices_wait_in_a_thread_that_is_not_shown(cx: &mut TestAppContext) {
    use conn_contract::AgentPanelDevicesStatus::Opening;
    let studio = Studio::open(cx);
    let select = |cx: &mut TestAppContext, thread: &str| {
        cx.update(|cx| {
            studio
                .app
                .update(cx, |app, cx| app.select_thread(thread, cx))
        });
        render_frames(cx, studio.window);
    };
    select(cx, "thread-selected");
    let screen = studio.ask(cx, MINI_ENV, thread_host());
    let why = studio.answer(cx, screen).unwrap_err();
    assert!(why.contains("another thread"), "{why}");
    select(cx, "thread-mini");
    assert!(!studio.shows_devices(cx), "a refused request opens no tab");
    select(cx, "thread-selected");
    let alone = studio.ask(cx, MINI_ENV, None);
    assert_eq!(studio.answer(cx, alone), Ok(Opening));
    assert_eq!(studio.shown_thread(cx).as_deref(), Some("thread-selected"));
    assert!(!studio.shows_devices(cx));
    select(cx, "thread-mini");
    assert!(studio.shows_devices(cx));
    assert_eq!(studio.asked(), Vec::<String>::new());
}

/// The thread had nick's screen open, in a tab hidden for so long that its connection closed. A request for a Mac that
/// is not there does not bring it back, and one for a Mac that is connects to that one alone.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn an_agents_request_never_reconnects_the_mac_opened_before(cx: &mut TestAppContext) {
    use conn_contract::AgentPanelDevicesStatus::Live;
    let studio = Studio::open(cx);
    studio.nick.show_picture();
    studio.screen.show_picture();
    let before = studio.ask(cx, MINI_ENV, node("nick"));
    assert_eq!(studio.answer(cx, before), Ok(Live));
    let nicks = || {
        studio
            .nick
            .viewers
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    let streams = |cx: &TestAppContext| {
        cx.read(|cx| {
            let panel = studio.app.read(cx).right_panel_for_test().read(cx);
            let device = panel.device_for_test().expect("mounted");
            device.read(cx).has_active_stream()
        })
    };
    studio.select_tab(cx, RightPanelTab::Files);
    cx.executor().advance_clock(Duration::from_mins(6));
    cx.run_until_parked();
    assert!(!streams(cx), "the park expired");

    for (mini, target, why) in [
        (Some(false), thread_host(), "mini is offline."),
        (None, node("mini"), "Devices lists no Mac named mini."),
    ] {
        studio.list_mini(cx, mini);
        let refused = studio.ask(cx, MINI_ENV, target);
        assert_eq!(studio.answer(cx, refused), Err(why.to_owned()));
        studio.settle(cx);
        assert_eq!(studio.asked(), ["nick"], "{why}");
        assert!(!streams(cx) && nicks() == 1, "{why}");
        assert!(!labelled(cx, studio.window, "Mac desktop"), "{why}");
    }

    studio.list_mini(cx, Some(true));
    let screen = studio.ask(cx, MINI_ENV, thread_host());
    assert_eq!(studio.answer(cx, screen), Ok(Live));
    assert_eq!(studio.asked(), ["nick", "mini"]);
    assert_eq!((nicks(), studio.viewers()), (1, 1));
}

/// Devices in a window of its own belongs to no thread: whatever machine the shown thread runs on,
/// the window's fleet marks none as current and lists them in one order. The thread's own Devices
/// marks its machine as before.
#[gpui_kit::test]
fn a_devices_window_marks_no_machine_of_the_shown_thread(cx: &mut TestAppContext) {
    use crate::panels::header::WindowTarget;
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let hub = OrbitFleetClient::new(Arc::new(Hub));
    let mut fleet = RT.block_on(hub.list_fleet(None)).unwrap();
    fleet.nodes.push(node_target("mini"));
    fleet.nodes.push(node_target("nick"));
    let (_events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.follow_fleet_for_test(hub.clone(), rx, cx);
            app.set_fleet_for_test(fleet);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
            app.open_in_window(RightPanelTab::Device, &WindowTarget::New, cx);
        })
    });
    cx.run_until_parked();
    let group = cx.read(|cx| {
        let groups = app.read(cx).panel_groups_for_test();
        groups.read(cx).get().groups()[0].id().clone()
    });
    let (devices, view) = cx
        .read(|cx| app.read(cx).panel_window_for_test(&group))
        .expect("its window");
    let screens = |cx: &mut TestAppContext, window: AnyWindowHandle| {
        render_frames(cx, window);
        cx.update_window(window, |_, window, _| {
            let mut rows: Vec<_> = window
                .elements()
                .iter()
                .filter_map(|row| {
                    let name = row
                        .label()?
                        .strip_prefix("Open ")?
                        .strip_suffix(" screen")?;
                    Some((f32::from(row.bounds().top()) as i32, name.to_owned()))
                })
                .collect();
            rows.sort();
            rows.into_iter().map(|(_, name)| name).collect::<Vec<_>>()
        })
        .expect("Devices")
    };
    let mut orders = Vec::new();
    // The thread runs on the VM task-42, then on the Mac mini, then on the Mac nick.
    for (environment, current_vm, current_node) in [
        ("factory", true, None),
        ("mini", false, Some("mini")),
        ("nick", false, Some("nick")),
    ] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.show_threads_of_for_test(environment);
                app.select_right_panel_tab(RightPanelTab::Device, cx);
            })
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let shown = view.read(cx).links_for_test().fleet.clone();
            assert_eq!(shown.current_node, None, "{environment}: the window's");
            assert!(!shown.vms.is_empty(), "{environment}: the VM is listed");
            assert!(!shown.vms.iter().any(|vm| vm.current), "{environment}");
            let panel = app.read(cx).right_panel_for_test().read(cx);
            let thread = panel.device_fleet_for_test();
            assert_eq!(
                thread.current_node.as_deref(),
                current_node,
                "{environment}"
            );
            assert!(thread.vms.iter().all(|vm| vm.current == current_vm));
        });
        orders.push(screens(cx, devices));
        assert!(!screens(cx, window).is_empty(), "the thread's own Devices");
    }
    assert!(orders[0].len() >= 3, "{orders:?}");
    assert_eq!(orders[0], orders[1]);
    assert_eq!(orders[1], orders[2]);
}

/// A live screen keeps every press for its Mac. A menu open beside it closes all the same, in a
/// window of its own as over the thread, and the Mac gets the press once, as without a menu.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn a_press_on_a_live_screen_closes_an_open_menu(cx: &mut TestAppContext) {
    use crate::panels::header::WindowTarget;
    use gpui_kit::point;
    use gpui_kit::test::TestEventExt as _;
    use std::sync::atomic::Ordering::SeqCst;
    let studio = Studio::open(cx);
    studio.screen.show_picture();
    let bounds = |cx: &mut TestAppContext, window: AnyWindowHandle, of: &str| {
        render_frames(cx, window);
        cx.update_window(window, |_, window, _| {
            let elements = window.elements();
            let named = |element: &&gpui_kit::test::ElementSnapshot| {
                let id = element.path().last().map(ToString::to_string);
                element.label() == Some(of) || id.is_some_and(|id| id.starts_with(of))
            };
            elements.iter().find(named).map(|element| element.bounds())
        })
        .expect("the window")
    };
    let press = |cx: &mut TestAppContext, window: AnyWindowHandle, at, button| {
        cx.update_window(window, |_, window, cx| {
            window.pointer_move(at, None, cx);
            window.pointer_down(at, button, cx);
            window.pointer_up(at, button, cx);
        })
        .expect("the window");
        render_frames(cx, window);
    };
    // `tab` is the place of the Devices tab. Both menus open, or only the tab's.
    let check = |cx: &mut TestAppContext, window: AnyWindowHandle, tab: &str, menus: &[&str]| {
        let before = studio.viewers();
        click_row(cx, window, "Open mini screen", MouseButton::Left);
        wait_until(cx, |cx| {
            render_frames(cx, window);
            studio.viewers() == before + 1 && labelled(cx, window, "Disconnect")
        });
        // The middle of the picture, under the screen's own bar.
        let bar = bounds(cx, window, "vm-toolbar").expect("the live screen's bar");
        let height = cx
            .update_window(window, |_, window, _| window.viewport_size().height)
            .expect("the window");
        let at = point(bar.center().x, (bar.bottom() + height) / 2.0);
        let presses = || studio.screen.presses.load(SeqCst);
        // The first press that arrives says that the picture is there.
        let start = presses();
        wait_until(cx, |cx| {
            press(cx, window, at, MouseButton::Left);
            presses() > start
        });
        settle(cx);
        for menu in menus {
            for button in [MouseButton::Left, MouseButton::Right] {
                let (trigger, with) = match *menu {
                    "panel-tab-menu" => (tab, MouseButton::Right),
                    _ => ("right-panel-add-btn", MouseButton::Left),
                };
                let from = bounds(cx, window, trigger).expect("what opens the menu");
                press(cx, window, from.center(), with);
                let open = bounds(cx, window, menu).expect("the menu is open");
                assert!(!open.contains(&at), "beside {menu}");
                let before = presses();
                press(cx, window, at, button);
                assert!(bounds(cx, window, menu).is_none(), "{menu} {button:?}");
                wait_until(cx, |_| presses() > before);
                settle(cx);
                assert_eq!(presses(), before + 1, "{menu} {button:?}: once");
            }
        }
    };

    cx.update(|cx| {
        studio.app.update(cx, |app, cx| {
            app.open_in_window(RightPanelTab::Browser, &WindowTarget::New, cx);
        });
    });
    cx.run_until_parked();
    let group = cx.read(|cx| {
        let groups = studio.app.read(cx).panel_groups_for_test();
        groups.read(cx).get().groups()[0].id().clone()
    });
    cx.update(|cx| {
        studio.app.update(cx, |app, cx| {
            app.open_in_window(
                RightPanelTab::Device,
                &WindowTarget::Group(group.clone()),
                cx,
            );
        });
    });
    cx.run_until_parked();
    let (window, _) = cx
        .read(|cx| studio.app.read(cx).panel_window_for_test(&group))
        .expect("its window");
    check(
        cx,
        window,
        "right-panel-tab-1-",
        &["right-panel-add-menu", "panel-tab-menu"],
    );

    // The same Mac over the thread: its newest viewer has it.
    studio.select_tab(cx, RightPanelTab::Device);
    let place = cx.read(|cx| {
        let tabs = studio.app.read(cx).right_panel_tabs();
        let open = tabs.active_id().expect("an open tab");
        tabs.ids().position(|id| id == open).expect("its place")
    });
    let tab = format!("right-panel-tab-{place}-");
    check(cx, studio.window, &tab, &["panel-tab-menu"]);
}
