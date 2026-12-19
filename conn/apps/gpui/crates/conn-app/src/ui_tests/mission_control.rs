//! Mission Control: one Mac destination for Work (`tasks-addon`) and the native Fleet view.

use std::cell::Cell;
use std::rc::Rc;

use conn_desktop::orbit::OrbitFleet;
use conn_desktop::orbit::fleet::{OrbitFleetInstance, OrbitInstanceAvailability};
use conn_desktop::orbit::tasks::PowerState;
use conn_state::RightPanelTab;
use gpui_kit::{MouseButton, TestAppContext};

use super::{click_row, labelled, mount_two_thread_app, render_frames};
use crate::panels::addons::{PanelAddon, PanelAddonManifest, TASKS_ADDON_ID};
use crate::panels::mission_control::{MissionControlFleet, MissionControlSection};

fn tasks_addon(dir: &tempfile::TempDir) -> PanelAddon {
    std::fs::create_dir_all(dir.path().join("dist")).expect("dist dir");
    std::fs::write(dir.path().join("dist/index.html"), "<!doctype html>").expect("entry");
    PanelAddon {
        manifest: PanelAddonManifest {
            id: TASKS_ADDON_ID.to_owned(),
            name: "Tasks".to_owned(),
            icon: Some("tasks".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            profile_origins: None,
            orbit_route: None,
            settings: None,
            order: None,
            capabilities: vec![
                "api.send".to_owned(),
                "conn.events.orbit_tasks".to_owned(),
                "conn.host.actions".to_owned(),
            ],
            webmcp: true,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(dir.path()).expect("canonical tasks root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: true,
        placeholder: None,
    }
}

fn record(
    id: i64,
    name: &str,
    node: Option<&str>,
    status: &str,
    power: Option<PowerState>,
    environment_id: Option<&str>,
    availability: OrbitInstanceAvailability,
) -> OrbitFleetInstance {
    OrbitFleetInstance {
        instance_id: id,
        name: name.to_owned(),
        project_id: Some(7),
        project_name: Some("Orbit".to_owned()),
        project_slug: Some("orbit".to_owned()),
        node_name: node.map(str::to_owned),
        status: status.to_owned(),
        power_state: power,
        environment_id: environment_id.map(str::to_owned),
        availability,
    }
}

/// A Hub inventory with one record in each state.
fn inventory_fleet() -> OrbitFleet {
    OrbitFleet {
        instance_environment_ids: Some(
            ["env-42", "env-43", "env-44"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ),
        inventory: vec![
            record(
                42,
                "main",
                Some("beast"),
                "active",
                Some(PowerState::Running),
                Some("env-42"),
                OrbitInstanceAvailability::Awake,
            ),
            record(
                43,
                "task-43",
                Some("beast"),
                "active",
                Some(PowerState::Stopped),
                Some("env-43"),
                OrbitInstanceAvailability::Sleeping,
            ),
            record(
                44,
                "task-44",
                Some("beast"),
                "failed",
                Some(PowerState::Stopped),
                Some("env-44"),
                OrbitInstanceAvailability::Unavailable,
            ),
            record(
                45,
                "task-45",
                Some("mini"),
                "active",
                Some(PowerState::Running),
                None,
                OrbitInstanceAvailability::NoStation,
            ),
        ],
        ..OrbitFleet::default()
    }
}

fn right_panel(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
) -> gpui_kit::Entity<crate::panels::RightPanel> {
    cx.read(|cx| app.read(cx).right_panel_for_test().clone())
}

#[gpui_kit::test]
fn mission_control_is_one_destination_for_work_and_fleet(cx: &mut TestAppContext) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let addon = tasks_addon(&dir);

    // One menu row: the packaged `tasks-addon` owns no row of its own beside Mission Control.
    let items = crate::panels::header::panel_menu_items(
        &[RightPanelTab::Tasks],
        std::slice::from_ref(&addon),
        true,
    );
    let rows: Vec<_> = items
        .iter()
        .filter(|item| {
            item.tab == RightPanelTab::Tasks
                || item.tab == RightPanelTab::Addon(TASKS_ADDON_ID.to_owned())
        })
        .map(|item| (item.label.clone(), item.tab.menu_shortcut()))
        .collect();
    assert_eq!(rows, [("Mission Control".to_owned(), "K")]);

    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([addon]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_mission_control(MissionControlSection::Fleet, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(app.read(cx).layout().right_panel_tab, RightPanelTab::Tasks);
        assert_eq!(
            panel.read(cx).mission_control_section(),
            MissionControlSection::Fleet
        );
    });
    assert_eq!(
        crate::panels::header::panel_tab_label(&RightPanelTab::Tasks, &[]),
        "Mission Control",
        "the tab title"
    );
    assert!(labelled(cx, window, "Work"), "the Work section");
    assert!(labelled(cx, window, "Fleet"), "the Fleet section");

    // Both sections are one surface: Work comes back on the same tab.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_mission_control(MissionControlSection::Work, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(app.read(cx).layout().right_panel_tab, RightPanelTab::Tasks);
        let tabs = app.read(cx).right_panel_tabs().tabs().to_vec();
        let mission_control = tabs
            .iter()
            .filter(|surface| {
                matches!(
                    surface,
                    conn_state::PanelSurface::Kind(RightPanelTab::Tasks)
                )
            })
            .count();
        assert_eq!(mission_control, 1, "one Mission Control tab: {tabs:?}");
        assert!(panel.read(cx).addon_mounted_for_test(TASKS_ADDON_ID));
    });
}

#[gpui_kit::test]
fn mission_control_work_fleet_round_trip_keeps_selected_task(cx: &mut TestAppContext) {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([tasks_addon(&dir)]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(inventory_fleet());
            app.push_mission_control_fleet(cx);
            app.open_task_in_panel(99, cx);
        });
    });
    render_frames(cx, window);
    let host = cx
        .read(|cx| panel.read(cx).addon_host_for_test(TASKS_ADDON_ID))
        .expect("Work page mounted");
    let work_visible = cx.read(|cx| host.read(cx).is_visible(cx));

    // Clicking Fleet hides the Work page but keeps it, and its task, alive.
    click_row(cx, window, "Fleet", MouseButton::Left);
    render_frames(cx, window);
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.mission_control_section(), MissionControlSection::Fleet);
        assert_eq!(p.selected_task_for_test(cx), Some(99));
        let same = p
            .addon_host_for_test(TASKS_ADDON_ID)
            .expect("still mounted");
        assert_eq!(same.entity_id(), host.entity_id(), "the same page");
        assert!(!host.read(cx).is_visible(cx), "Fleet covers the Work page");
        assert_eq!(app.read(cx).layout().right_panel_tab, RightPanelTab::Tasks);
    });
    assert!(labelled(cx, window, "Orbit / task-43"), "Fleet rows render");

    // Back to Work: the same page, route and task.
    click_row(cx, window, "Work", MouseButton::Left);
    render_frames(cx, window);
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.mission_control_section(), MissionControlSection::Work);
        assert_eq!(p.selected_task_for_test(cx), Some(99));
        let same = p
            .addon_host_for_test(TASKS_ADDON_ID)
            .expect("still mounted");
        assert_eq!(same.entity_id(), host.entity_id(), "the same page");
        assert_eq!(host.read(cx).is_visible(cx), work_visible);
    });

    // Opening a task from anywhere shows Work, even from Fleet.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_mission_control(MissionControlSection::Fleet, cx);
            app.open_task_in_panel(7, cx);
        });
    });
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.mission_control_section(), MissionControlSection::Work);
        assert_eq!(p.selected_task_for_test(cx), Some(7));
    });
}

