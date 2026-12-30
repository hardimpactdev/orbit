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

/// VMs are ready whatever the Macs' switches say: with every Mac off they are searched under the page that turns one on.
#[gpui_kit::test]
fn devices_first_run_searches_its_vms_and_keeps_its_switches(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let first = vm_candidate(&rt);
    let mut second = vm_candidate(&rt);
    second.instance_id = 2;
    second.label = "build-box".to_owned();
    second.host = Some("attic".to_owned());
    second.current = true;
    let fleet = DeviceFleet {
        read: next_read(),
        nodes: Some(nodes(&[mac("node-2", false, false, json!({}))])),
        hub: Some(first.hub.clone()),
        vms: vec![first, second],
        ..DeviceFleet::default()
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
    for (query, one, two) in [
        ("", true, true),
        ("MAC-VM", true, false),
        ("attic", false, true),
        ("virtual this thread", false, true),
        ("machine ready", true, true),
        ("nowhere", false, false),
    ] {
        search(cx, window, &panel, query);
        let rows = labels(cx, window);
        assert_eq!(has(&rows, "Open mac-vm-1 screen"), one, "{query}: {rows:?}");
        assert_eq!(
            has(&rows, "Open build-box screen"),
            two,
            "{query}: {rows:?}"
        );
        let none = rows.iter().any(|row| row.starts_with("No devices match"));
        assert_eq!(none, !one && !two, "{query}: {rows:?}");
        assert!(has(&rows, "Turn on a Mac"), "{query}");
        assert!(!has(&rows, "Search devices, nothing to search"));
        for label in ["Screen on node-2", "Simulators on node-2"] {
            assert_eq!(switch(cx, window, label), Some(false), "{query}");
        }
    }
    click(cx, window, "device-search-clear");
    click(cx, window, "vm-row-2");
    cx.read(|cx| {
        let key = panel.read(cx).vm.selected_key().cloned();
        assert_eq!(key.as_deref(), Some("2"), "the row's own target");
    });
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    assert!(has(&labels(cx, window), "Open mac-vm-1 screen"));
}

/// A refresh that fails says so beside the switches, which show what the Hub last said, and one that works clears it.
#[gpui_kit::test]
fn devices_first_run_tells_a_failed_refresh(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, panel) = mount(cx);
    let row = mac("node-2", false, false, json!({}));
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
    let error = "Could not read the Macs from the Hub.";
    assert!(!has(&labels(cx, window), error));
    for down in [true, false] {
        hub.down.store(down, std::sync::atomic::Ordering::SeqCst);
        click(cx, window, "device-refresh");
        wait_until(cx, |cx| cx.read(|cx| !panel.read(cx).hub.reading));
        let rows = labels(cx, window);
        assert_eq!(has(&rows, error), down, "{rows:?}");
        assert!(has(&rows, "Turn on a Mac") && has(&rows, "Refresh devices"));
        assert_eq!(switch(cx, window, "Screen on node-2"), Some(false));
    }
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
    assert!(has(&rows, "Manage device nodes"));
    assert!(!rows.iter().any(|row| row.contains("node-3")), "{rows:?}");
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
fn devices_list_puts_screen_first_and_leaves_out_macs_that_are_off(cx: &mut TestAppContext) {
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

    assert!(
        !rows.iter().any(|row| row.contains("node-4")),
        "one that is off is only under Manage: {rows:?}"
    );

    // The search leaves rows, never other targets.
    search(cx, window, &panel, "IPHONE node-2");
    let rows = labels(cx, window);
    for (label, shown) in [
        ("Open iPhone 16 Pro on node-2", true),
        ("Power off iPhone 16 Pro on node-2", true),
        ("Start Pixel 9 on node-2", false),
        ("Open node-2 screen", false),
        ("Start iPhone 16 Pro on node-5", false),
        ("Open mac-vm-1 screen", false),
    ] {
        assert_eq!(has(&rows, label), shown, "{label}: {rows:?}");
    }
    click(cx, window, "device-search-clear");
    let cleared: Vec<f32> = order.map(|label| top(cx, window, label)).to_vec();
    assert_eq!(cleared, places, "clear brings every row back");
    let typing = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            use gpui_kit::Focusable as _;
            panel.read(cx).search.focus_handle(cx).is_focused(window)
        })
        .expect("window")
    };
    assert!(typing(cx), "and the search goes on");

    cx.update_window(window, |_, window, cx| window.input("no such thing", cx))
        .expect("window");
    let rows = labels(cx, window);
    assert!(has(&rows, "No devices match “no such thing”"), "{rows:?}");
    assert!(has(&rows, "Refresh devices") && has(&rows, "Manage device nodes"));
    cx.simulate_keystrokes(window, "escape");
    assert!(has(&labels(cx, window), "Open node-3 screen"));
    assert!(!typing(cx), "Escape empties the search and leaves it");
}

