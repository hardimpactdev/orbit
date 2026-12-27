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
use crate::ui_tests::{click_row, labelled};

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

/// The notice that the Hub is back can come before the Hub answers, and it does not come again.
#[gpui_kit::test]
fn a_fleet_read_that_fails_is_read_again_until_the_hub_answers(cx: &mut TestAppContext) {
    struct Starting(std::sync::atomic::AtomicBool);
    impl HubTransport for Starting {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async {
                    Ok(HubResponse {
                        status: 503,
                        body: String::new(),
                    })
                });
            }
            Hub.send(request)
        }
    }

    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let hub = Arc::new(Starting(true.into()));
    let (events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.follow_fleet_for_test(OrbitFleetClient::new(hub.clone()), rx, cx);
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    events
        .send(conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged)
        .unwrap();
    let quiet = Instant::now() + Duration::from_millis(300);
    while Instant::now() < quiet {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!labelled(cx, window, "Open mini screen"));

    hub.0.store(false, std::sync::atomic::Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_secs(1));
    wait_until(cx, |cx| labelled(cx, window, "Open mini screen"));
}

/// A device without access asks once for each notice, not until it gets an answer.
#[gpui_kit::test]
fn a_fleet_read_the_hub_denies_is_not_repeated(cx: &mut TestAppContext) {
    struct Denies(std::sync::atomic::AtomicUsize);
    impl HubTransport for Denies {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(HubResponse {
                    status: 403,
                    body: r#"{"error":{"code":"node_access.required","message":"no"}}"#.into(),
                })
            })
        }
    }

    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    let hub = Arc::new(Denies(0.into()));
    let (events, rx) = tokio::sync::broadcast::channel(4);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.follow_fleet_for_test(OrbitFleetClient::new(hub.clone()), rx, cx);
        })
    });
    let asked = || hub.0.load(std::sync::atomic::Ordering::SeqCst);
    let mut before = 0;
    for _ in 0..2 {
        events
            .send(conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged)
            .unwrap();
        wait_until(cx, |_| asked() > before);
        // Longer than every pause between two attempts together, had there been any.
        let settle = |cx: &mut TestAppContext| {
            let quiet = Instant::now() + Duration::from_millis(200);
            while Instant::now() < quiet {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        settle(cx);
        before = asked();
        for _ in 0..3 {
            cx.executor().advance_clock(Duration::from_secs(60));
            settle(cx);
        }
        assert_eq!(asked(), before);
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
    assert!(labelled(cx, window, xcode) && labelled(cx, window, "Enable studio"));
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