#[gpui_kit::test]
fn mission_control_restores_legacy_tasks_tab(cx: &mut TestAppContext) {
    // Saved layouts name Mission Control by its Tasks keys, old and new.
    assert_eq!(
        RightPanelTab::from_serialized_str("tasks"),
        Some(RightPanelTab::Tasks)
    );
    assert_eq!(RightPanelTab::Tasks.as_serialized_str(), "tasks");
    let legacy = RightPanelTab::from_serialized_str(&format!("addon:{TASKS_ADDON_ID}"))
        .expect("legacy add-on tab");

    let dir = tempfile::TempDir::new().expect("tempdir");
    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([tasks_addon(&dir)]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(legacy, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(app.read(cx).layout().right_panel_tab, RightPanelTab::Tasks);
        let p = panel.read(cx);
        assert_eq!(p.mission_control_section(), MissionControlSection::Work);
        assert!(
            p.addon_mounted_for_test(TASKS_ADDON_ID),
            "Work shows the page"
        );
    });
    assert!(labelled(cx, window, "Work"), "Mission Control's sections");
}

#[gpui_kit::test]
fn mission_control_fleet_shows_sleeping_unavailable_and_station_less_instances(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(inventory_fleet());
            app.push_mission_control_fleet(cx);
            app.open_mission_control(MissionControlSection::Fleet, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let (fleet, _) = panel.read(cx).mission_control_fleet();
        let states: Vec<_> = fleet
            .instances()
            .map(|r| (r.instance_id, r.availability))
            .collect();
        assert_eq!(
            states,
            [
                (42, OrbitInstanceAvailability::Awake),
                (43, OrbitInstanceAvailability::Sleeping),
                (44, OrbitInstanceAvailability::Unavailable),
                (45, OrbitInstanceAvailability::NoStation),
            ]
        );
    });
    for title in [
        "Orbit / main",
        "Orbit / task-43",
        "Orbit / task-44",
        "Orbit / task-45",
        "beast",
        "mini",
    ] {
        assert!(labelled(cx, window, title), "Fleet shows {title}");
    }

    // A later Hub read that drops a highlighted record clears the highlight.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| panel.select_fleet_instance(45, cx));
        app.update(cx, |app, cx| {
            let mut fleet = inventory_fleet();
            fleet.inventory.retain(|r| r.instance_id != 45);
            app.set_fleet_for_test(fleet);
            app.push_mission_control_fleet(cx);
        });
    });
    cx.read(|cx| {
        let (fleet, selected) = panel.read(cx).mission_control_fleet();
        assert_eq!(selected, None);
        assert!(fleet.instance(45).is_none());
        assert_eq!(fleet.instances().count(), 3);
    });

    // Without a Hub read yet, Fleet says it is loading instead of claiming an empty fleet.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_mission_control_fleet(MissionControlFleet::default(), cx);
        });
    });
    assert!(labelled(cx, window, "Loading the Fleet…"));
}