/// Types `query` over what the list is searched for.
fn search(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    query: &str,
) {
    cx.update_window(window, |_, window, cx| {
        let input = panel.read(cx).search.clone();
        input.update(cx, |input, cx| {
            input.set_value(query.to_owned(), window, cx);
        });
        panel.update(cx, |_, cx| cx.notify());
    })
    .expect("window");
}

#[gpui_kit::test]
fn devices_search_finds_offline_missing_and_busy_macs_and_vms(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let mut vm = vm_candidate(&rt);
    vm.current = true;
    let mut away = mac("node-3", true, true, json!({}));
    away["online"] = json!(false);
    let mut asks = mac("node-6", true, false, json!({}));
    asks["remote_control"] = json!("needs_permissions");
    let fleet = DeviceFleet {
        read: next_read(),
        nodes: Some(nodes(&[
            mac(
                "node-2",
                true,
                true,
                json!({"ios": "ready", "android": "android_sdk_missing"}),
            ),
            away,
            mac("node-5", false, true, starting()),
            asks,
        ])),
        vms: vec![vm.clone()],
        hub: Some(vm.hub),
        ..DeviceFleet::default()
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
    devices(cx, &panel, "node-2", json!([iphone(true)]));
    let key = ("node-2".to_owned(), "UDID-1".to_owned());
    cx.update(|cx| panel.update(cx, |p, _| p.hub.stopping.insert(key)));

    let sdk = "Install the Android SDK to use Android emulators";
    let every = [
        "Open node-2 screen",
        "Power off iPhone 16 Pro on node-2",
        sdk,
        "Last seen recently",
        "Simulators setup",
        "Screen needs permission",
        "Open mac-vm-1 screen",
    ];
    for (query, found) in [
        ("offline", &[3][..]),
        ("emulator offline", &[3]),
        ("android sdk missing", &[2]),
        ("powering off", &[1]),
        ("running", &[1]),
        ("setting up", &[4]),
        ("needs permission", &[5]),
        ("desktop ready", &[0, 6]),
        ("STUDIO", &[6]),
        ("virtual this thread", &[6]),
        ("node-2", &[0, 1, 2]),
        ("node-2 node-3", &[]),
        ("   ", &[0, 1, 2, 3, 4, 5, 6]),
    ] {
        search(cx, window, &panel, query);
        let rows = labels(cx, window);
        for (index, label) in every.iter().enumerate() {
            assert_eq!(
                has(&rows, label),
                found.contains(&index),
                "{query}: {label}: {rows:?}"
            );
        }
        let none = rows.iter().any(|row| row.starts_with("No devices match"));
        assert_eq!(none, found.is_empty(), "{query}: {rows:?}");
    }

    // A refusal and a Mac's error are not searched away.
    search(cx, window, &panel, "nothing like it");
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.hub.refused.insert("node-3".into(), "Refused.".into());
            let inventory = p.hub.inventories.get_mut("node-2").expect("node-2");
            inventory.error = Some("The Mac did not answer.".into());
            p.hub.read_error = Some("Could not read the Macs.".into());
            cx.notify();
        });
    });
    let rows = labels(cx, window);
    for error in [
        "Refused.",
        "The Mac did not answer.",
        "Could not read the Macs.",
    ] {
        assert!(has(&rows, error), "{error}: {rows:?}");
    }
}

