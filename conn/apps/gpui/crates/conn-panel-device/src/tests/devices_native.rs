//! The approved Devices pages, drawn from what the Hub's registry says and nothing else: no server and no VM.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_orbit::fleet::OrbitFleetNode;
use conn_orbit::hub::{BoxFuture, HubMethod};
use conn_orbit::{HubError, HubRequest, HubResponse, HubTransport, OrbitFleetClient};
use serde_json::Value;

use super::*;
use crate::DeviceFleet;

/// A Mac's registry row.
fn mac(name: &str, screen: bool, simulators: bool, devices: Value) -> Value {
    json!({
        "name": name, "host": name, "platform": "macos", "online": true,
        "agent": {"state": "online", "since": null},
        "settings": {"remote_control": screen, "devices": simulators, "devices_allow_agents": false},
        "remote_control": if screen { "ready" } else { "not_running" },
        "devices": devices,
    })
}

fn ready() -> Value {
    json!({"ios": "ready", "android": "ready"})
}

fn starting() -> Value {
    json!({"ios": "starting", "android": "starting"})
}

fn nodes(rows: &[Value]) -> Vec<OrbitFleetNode> {
    rows.iter()
        .map(|row| serde_json::from_value(row.clone()).expect("node"))
        .collect()
}

/// Hands the panel `rows` as the app does after a `node.updated`.
fn registry(
    cx: &mut TestAppContext,
    panel: &Entity<DevicePanel>,
    hub: Option<&OrbitFleetClient>,
    rows: &[Value],
) {
    let fleet = DeviceFleet {
        read: next_read(),
        nodes: Some(nodes(rows)),
        hub: hub.cloned(),
        ..DeviceFleet::default()
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
}

/// What `node`'s relay listed.
fn devices(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, node: &str, devices: Value) {
    let devices = serde_json::from_value(devices).expect("devices");
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let inventory = p.hub.inventories.entry(node.to_owned()).or_default();
            inventory.devices = Some(devices);
            cx.notify();
        });
    });
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) {
    let id = id.to_owned();
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(gpui_kit::SharedString::from(id), cx);
    })
    .expect("window");
}

fn has(rows: &[String], label: &str) -> bool {
    rows.iter().any(|row| row == label)
}

/// The vertical place of the element `label`.
fn top(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> f32 {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        f32::from(window.find_by_label(label).bounds().top())
    })
    .expect("window")
}

fn switch(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> Option<bool> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find_by_label(label)
            .and_then(|element| element.checked())
    })
    .expect("window")
}

fn iphone(running: bool) -> Value {
    json!({"id": "UDID-1", "name": "iPhone 16 Pro", "platform": "ios", "running": running})
}

fn pixel(running: bool) -> Value {
    json!({"id": "emulator-5554", "name": "Pixel 9", "platform": "android", "running": running})
}

#[gpui_kit::test]
fn devices_first_run_offers_both_switches_of_every_mac(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    registry(
        cx,
        &panel,
        None,
        &[
            mac("node-2", false, false, json!({})),
            mac("node-3", false, false, json!({})),
            json!({"name": "beast", "host": "beast", "platform": "linux", "online": true}),
        ],
    );
    let rows = labels(cx, window);
    assert!(has(&rows, "Turn on a Mac"), "{rows:?}");
    for label in [
        "Screen on node-2",
        "Simulators on node-2",
        "Screen on node-3",
        "Simulators on node-3",
    ] {
        assert_eq!(switch(cx, window, label), Some(false), "{label}");
    }
    assert!(!rows.iter().any(|row| row.contains("beast")), "Macs only");
    assert!(has(&rows, "Find VMs"), "VMs can be looked for here too");

    registry(
        cx,
        &panel,
        None,
        &[
            mac("node-2", true, false, json!({})),
            mac("node-3", false, false, json!({})),
        ],
    );
    assert!(!has(&labels(cx, window), "Turn on a Mac"), "one Mac is on");
}

