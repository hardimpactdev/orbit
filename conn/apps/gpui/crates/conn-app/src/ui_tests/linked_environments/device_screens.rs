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