/// A refresh while a filter is on, and while the mouse is down: another emulator took the port, and the press that began
/// on the first one reaches neither.
#[gpui_kit::test]
fn devices_a_refresh_under_a_filter_never_retargets_a_press(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    registry(
        cx,
        &panel,
        Some(&never()),
        &[mac("node-2", true, true, ready())],
    );
    let list = |cx: &mut TestAppContext, name: &str, running: bool| {
        let device =
            json!({"id": "emulator-5554", "name": name, "platform": "android", "running": running});
        devices(cx, &panel, "node-2", json!([device, iphone(true)]));
    };
    for (button, running) in [
        ("device-open-node-2-emulator-5554", true),
        ("device-open-node-2-emulator-5554", false),
        ("device-power-off-node-2-emulator-5554", true),
    ] {
        list(cx, "Pixel_8", running);
        search(cx, window, &panel, "android");
        let at = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find(button).bounds().center()
            })
            .expect("window");
        let left = gpui_kit::MouseButton::Left;
        let none = gpui_kit::Modifiers::default();
        let mut mouse = gpui_kit::VisualTestContext::from_window(window, cx);
        mouse.simulate_mouse_move(at, None, none);
        mouse.simulate_mouse_down(at, left, none);
        list(cx, "Pixel_9", running);
        assert!(!has(&labels(cx, window), "iPhone 16 Pro"));
        let mut mouse = gpui_kit::VisualTestContext::from_window(window, cx);
        mouse.simulate_mouse_up(at, left, none);
        cx.read(|cx| {
            let p = panel.read(cx);
            assert!(p.open_device().is_none(), "{button}");
            assert!(p.starting_device().is_none(), "{button}");
            assert!(p.hub.stopping.is_empty(), "{button}");
        });
    }
    // A whole press opens what the row names now.
    list(cx, "Pixel_9", true);
    click(cx, window, "device-open-node-2-emulator-5554");
    cx.read(|cx| {
        let open = panel.read(cx).open_device().expect("open");
        assert_eq!(open.device.name, "Pixel_9");
    });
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