#[gpui_kit::test]
fn devices_enabling_follows_the_tools_the_hub_records(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    registry(
        cx,
        &panel,
        None,
        &[
            mac("node-2", false, true, starting()),
            mac("node-3", false, false, json!({})),
        ],
    );
    let tools = |cx: &mut TestAppContext, status: &str| {
        let tools = ["node", "expo-device-hub", "agent-device"].map(|package| {
            serde_json::from_value(json!({
                "manager": if package == "node" { "brew" } else { "npm" }, "package": package,
                "status": status, "error_code": (status == "failed").then_some("tool.manager_failed"),
            }))
            .expect("tool")
        });
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.hub.tools.insert("node-2".to_owned(), tools.to_vec());
                cx.notify();
            })
        });
    };
    let rows = labels(cx, window);
    assert!(!has(&rows, "Turn on a Mac"), "one is on, though not ready");
    assert!(has(&rows, "Manage device nodes") && has(&rows, "Enable node-3"));
    for (status, line) in [
        ("installing", "Simulators · Installing device tools…"),
        ("installed", "Simulators · Starting device tools…"),
        ("failed", "Simulators · Could not install expo-device-hub"),
    ] {
        tools(cx, status);
        let rows = labels(cx, window);
        assert!(has(&rows, line), "{line}: {rows:?}");
        assert!(has(&rows, "Manage device nodes"), "{status}: {rows:?}");
    }
    // The Screen of the same Mac is ready first: it is usable while the tools still install.
    tools(cx, "installing");
    let row = mac("node-2", true, true, starting());
    registry(cx, &panel, Some(&never()), &[row]);
    let rows = labels(cx, window);
    assert!(has(&rows, "Open node-2 screen"), "{rows:?}");
    assert!(has(&rows, "Simulators · Installing device tools…"));
}

/// A Hub that answers nothing.
fn never() -> OrbitFleetClient {
    OrbitFleetClient::new(Arc::new(Hub::default()))
}