#[gpui_kit::test]
fn mission_control_fleet_selection_never_wakes_or_connects(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    let events = Rc::new(Cell::new(0usize));
    let _sub = cx.update(|cx| {
        let events = Rc::clone(&events);
        cx.subscribe(&panel, move |_, _event, _| events.set(events.get() + 1))
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(inventory_fleet());
            app.push_mission_control_fleet(cx);
            app.open_mission_control(MissionControlSection::Fleet, cx);
        });
    });
    render_frames(cx, window);
    let sessions_before = cx.read(|cx| app.read(cx).orbit_session_ids_for_test());
    let fleet_before = cx.read(|cx| app.read(cx).fleet_for_test().clone());
    let events_before = events.get();

    for title in ["Orbit / task-43", "Orbit / task-44", "Orbit / task-45"] {
        click_row(cx, window, title, MouseButton::Left);
        render_frames(cx, window);
    }

    cx.read(|cx| {
        let (fleet, selected) = panel.read(cx).mission_control_fleet();
        assert_eq!(selected, Some(45), "the last click highlights its record");
        assert_eq!(
            fleet.instance(43).map(|r| r.availability),
            Some(OrbitInstanceAvailability::Sleeping),
            "the sleeping Instance stays asleep"
        );
        let app = app.read(cx);
        assert_eq!(
            app.fleet_for_test(),
            &fleet_before,
            "nothing changed the Hub record"
        );
        assert_eq!(
            app.orbit_session_ids_for_test(),
            sessions_before,
            "no session opened"
        );
        assert_eq!(app.layout().right_panel_tab, RightPanelTab::Tasks);
    });
    assert_eq!(
        events.get(),
        events_before,
        "Fleet selection asks the app for nothing: no connect, wake or navigation"
    );
    assert!(labelled(cx, window, "Orbit / task-45"));
}