/// Every row starts and ends on the same edges, those of the bar's containers, at any width and in both themes.
#[gpui_kit::test]
fn devices_rows_and_switches_share_their_edges(cx: &mut TestAppContext) {
    for (width, theme) in [(420.0, "conn-light"), (900.0, "dark-ocean")] {
        let (window, panel) = mount_wide(cx, width);
        let tokens = Tokens::derive(&conn_theme::theme_by_id(theme).expect("theme"));
        cx.update(|cx| panel.update(cx, |p, cx| p.set_tokens(tokens, cx)));
        registry(
            cx,
            &panel,
            Some(&never()),
            &[
                mac("node-2", true, true, ready()),
                mac("node-4", false, false, json!({})),
            ],
        );
        devices(cx, &panel, "node-2", json!([iphone(true), pixel(false)]));
        // The first layout says how wide the panel is.
        let _ = labels(cx, window);
        cx.run_until_parked();
        let edges = |cx: &mut TestAppContext, ids: &[&'static str]| -> Vec<(f32, f32, f32)> {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                ids.iter()
                    .map(|id| {
                        let bounds = window.find(*id).bounds();
                        let [left, right, height] =
                            [bounds.left(), bounds.right(), bounds.size.height].map(f32::from);
                        (left, right, height)
                    })
                    .collect()
            })
            .expect("window")
        };
        // 4 px and the card's line.
        let (left, right) = (5.0, width - 5.0);
        let list = [
            "device-screen-node-2",
            "device-row-node-2-UDID-1-iPhone 16 Pro",
            "device-row-node-2-emulator-5554-Pixel 9",
        ];
        for row in edges(cx, &list) {
            assert_eq!(row, (left, right, 44.0), "{width}");
        }
        let field = edges(cx, &["device-search"])[0];
        assert_eq!((field.0, field.2), (4.0, 28.0));
        // The heading's icon is under the search's: 10 px in its field, 15 px wide.
        let icon = cx
            .update_window(window, |_, window, _| {
                window
                    .within("device-mac-node-2")
                    .find("device-section-icon")
                    .bounds()
            })
            .expect("window");
        assert_eq!(
            (f32::from(icon.left()), f32::from(icon.size.width)),
            (14.0, 15.0)
        );
        // One column of actions: ⋯ stands over the middle of the last button.
        let column = edges(
            cx,
            &[
                "device-menu-node-2",
                "vm-row-node:node-2",
                "device-open-node-2-UDID-1",
            ],
        );
        let middles: Vec<f32> = column.iter().map(|at| (at.0 + at.1) / 2.0).collect();
        assert!(middles.iter().all(|x| *x == middles[0]), "{middles:?}");
        let manage = edges(cx, &["device-manage"])[0];
        assert_eq!(manage.1, width - 6.0);
        assert_eq!(
            manage.1 - manage.0 == 24.0,
            width <= 480.0,
            "words only in a wide bar"
        );

        click(cx, window, "device-manage");
        let rows = edges(
            cx,
            &[
                "device-manage-node-2",
                "device-manage-screen-node-2",
                "device-manage-simulators-node-2",
                "device-manage-agents-node-2",
                "device-manage-node-4",
            ],
        );
        assert!(
            rows.iter()
                .all(|row| (row.0, row.1) == (left, right) && row.2 >= 44.0),
            "{rows:?}"
        );
        let switches = edges(
            cx,
            &[
                "device-switch-screen-node-2",
                "device-switch-simulators-node-2",
                "device-switch-agents-node-2",
                "device-switch-screen-node-4",
            ],
        );
        assert!(
            switches.iter().all(|at| at.1 == right - 6.0),
            "{switches:?}"
        );
        // The list's bar has no line, Manage's has one.
        let bar = edges(cx, &["device-toolbar"])[0].2;
        click(cx, window, "device-back");
        assert_eq!((edges(cx, &["device-toolbar"])[0].2, bar), (36.0, 37.0));
    }
}