#[gpui_kit::test]
fn devices_list_puts_screen_first_and_macs_that_are_off_last(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let vm = vm_candidate(&rt);
    let fleet = DeviceFleet {
        read: next_read(),
        nodes: Some(nodes(&[
            mac("node-2", true, true, ready()),
            mac("node-3", true, false, json!({})),
            mac("node-4", false, false, json!({})),
            mac("node-5", false, true, ready()),
        ])),
        vms: vec![vm.clone()],
        hub: Some(vm.hub),
        ..DeviceFleet::default()
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
    devices(cx, &panel, "node-2", json!([pixel(false), iphone(true)]));
    devices(cx, &panel, "node-5", json!([iphone(false)]));

    let order = [
        "Open node-2 screen",
        "Open iPhone 16 Pro on node-2",
        "Start Pixel 9 on node-2",
        "Open node-3 screen",
        "Start iPhone 16 Pro on node-5",
        "Enable node-4",
        "Open mac-vm-1 screen",
    ];
    let places: Vec<f32> = order.map(|label| top(cx, window, label)).to_vec();
    assert!(places.is_sorted_by(|a, b| a < b), "{places:?}");
    let rows = labels(cx, window);
    assert!(
        !has(&rows, "Open node-5 screen"),
        "only its Simulators are on"
    );
    assert!(
        !rows.iter().any(|row| row.ends_with("on node-3")),
        "only its Screen is on: {rows:?}"
    );

    click(cx, window, "device-enable-node-4");
    assert!(
        has(&labels(cx, window), "Screen on node-4"),
        "Enable opens Manage"
    );
}

#[gpui_kit::test]
fn devices_a_missing_sdk_leaves_the_rest_of_the_mac_usable(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    for (reported, works, need, fix, open) in [
        (
            json!({"ios": "xcode_missing", "android": "ready"}),
            pixel(true),
            "Install Xcode to use iOS simulators",
            "device-fix-iOS-node-3",
            "Open Pixel 9 on node-3",
        ),
        (
            json!({"ios": "ready", "android": "android_sdk_missing"}),
            iphone(true),
            "Install the Android SDK to use Android emulators",
            "device-fix-Android-node-3",
            "Open iPhone 16 Pro on node-3",
        ),
    ] {
        registry(
            cx,
            &panel,
            Some(&never()),
            &[mac("node-3", true, true, reported)],
        );
        devices(cx, &panel, "node-3", json!([works]));
        let places = [need, "Open node-3 screen", open].map(|label| top(cx, window, label));
        assert!(
            places.is_sorted(),
            "the warning is over what works: {places:?}"
        );

        click(cx, window, fix);
        let rows = labels(cx, window);
        for label in [
            "Check again",
            "Still working on node-3",
            "Open node-3 screen",
            open,
        ] {
            assert!(has(&rows, label), "{label}: {rows:?}");
        }
        // Installed: the page has nothing left to say.
        registry(
            cx,
            &panel,
            Some(&never()),
            &[mac("node-3", true, true, ready())],
        );
        let rows = labels(cx, window);
        assert!(!has(&rows, need) && !has(&rows, "Check again"), "{rows:?}");
    }
}

#[gpui_kit::test]
fn devices_an_offline_mac_collapses_and_returns(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    let online = mac("node-3", true, true, ready());
    registry(cx, &panel, Some(&never()), std::slice::from_ref(&online));
    devices(cx, &panel, "node-3", json!([iphone(true)]));
    assert!(has(&labels(cx, window), "Open iPhone 16 Pro on node-3"));

    let mut away = online.clone();
    away["online"] = json!(false);
    away["devices"] = json!({"ios": "offline", "android": "offline"});
    registry(cx, &panel, Some(&never()), &[away]);
    let rows = labels(cx, window);
    assert!(has(&rows, "Last seen recently"), "{rows:?}");
    assert!(!rows.iter().any(|row| row.starts_with("Open ")), "{rows:?}");
    assert!(!has(&rows, "Turn on a Mac"));

    registry(cx, &panel, Some(&never()), &[online]);
    let rows = labels(cx, window);
    assert!(has(&rows, "Open node-3 screen"));
    assert!(
        !has(&rows, "Open iPhone 16 Pro on node-3"),
        "its devices are read again: {rows:?}"
    );
}

#[gpui_kit::test]
fn devices_manage_lists_every_mac_with_its_own_agent_permission(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    let mut away = mac("node-5", true, false, json!({}));
    away["online"] = json!(false);
    registry(
        cx,
        &panel,
        None,
        &[
            mac(
                "node-2",
                true,
                true,
                json!({"ios": "ready", "android": "android_sdk_missing"}),
            ),
            mac("node-4", false, false, json!({})),
            away,
        ],
    );
    click(cx, window, "device-manage");
    for (label, on) in [
        ("Screen on node-2", true),
        ("Simulators on node-2", true),
        ("Allow agents to use devices on node-2", false),
        ("Screen on node-4", false),
        ("Simulators on node-4", false),
        ("Screen on node-5", true),
        ("Simulators on node-5", false),
    ] {
        assert_eq!(switch(cx, window, label), Some(on), "{label}");
    }
    assert_eq!(
        switch(cx, window, "Allow agents to use devices on node-4"),
        None,
        "nothing to allow without Simulators"
    );
    let rows = labels(cx, window);
    for label in [
        "iOS ready",
        "Android SDK missing",
        "How to fix Android on node-2",
    ] {
        assert!(has(&rows, label), "{label}: {rows:?}");
    }
}

/// Every row of a page starts and ends on the same edges, inside the 576 px column.
#[gpui_kit::test]
fn devices_rows_and_switches_share_their_edges(cx: &mut TestAppContext) {
    for width in [420.0, 900.0] {
        let (window, panel) = mount_wide(cx, width);
        registry(
            cx,
            &panel,
            None,
            &[
                mac("node-2", true, true, ready()),
                mac("node-4", false, false, json!({})),
            ],
        );
        click(cx, window, "device-manage");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let edges = |id: &'static str| {
                let bounds = window.find(id).bounds();
                (f32::from(bounds.left()), f32::from(bounds.right()))
            };
            let rows = [
                "device-manage-node-2",
                "device-manage-screen-node-2",
                "device-manage-simulators-node-2",
                "device-manage-agents-node-2",
                "device-manage-node-4",
            ]
            .map(edges);
            assert!(rows.iter().all(|row| *row == rows[0]), "{rows:?}");
            let (left, right) = rows[0];
            assert!(left >= 16.0 && right <= width - 16.0 && right - left <= 576.0);
            let switches = [
                "device-switch-screen-node-2",
                "device-switch-simulators-node-2",
                "device-switch-agents-node-2",
                "device-switch-screen-node-4",
            ]
            .map(|id| edges(id).1);
            assert!(
                switches.iter().all(|end| *end == right - 12.0),
                "{switches:?}"
            );
        })
        .expect("window");
    }
}