#[test]
fn mission_control_palette_opens_fleet() {
    use crate::palette::filter::{PaletteAction, PaletteItems, PaletteRow, filter_items};
    let groups = filter_items(&PaletteItems::default(), ">fleet");
    let first = groups.first().and_then(|group| group.rows.first());
    assert!(
        matches!(first, Some(PaletteRow::Action(entry)) if entry.action == PaletteAction::OpenFleet),
        "{groups:?}"
    );
}

/// Posts `body` to the Tasks page's own loopback bridge as the page does
/// (`POST /conn/host-action`), from `origin`, and returns the HTTP status.
async fn post_to_tasks_bridge(bridge: &(String, String), origin: &str, body: &str) -> u16 {
    let (url, token) = bridge.clone();
    let (origin, body) = (origin.to_owned(), body.to_owned());
    conn_ui::RT
        .spawn(async move {
            reqwest::Client::new()
                .post(format!("{url}/conn/host-action"))
                .bearer_auth(token)
                .header("Origin", origin)
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
                .expect("bridge answer")
                .status()
                .as_u16()
        })
        .await
        .expect("request task")
}

/// Runs the app until `done` holds for the right panel, so the bridge's host action task delivers.
fn pump_until(
    cx: &mut TestAppContext,
    panel: &gpui_kit::Entity<crate::panels::RightPanel>,
    what: &str,
    done: impl Fn(&crate::panels::RightPanel) -> bool,
) {
    for _ in 0..500 {
        cx.run_until_parked();
        if cx.read(|cx| done(panel.read(cx))) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("timed out waiting until {what}");
}

/// The hosted Tasks page sends `openFleetInstance` through its real bridge: Mission Control shows
/// the native Fleet view with that Hub Instance selected, keeps the Work page and its task, and
/// never connects to, wakes or changes the Instance. Unknown ids wait for a Hub read that lists
/// them; invalid ids and foreign origins never reach the app.
#[gpui_kit::test]
async fn mission_control_open_fleet_instance_through_the_bridge_selects_it_in_fleet(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let dir = tempfile::TempDir::new().expect("tempdir");
    let (window, app) = mount_two_thread_app(cx);
    let panel = right_panel(cx, &app);
    let opened = Rc::new(Cell::new(0usize));
    let other_events = Rc::new(Cell::new(0usize));
    let _sub = cx.update(|cx| {
        let (opened, other_events) = (Rc::clone(&opened), Rc::clone(&other_events));
        cx.subscribe(&panel, move |_, event, _| match event {
            crate::panels::RightPanelEvent::ShowFleet => opened.set(opened.get() + 1),
            _ => other_events.set(other_events.get() + 1),
        })
    });
    cx.update(|cx| {
        panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([tasks_addon(&dir)]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_fleet_for_test(inventory_fleet());
            app.push_mission_control_fleet(cx);
            app.open_task_in_panel(99, cx);
        });
    });
    render_frames(cx, window);
    let host = cx
        .read(|cx| panel.read(cx).addon_host_for_test(TASKS_ADDON_ID))
        .expect("Work page mounted");
    let bridge = cx
        .read(|cx| host.read(cx).bridge_for_test())
        .expect("the Tasks page holds the bridge");
    let origin = bridge.0.clone();
    let sessions_before = cx.read(|cx| app.read(cx).orbit_session_ids_for_test());
    let fleet_before = cx.read(|cx| app.read(cx).fleet_for_test().clone());
    cx.read(|cx| {
        assert_eq!(
            panel.read(cx).mission_control_section(),
            MissionControlSection::Work
        );
    });
    let events_before = other_events.get();

    // A sleeping Instance: Fleet opens with it selected, and it stays asleep.
    let status = post_to_tasks_bridge(
        &bridge,
        &origin,
        r#"{"action":"openFleetInstance","instanceId":43}"#,
    )
    .await;
    assert_eq!(status, 200);
    pump_until(cx, &panel, "Fleet shows Instance 43", |p| {
        p.mission_control_fleet().1 == Some(43)
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.mission_control_section(), MissionControlSection::Fleet);
        assert_eq!(p.fleet_requested_instance(), None);
        assert_eq!(
            p.selected_task_for_test(cx),
            Some(99),
            "Work keeps its task"
        );
        let same = p
            .addon_host_for_test(TASKS_ADDON_ID)
            .expect("still mounted");
        assert_eq!(same.entity_id(), host.entity_id(), "the same Work page");
        assert!(!host.read(cx).is_visible(cx), "Fleet covers the Work page");
        assert_eq!(
            p.mission_control_fleet()
                .0
                .instance(43)
                .map(|r| r.availability),
            Some(OrbitInstanceAvailability::Sleeping)
        );
        let app = app.read(cx);
        assert_eq!(app.layout().right_panel_tab, RightPanelTab::Tasks);
        assert_eq!(app.fleet_for_test(), &fleet_before, "no Hub record changed");
        assert_eq!(
            app.orbit_session_ids_for_test(),
            sessions_before,
            "no session opened"
        );
    });
    assert_eq!(opened.get(), 1, "one navigation request");
    assert_eq!(
        other_events.get(),
        events_before,
        "nothing else asked of the app: no connect, wake or prompt"
    );
    assert!(labelled(cx, window, "Orbit / task-43"), "the selected row");

    // A Station-less Instance from another Node selects the same way.
    let status = post_to_tasks_bridge(
        &bridge,
        &origin,
        r#"{"action":"openFleetInstance","instanceId":45}"#,
    )
    .await;
    assert_eq!(status, 200);
    pump_until(cx, &panel, "Fleet shows Instance 45", |p| {
        p.mission_control_fleet().1 == Some(45)
    });

    // An id the inventory does not list: Fleet says so and selects nothing, until a Hub read
    // that lists it arrives. Navigation itself reads nothing from the Hub.
    let status = post_to_tasks_bridge(
        &bridge,
        &origin,
        r#"{"action":"openFleetInstance","instanceId":77}"#,
    )
    .await;
    assert_eq!(status, 200);
    pump_until(cx, &panel, "Fleet records the request for 77", |p| {
        p.fleet_requested_instance() == Some(77)
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.mission_control_fleet().1, None, "no stale highlight");
        assert_eq!(p.mission_control_section(), MissionControlSection::Fleet);
        assert_eq!(app.read(cx).fleet_for_test(), &fleet_before);
    });
    assert!(
        labelled(cx, window, "Instance #77 isn't in your Fleet."),
        "Fleet says the Instance is not listed"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let mut fleet = inventory_fleet();
            fleet.inventory.push(record(
                77,
                "task-77",
                Some("mini"),
                "active",
                Some(PowerState::Stopped),
                Some("env-77"),
                OrbitInstanceAvailability::Sleeping,
            ));
            app.set_fleet_for_test(fleet);
            app.push_mission_control_fleet(cx);
        });
    });
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(
            p.mission_control_fleet().1,
            Some(77),
            "the Hub read lists it"
        );
        assert_eq!(p.fleet_requested_instance(), None);
    });

    // Invalid ids and foreign origins are refused by the bridge and never reach Fleet.
    let refused = [
        (
            origin.as_str(),
            r#"{"action":"openFleetInstance","instanceId":0}"#,
            400,
        ),
        (
            origin.as_str(),
            r#"{"action":"openFleetInstance","instanceId":-4}"#,
            400,
        ),
        (
            origin.as_str(),
            r#"{"action":"openFleetInstance","instanceId":"43"}"#,
            400,
        ),
        (
            "http://127.0.0.1:9",
            r#"{"action":"openFleetInstance","instanceId":43}"#,
            403,
        ),
    ];
    for (from, body, expected) in refused {
        assert_eq!(
            post_to_tasks_bridge(&bridge, from, body).await,
            expected,
            "{body}"
        );
    }
    for _ in 0..10 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    cx.read(|cx| {
        assert_eq!(panel.read(cx).mission_control_fleet().1, Some(77));
    });
    assert_eq!(opened.get(), 3, "only the accepted requests navigated");

    // Before any Hub read, Fleet says it is still looking.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_mission_control_fleet(MissionControlFleet::default(), cx);
            panel.open_fleet_instance(43, cx);
        });
    });
    assert!(labelled(cx, window, "Looking for Instance #43…"));
}