/// Everything a narrow panel shows over a simulator has its name, fits, and Tools lies under the bar that closes it.
#[gpui_kit::test]
fn devices_simulator_controls_keep_their_names_in_a_narrow_panel(cx: &mut TestAppContext) {
    for width in [360.0, 900.0] {
        let (window, panel) = mount_wide(cx, width);
        registry(
            cx,
            &panel,
            Some(&never()),
            &[mac("node-2", true, true, ready())],
        );
        for (device, own) in [
            (iphone(true), &["Home", "Rotate device"][..]),
            (pixel(true), &["Home", "Back", "Recents"]),
        ] {
            let device: conn_client::device_hub::RelayDevice =
                serde_json::from_value(device).expect("device");
            cx.update(|cx| panel.update(cx, |p, cx| p.select_device("node-2", device, cx)));
            let mut names = own.to_vec();
            names.extend([
                "Device tools",
                "Save screenshot",
                "Switch device",
                "Power off device",
                "Annotate screen",
                "Annotations queue",
            ]);
            let _ = labels(cx, window);
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let mut last = 0.0;
                for name in &names {
                    let bounds = window.find_by_label(name).bounds();
                    let (left, right) = (f32::from(bounds.left()), f32::from(bounds.right()));
                    assert!(left >= last && right <= width, "{name}: {bounds:?}");
                    assert_eq!(f32::from(bounds.size.height), 24.0, "{name}");
                    last = right;
                }
                window.click("device-rail-tools", cx);
                window.render_frame(cx);
                let tools = window.find_by_label("Close tools").bounds();
                let bar = window.find_by_label("Device controls").bounds();
                assert_eq!(f32::from(bar.size.height), 37.0);
                assert_eq!(tools.top() >= bar.bottom(), width < 540.0, "{tools:?}");
                assert_eq!(f32::from(bar.right()) == width, width < 540.0);
                window.click("device-tools-close", cx);
                window.render_frame(cx);
                let bar_alone = window.find_by_label("Device controls").bounds();
                assert!(window.try_find_by_label("Close tools").is_none());
                window.click("device-rail-annotations-queue", cx);
                assert!(panel.read(cx).annotations.queue_open);
                window.render_frame(cx);
                assert_eq!(window.find_by_label("Device controls").bounds(), bar_alone);
                window.click("device-rail-annotations-queue", cx);
                assert!(!panel.read(cx).annotations.queue_open, "it closes it too");
                window.render_frame(cx);
                window.click("device-rail-switch", cx);
            })
            .expect("window");
        }
        assert!(has(&labels(cx, window), "Open node-2 screen"));
    }
}

/// A Hub whose registry changes only by an accepted settings write.
#[derive(Default)]
struct Hub {
    rows: Mutex<Vec<Value>>,
    refuse: Mutex<Option<(u16, &'static str)>>,
    writes: Mutex<Vec<Value>>,
    /// Reads of the registry meet an outage.
    down: std::sync::atomic::AtomicBool,
}

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        let answer = |status: u16, body: Value| {
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        };
        let down = self.down.load(std::sync::atomic::Ordering::SeqCst);
        let reply = match (request.method, request.path.as_str()) {
            (HubMethod::Get, "/nodes") if down => Err(HubError::Timeout),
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

/// Another Mac is turned on under Manage alone. It joins the list, and leaves it with its last switch.
#[gpui_kit::test]
fn devices_manage_adds_a_mac_to_the_list_and_takes_it_off(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, panel) = mount(cx);
    let rows = vec![
        mac("node-2", false, false, json!({})),
        mac("node-3", true, false, json!({})),
    ];
    let hub = Arc::new(Hub {
        rows: Mutex::new(rows.clone()),
        ..Hub::default()
    });
    registry(cx, &panel, Some(&OrbitFleetClient::new(hub.clone())), &rows);
    let settled = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let hub = &panel.read(cx).hub;
            hub.writing.is_empty() && !hub.reading
        })
    };
    let listed = |cx: &mut TestAppContext| {
        let rows = labels(cx, window);
        assert!(has(&rows, "node-3 actions"), "{rows:?}");
        rows.iter().any(|row| row.contains("node-2"))
    };
    assert!(!listed(cx), "nothing on the list turns node-2 on");
    let flip = |cx: &mut TestAppContext, which: &str| {
        click(cx, window, "device-manage");
        click(cx, window, &format!("device-switch-{which}-node-2"));
        wait_until(cx, settled);
        click(cx, window, "device-back");
    };
    flip(cx, "simulators");
    assert!(listed(cx));
    flip(cx, "screen");
    flip(cx, "simulators");
    assert!(listed(cx), "its Screen is still on");
    flip(cx, "screen");
    assert!(!listed(cx), "both are off");

    *hub.refuse.lock().unwrap() = Some((403, "node_access.required"));
    click(cx, window, "device-manage");
    click(cx, window, "device-switch-screen-node-2");
    wait_until(cx, settled);
    assert_eq!(switch(cx, window, "Screen on node-2"), Some(false));
    click(cx, window, "device-back");
    assert!(!listed(cx), "a refused switch adds nothing");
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