/// A Hub whose registry changes only by an accepted settings write.
#[derive(Default)]
struct Hub {
    rows: Mutex<Vec<Value>>,
    refuse: Mutex<Option<(u16, &'static str)>>,
    writes: Mutex<Vec<Value>>,
}

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let answer = |status: u16, body: Value| {
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        };
        let reply = match (request.method, request.path.as_str()) {
            (HubMethod::Get, "/nodes") => answer(200, json!({"data": *self.rows.lock().unwrap()})),
            (HubMethod::Get, "/tools") => answer(200, json!({"data": []})),
            (HubMethod::Patch, "/nodes/node-2/settings") => {
                let change: Value = serde_json::from_str(&request.body.unwrap()).unwrap();
                self.writes.lock().unwrap().push(change.clone());
                if let Some((status, code)) = *self.refuse.lock().unwrap() {
                    let error = json!({"code": code, "message": "refused"});
                    answer(status, json!({"error": error}))
                } else {
                    let mut rows = self.rows.lock().unwrap();
                    for (key, on) in change.as_object().unwrap() {
                        rows[0]["settings"][key] = on.clone();
                    }
                    answer(200, json!({"data": rows[0]}))
                }
            }
            _ => Err(HubError::Timeout),
        };
        Box::pin(async move { reply })
    }
}

fn wait_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui_kit::test]
fn devices_a_refused_switch_stays_where_the_hub_has_it(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, panel) = mount(cx);
    let row = mac("node-2", false, false, json!({}));
    let hub = Arc::new(Hub {
        rows: Mutex::new(vec![row.clone()]),
        refuse: Mutex::new(Some((403, "node_access.required"))),
        ..Hub::default()
    });
    let client = OrbitFleetClient::new(hub.clone());
    registry(cx, &panel, Some(&client), &[row]);
    let settled = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let hub = &panel.read(cx).hub;
            hub.writing.is_empty() && !hub.reading
        })
    };

    click(cx, window, "device-switch-screen-node-2");
    assert_eq!(
        switch(cx, window, "Screen on node-2"),
        Some(false),
        "nothing moves before the Hub answers"
    );
    wait_until(cx, settled);
    assert_eq!(switch(cx, window, "Screen on node-2"), Some(false));
    let refused = "This device can't change this. Only a device with Hub access can.";
    let rows = labels(cx, window);
    assert!(has(&rows, refused), "{rows:?}");

    *hub.refuse.lock().unwrap() = None;
    let mut cached = DeviceFleet {
        read: next_read(),
        nodes: Some(nodes(&hub.rows.lock().unwrap())),
        hub: Some(client.clone()),
        ..DeviceFleet::default()
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(cached.clone(), cx)));
    click(cx, window, "device-switch-screen-node-2");
    wait_until(cx, settled);
    click(cx, window, "device-manage");
    assert_eq!(switch(cx, window, "Screen on node-2"), Some(true));
    // A thread switch hands over the read from before the change again.
    cached.current_node = Some("node-2".to_owned());
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(cached, cx)));
    assert_eq!(
        switch(cx, window, "Screen on node-2"),
        Some(true),
        "an old read moves nothing back"
    );
    assert!(!has(&labels(cx, window), refused));
    assert_eq!(
        *hub.writes.lock().unwrap(),
        [
            json!({"remote_control": true}),
            json!({"remote_control": true})
        ],
        "Screen changes alone"
    );
}

/// The ⋯ menu changes the same Hub settings, and simulators going off take the agents' permission with them.
#[gpui_kit::test]
fn devices_menu_keeps_agents_a_checkmark_and_withdraws_them_with_simulators(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (window, panel) = mount(cx);
    let row = mac(
        "node-2",
        true,
        true,
        json!({"ios": "xcode_missing", "android": "android_sdk_missing"}),
    );
    let hub = Arc::new(Hub {
        rows: Mutex::new(vec![row.clone()]),
        ..Hub::default()
    });
    registry(
        cx,
        &panel,
        Some(&OrbitFleetClient::new(hub.clone())),
        &[row],
    );
    let settled = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let hub = &panel.read(cx).hub;
            hub.writing.is_empty() && !hub.reading
        })
    };
    let agents = "Allow agents to use devices";
    for (item, on, write) in [
        ("agents", false, json!({"devices_allow_agents": true})),
        (
            "simulators",
            true,
            json!({"devices": false, "devices_allow_agents": false}),
        ),
    ] {
        click(cx, window, "device-menu-node-2");
        assert_eq!(switch(cx, window, agents), Some(on));
        click(cx, window, &format!("device-menu-{item}-node-2"));
        wait_until(cx, settled);
        assert_eq!(hub.writes.lock().unwrap().last(), Some(&write));
    }
    click(cx, window, "device-menu-node-2");
    let rows = labels(cx, window);
    assert!(!has(&rows, agents), "without Simulators: {rows:?}");
    assert!(has(&rows, "Turn on Simulators") && has(&rows, "Turn off Screen"));
}
