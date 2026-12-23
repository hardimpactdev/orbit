//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, firewall as fdb};

async fn node(name: &str, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, "10.0.0.5", &roles, Utc::now())
        .await
        .unwrap();
    for r in &roles {
        db::set_role(name, r, "active", Utc::now()).await.unwrap();
    }
}

async fn patch(state: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}"),
        Some(body),
    )
    .await
}

#[laravel::test(app = crate::app::testing)]
async fn managed_linux_address_cannot_be_changed_with_node_update(app: Application) {
    let state = state(&app).await;
    node("managed", &[]).await;
    db::access::set_address("managed", Some("10.44.0.5"))
        .await
        .unwrap();
    let (status, reply) = patch(&state, "managed", json!({"wireguard_ip": "10.44.0.6"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "node.wireguard_ip_managed");
    let (status, reply) = patch(&state, "managed", json!({"wireguard_ip": "10.44.0.5"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    assert_eq!(reply["data"]["wireguard_ip"], "10.44.0.5");
}

fn key(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

#[laravel::test(app = crate::app::testing)]
async fn an_operator_device_takes_a_platform_a_key_and_a_new_name(app: Application) {
    let state = state(&app).await;
    node("ipad", &[]).await;
    fdb::insert(
        &fdb::NewRule {
            node: "ipad",
            action: "allow",
            port: "8443",
            protocol: "tcp",
            source: "any",
            label: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(1), "name": "nicks-ipad"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["name"], "nicks-ipad");
    assert_eq!(res["data"]["platform"], "ipados");
    assert_eq!(res["data"]["wireguard_public_key"], key(1));
    // Every record keyed by the name follows it.
    assert!(db::get_node("ipad").await.unwrap().is_none());
    assert_eq!(fdb::list(Some("nicks-ipad")).await.unwrap().len(), 1);
    assert_eq!(db::tools::list("nicks-ipad").await.unwrap().len(), 1);
    let (status, _) = call(&state, Method::GET, "/api/v1/nodes/ipad", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A repeat of the same values writes nothing and says so.
    let (status, res) = patch(
        &state,
        "nicks-ipad",
        json!({"name": "nicks-ipad", "platform": "ipados", "wireguard_public_key": key(1)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
    let (_, res) = patch(&state, "nicks-ipad", json!({"platform": "macos"})).await;
    assert!(res.get("meta").is_none(), "{res}");
}

#[laravel::test(app = crate::app::testing)]
async fn only_an_unmanaged_node_takes_a_platform(app: Application) {
    let state = state(&app).await;
    node("web", &["app-dev"]).await;
    node("n1", &[]).await;
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    for name in ["web", "n1"] {
        let (status, res) = patch(&state, name, json!({"platform": "macos"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{name}: {res}");
        assert_eq!(res["error"]["code"], "node.platform_managed");
    }
    // Its own platform again is no change, so it is not refused.
    let (status, res) = patch(&state, "web", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
}

#[laravel::test(app = crate::app::testing)]
async fn update_validates_its_fields(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    node("n2", &[]).await;
    for body in [
        json!({}),
        json!({"lan_ip": "::1"}),
        json!({"lan_ip": "203.0.113.1"}),
        json!({"name": "bad name"}),
        json!({"name": 5}),
        json!({"name": "n2"}),
        json!({"platform": "windows"}),
        json!({"platform": "macos", "wireguard_public_key": "abc"}),
        json!({"platform": "macos", "wireguard_public_key": STANDARD.encode([1u8; 31])}),
        json!({"dns_server_override": 5}),
        json!({"dns_server_override": "not-an-ip"}),
        json!({"dns_server_override": "8.8.8.8"}),
    ] {
        let (status, res) = patch(&state, "n1", body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let (status, _) = patch(&state, "zz", json!({"platform": "linux"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_keeps_its_name_and_its_own_key(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.rename_managed");
    let (status, res) = patch(&state, "n1", json!({"wireguard_public_key": key(2)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_managed");
    assert!(db::get_node("n1").await.unwrap().is_some());
}

#[laravel::test(app = crate::app::testing)]
async fn a_managed_node_after_credential_rotation_keeps_its_name_and_platform(app: Application) {
    let state = state(&app).await;
    node("n1", &[]).await;
    let (nats_key, _) = crate::nats_auth::issue_node_key();
    db::set_nats_key("n1", &nats_key).await.unwrap();
    crate::presence::test_heartbeat("n1", Utc::now())
        .await
        .unwrap();
    let (status, _) = call(&state, Method::POST, "/api/v1/nodes/n1/credentials", None).await;
    assert_eq!(status, StatusCode::OK);
    let rotated = db::get_node("n1").await.unwrap().unwrap();
    assert!(rotated.seal_key.is_none());
    assert_eq!(rotated.version.as_deref(), Some("0.1.0"));

    for (body, code) in [
        (json!({"platform": "macos"}), "node.platform_managed"),
        (json!({"name": "n9"}), "node.rename_managed"),
    ] {
        let (status, res) = patch(&state, "n1", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], code);
    }
    let current = db::get_node("n1").await.unwrap().unwrap();
    assert_eq!(current.nats_key, rotated.nats_key);
    assert_eq!(current.platform, "linux");
    assert!(db::get_node("n9").await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn a_wireguard_key_is_unique_and_never_the_hubs(app: Application) {
    let state = state(&app).await;
    node("hub", &["vpn"]).await;
    node("mac", &[]).await;
    node("ipad", &[]).await;
    db::node_settings::set_wireguard_key("hub", &key(9))
        .await
        .unwrap();
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(9)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
    let (status, res) = patch(
        &state,
        "mac",
        json!({"platform": "macos", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = patch(
        &state,
        "ipad",
        json!({"platform": "ipados", "wireguard_public_key": key(3)}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_taken");
    // Nothing of a refused request is written.
    assert_eq!(
        db::get_node("ipad").await.unwrap().unwrap().platform,
        "linux"
    );
    db::node_settings::set_platform("hub", "macos")
        .await
        .unwrap();
    let (status, res) = patch(&state, "hub", json!({"wireguard_public_key": key(4)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_hub");
}

#[laravel::test(app = crate::app::testing)]
async fn node_settings_patch_persists_validates_and_guards_active_app_dev(app: Application) {
    let state = state(&app).await;
    node("beast", &[]).await;

    // Setting Beast's role settings succeeds before app-dev is added.
    let (status, res) = patch(
        &state,
        "beast",
        json!({
            "settings": {
                "caddy_http_port": 8480,
                "caddy_https_port": 8444,
                "instance_project": "alt-instances",
                "instance_pool": "alt-instances",
                "zfs_parent_dataset": "fast",
                "zfs_arc_max": 16_466_888_192_u64,
                "release_pool_size": 5_368_709_120_u64,
                "mailpit_smtp_port": 1125,
                "mailpit_ui_port": 8125
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8480);
    assert_eq!(res["data"]["settings"]["caddy_https_port"], 8444);
    assert_eq!(res["data"]["settings"]["instance_project"], "alt-instances");
    assert_eq!(res["data"]["settings"]["zfs_parent_dataset"], "fast");
    assert_eq!(res["data"]["settings"]["zfs_arc_max"], 16_466_888_192_u64);
    assert_eq!(
        res["data"]["settings"]["release_pool_size"],
        5_368_709_120_u64
    );

    // Repeating the same values reports unchanged.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8480}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");

    // Invalid fields are refused with 422.
    for bad in [
        json!({"settings": {"unknown_key": 1}}),
        json!({"settings": {"caddy_http_port": 8444}}),
        json!({"settings": {"instance_project": "default"}}),
        json!({"settings": {"zfs_parent_dataset": "/fast"}}),
        json!({"settings": {"zfs_arc_max": 100}}),
        json!({"settings": {"release_pool_size": 512 * 1024 * 1024_u64}}),
    ] {
        let (status, res) = patch(&state, "beast", bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
    }

    // Once app-dev is active, changing project/pool/zfs_parent_dataset refuses with 409 node.role_active.
    db::set_role("beast", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    for locked in [
        json!({"settings": {"instance_project": "other-instances"}}),
        json!({"settings": {"instance_pool": "other-pool"}}),
        json!({"settings": {"zfs_parent_dataset": "tank"}}),
    ] {
        let (status, res) = patch(&state, "beast", locked.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{locked}: {res}");
        assert_eq!(res["error"]["code"], "node.role_active");
    }

    // Live-tunable settings (Caddy ports, ZFS ARC cap, release_pool_size, null to clear) still update while app-dev is active.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8481, "zfs_arc_max": null, "release_pool_size": 1_073_741_824_u64}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8481);
    assert!(res["data"]["settings"].get("zfs_arc_max").is_none());
    assert_eq!(
        res["data"]["settings"]["release_pool_size"],
        1_073_741_824_u64
    );
}

/// `nested_fleet` turns on while app-dev is active, and is refused off until app-dev goes.
#[laravel::test(app = crate::app::testing)]
async fn max_concurrent_vms_is_one_or_two_on_a_macos_node_and_defaults_to_two(app: Application) {
    let state = state(&app).await;
    node("nick", &[]).await;
    node("beast", &["app-dev"]).await;
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();
    let cap = |node: &'static str, value: Value| {
        let state = &state;
        async move {
            call(
                state,
                Method::PATCH,
                &format!("/api/v1/nodes/{node}/settings"),
                Some(json!({"max_concurrent_vms": value})),
            )
            .await
        }
    };

    // Unset, a macOS node uses two; one and two are stored, and the setting needs no converge to take effect.
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/nick", None).await;
    assert_eq!(shown["data"]["settings"].get("max_concurrent_vms"), None);
    for value in [1, 2] {
        let (status, res) = cap("nick", json!(value)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["settings"]["max_concurrent_vms"], value);
    }
    let (status, res) = cap("nick", json!(2)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["skipped"], "node.unchanged");
    let (status, res) = cap("nick", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"].get("max_concurrent_vms"), None);

    // Anything else, and any value on a node that is not macOS, is a validation failure that changes nothing.
    for bad in [
        json!(0),
        json!(3),
        json!(-1),
        json!(1.5),
        json!("2"),
        json!(true),
    ] {
        let (status, res) = cap("nick", bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{bad}");
    }
    let (status, res) = cap("beast", json!(1)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    let (_, shown) = call(&state, Method::GET, "/api/v1/nodes/nick", None).await;
    assert_eq!(shown["data"]["settings"].get("max_concurrent_vms"), None);
}

#[laravel::test(app = crate::app::testing)]
async fn nested_fleet_turns_on_with_app_dev_and_stays_on_while_it_is_active(app: Application) {
    let state = state(&app).await;
    node("beast", &["app-dev"]).await;
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"nested_fleet": "yes"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"nested_fleet_source": "default/orbit-base"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = patch(&state, "beast", json!({"settings": {"nested_fleet": true, "nested_fleet_source": "orbit-instances-nested/orbit-base"}})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["nested_fleet"], true);
    assert_eq!(
        res["data"]["settings"]["nested_fleet_source"],
        "orbit-instances-nested/orbit-base"
    );
    for off in [json!(false), Value::Null] {
        let (status, res) =
            patch(&state, "beast", json!({"settings": {"nested_fleet": off}})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "node.role_active");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn nested_memory_cap_is_a_nullable_node_setting(app: Application) {
    let state = state(&app).await;
    node("sabre", &["app-dev"]).await;
    let cap = async |value: Value| {
        call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/sabre/settings",
            Some(json!({"nested_memory_cap_gib":value})),
        )
        .await
    };
    let (status, body) = cap(json!(10)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["settings"]["nested_memory_cap_gib"], 10);
    for value in [
        json!(0),
        json!(-1),
        json!(10.5),
        json!(1025),
        json!("10GiB"),
        json!(true),
    ] {
        let (status, body) = cap(value).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "validation.failed");
    }
    let (_, body) = patch(&state, "sabre", json!({"settings":{"nested_fleet":true}})).await;
    assert_eq!(body["data"]["settings"]["nested_memory_cap_gib"], 10);
    let (status, body) = cap(Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["data"]["settings"]
            .get("nested_memory_cap_gib")
            .is_none()
    );
    assert_eq!(body["data"]["settings"]["nested_fleet"], true);
}

#[laravel::test(app = crate::app::testing)]
async fn converge_plan_detects_changed_role_settings(app: Application) {
    let _ = app;
    let rs = orbit_proto::RoleSettings {
        caddy_http_port: Some(8480),
        ..Default::default()
    };
    let desired = crate::converge::Desired {
        roles: vec!["app-dev".into()],
        tools: vec![],
        role_settings: rs.digest(),
        pki: None,
        runtimes: None,
        station: None,
        fleet_root_ca: None,
        transport_ports: None,
        agent_roles: Default::default(),
    };
    let mut observed = orbit_proto::state::NodeState {
        apt_auto_upgrades_disabled: None,
        fleet_root_ca_sha256: None,
        reboot_required: false,
        kernel: None,
        time: None,
        dns: None,
        wireguard_peer: None,
        wireguard: None,
        broker: None,
        dns_resolution: None,
        instance_power: Default::default(),
        remote_control: None,
        device_platforms: None,
        vm_observations: Default::default(),
        vm_templates: Vec::new(),
        lan_addresses: Vec::new(),
        agent: None,
        boot_id: None,
        seq: 0,
        extra_capabilities: Vec::new(),
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: Default::default(),
        node: "beast".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        roles: std::collections::BTreeMap::from([(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "a".into(),
                applied: Some("a".into()),
                drift: vec![],
            },
        )]),
        tools: std::collections::BTreeMap::new(),
        settings: "s".into(),
        reserved: std::collections::BTreeMap::new(),
        role_settings: None,
        pki: None,
        runtimes: None,
        station: None,
        station_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };
    // Observed node has not yet applied the new role settings -> converge plans app-dev.
    let p = crate::converge::plan(&desired, Some(&observed), None, false);
    assert_eq!(p.roles, vec!["app-dev"]);
    // Once observed reports the matching digest -> unchanged.
    observed.role_settings = Some(rs.digest());
    let p = crate::converge::plan(&desired, Some(&observed), None, false);
    assert!(p.roles.is_empty());
    assert_eq!(p.unchanged, vec!["role:app-dev"]);
}

#[laravel::test(app = crate::app::testing)]
async fn lan_address_can_be_set_read_and_cleared(app: Application) {
    let state = state(&app).await;
    node("local", &[]).await;
    let (status, res) = patch(&state, "local", json!({"lan_ip": "192.168.6.10"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["lan_ip"], "192.168.6.10");
    assert_eq!(
        db::get_node("local")
            .await
            .unwrap()
            .unwrap()
            .lan_ip
            .as_deref(),
        Some("192.168.6.10")
    );
    let (status, res) = patch(&state, "local", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["data"]["lan_ip"].is_null());
}

#[laravel::test(app = crate::app::testing)]
async fn node_add_and_show_round_trip_an_explicit_lan_ip(app: Application) {
    let state = state(&app).await;
    let (status, added) = call(
        &state,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({
            "name": "local-lan-operator", "wireguard_ip": "10.44.0.200", "agent": false,
            "lan_ip": "192.168.6.10"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    let (status, shown) = call(
        &state,
        Method::GET,
        "/api/v1/nodes/local-lan-operator",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["lan_ip"], "192.168.6.10");
}

#[laravel::test(app = crate::app::testing)]
async fn doctor_and_node_status_report_the_latest_reboot_flag(app: Application) {
    let test = state(&app).await;
    node("beast", &[]).await;
    let observed = orbit_proto::state::NodeState {
        apt_auto_upgrades_disabled: None,
        fleet_root_ca_sha256: None,
        reboot_required: true,
        kernel: None,
        time: None,
        dns: None,
        wireguard_peer: None,
        wireguard: None,
        broker: None,
        dns_resolution: None,
        instance_power: Default::default(),
        remote_control: None,
        device_platforms: None,
        vm_observations: Default::default(),
        vm_templates: Vec::new(),
        lan_addresses: Vec::new(),
        agent: None,
        boot_id: None,
        seq: 0,
        extra_capabilities: Vec::new(),
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: Default::default(),
        node: "beast".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        roles: std::collections::BTreeMap::from([(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "a".into(),
                applied: Some("a".into()),
                drift: vec![],
            },
        )]),
        tools: std::collections::BTreeMap::new(),
        settings: "s".into(),
        reserved: std::collections::BTreeMap::new(),
        role_settings: None,
        pki: None,
        runtimes: None,
        station: None,
        station_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };

    let gateway = app.resolve::<crate::AppState>().await;
    for flag in [true, false] {
        let mut report = observed.clone();
        report.reboot_required = flag;
        gateway.node_states.record(report, Utc::now());
        for path in ["/api/v1/nodes/beast", "/api/v1/nodes/beast/doctor"] {
            let (status, reply) = call(&test, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            assert_eq!(reply["data"]["reboot_required"], flag);
            assert_eq!(reply["data"].get("kernel"), Some(&Value::Null));
            // No live presence heartbeat: the fresh report's network health is unknown, not failing.
            for signal in ["wireguard", "broker"] {
                assert_eq!(reply["data"][signal]["status"], "unknown", "{reply}");
                assert_eq!(reply["data"][signal]["reason"], "offline", "{reply}");
            }
            assert_eq!(
                reply["data"]["broker"]["configured_target"],
                crate::converge::broker_target(gateway.broker.agent_url()).unwrap()
            );
        }
    }

    // A cached Linux report cannot describe an operator or a Mac using the same node name.
    let mut report = observed;
    report.kernel = Some(orbit_proto::state::KernelObservation {
        running_release: Some("6.8.0-85-generic".into()),
        ..Default::default()
    });
    gateway.node_states.record(report, Utc::now());
    for (platform, agent) in [("macos", 1), ("linux", 0)] {
        db::sql("UPDATE nodes SET platform = ?1, agent = ?2 WHERE name = 'beast'")
            .unwrap()
            .bind(platform)
            .bind(agent)
            .statement()
            .await
            .unwrap();
        let (status, reply) = call(&test, Method::GET, "/api/v1/nodes/beast", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"].get("kernel"), Some(&Value::Null));
        if agent == 0 {
            assert_eq!(reply["data"]["broker"]["reason"], "agentless", "{reply}");
            assert_eq!(reply["data"]["wireguard"]["reason"], "agentless", "{reply}");
        }
    }
}

#[laravel::test(app = crate::app::testing)]
async fn varnish_role_settings_validate_update_and_clear(app: Application) {
    let s = state(&app).await;
    node("edge", &["ingress"]).await;

    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({
            "varnish_port": 16181,
            "varnish_admin_port": 16182,
            "varnish_origin_port": 16183,
            "varnish_memory_mb": 256,
            "varnish_ignore_cookies": ["_ga", "_ga_*", "cookie.consent"],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["varnish_port"], 16181);
    assert_eq!(reply["data"]["settings"]["varnish_admin_port"], 16182);
    assert_eq!(reply["data"]["settings"]["varnish_origin_port"], 16183);
    assert_eq!(reply["data"]["settings"]["varnish_memory_mb"], 256);
    assert_eq!(
        reply["data"]["settings"]["varnish_ignore_cookies"],
        json!(["_ga", "_ga_*", "cookie.consent"])
    );

    // Explicit empty array is allowed (strictly pass on any Cookie header).
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({"varnish_ignore_cookies": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["data"]["settings"]["varnish_ignore_cookies"],
        json!([])
    );

    // Colliding Varnish ports, out-of-range memory, and invalid cookie patterns are rejected with 422.
    for bad in [
        json!({"varnish_port": 16182}),
        json!({"varnish_origin_port": 16181}),
        json!({"varnish_memory_mb": 8}),
        json!({"varnish_memory_mb": 8192}),
        json!({"varnish_ignore_cookies": ["*"]}),
        json!({"varnish_ignore_cookies": ["bad;cookie"]}),
        json!({"varnish_ignore_cookies": [123]}),
        json!({"varnish_ignore_cookies": "not-an-array"}),
    ] {
        let (st, reply) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/edge/settings",
            Some(bad.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
    }

    // Passing null clears the overrides back to defaults.
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/edge/settings",
        Some(json!({
            "varnish_port": null,
            "varnish_admin_port": null,
            "varnish_origin_port": null,
            "varnish_memory_mb": null,
            "varnish_ignore_cookies": null,
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"], json!({}));
}

#[laravel::test(app = crate::app::testing)]
async fn linux_task_node_settings_validate_persist_clear_and_keep_zero_drift(app: Application) {
    let s = state(&app).await;
    node("dev-linux", &["app-dev"]).await;
    node("nick-mac", &[]).await;
    node("nick-ipad", &[]).await;
    db::node_settings::set_platform("nick-mac", "macos")
        .await
        .unwrap();
    db::node_settings::set_platform("nick-ipad", "ipados")
        .await
        .unwrap();

    let patch_settings = |name: &'static str, body: Value| {
        let s = &s;
        async move {
            call(
                s,
                Method::PATCH,
                &format!("/api/v1/nodes/{name}/settings"),
                Some(body),
            )
            .await
        }
    };

    // Initial readback has neither field set.
    let (st, shown) = call(&s, Method::GET, "/api/v1/nodes/dev-linux", None).await;
    assert_eq!(st, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["settings"].get("task_instances"), None);
    assert_eq!(shown["data"]["settings"].get("task_slots"), None);

    // Partial updates set task_instances and task_slots independently on Linux via both endpoints.
    let (st, reply) = patch_settings("dev-linux", json!({"task_instances": true})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"].get("task_slots"), None);

    let (st, reply) = patch(&s, "dev-linux", json!({"settings": {"task_slots": 6}})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"]["task_slots"], 6);

    // Boundary values 1 and 64 are valid, and repeating the same value reports node.unchanged.
    for slots in [1, 64] {
        let (st, reply) = patch_settings("dev-linux", json!({"task_slots": slots})).await;
        assert_eq!(st, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["settings"]["task_slots"], slots);
    }
    let (st, reply) = patch_settings("dev-linux", json!({"task_slots": 64})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");

    // Invalid bounds and wrong JSON types are refused with 422 without mutating stored settings.
    for bad in [
        json!({"task_slots": 0}),
        json!({"task_slots": 65}),
        json!({"task_slots": 70000}),
        json!({"task_slots": -1}),
        json!({"task_slots": 2.5}),
        json!({"task_slots": "4"}),
        json!({"task_slots": true}),
        json!({"task_slots": []}),
        json!({"task_instances": "true"}),
        json!({"task_instances": 1}),
        json!({"task_instances": {}}),
    ] {
        let (st, reply) = patch_settings("dev-linux", bad.clone()).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed", "{bad}");
    }
    let stored = db::get_node("dev-linux").await.unwrap().unwrap();
    assert_eq!(stored.settings.task_instances, Some(true));
    assert_eq!(stored.settings.task_slots, Some(64));

    // RoleSettings::digest() and converge::plan show zero drift when task_instances/task_slots are set.
    assert_eq!(
        stored.settings.digest(),
        orbit_proto::RoleSettings::default().digest()
    );
    let desired = crate::converge::Desired {
        roles: vec!["app-dev".into()],
        tools: vec![],
        role_settings: stored.settings.digest(),
        pki: None,
        runtimes: None,
        station: None,
        fleet_root_ca: None,
        transport_ports: None,
        agent_roles: Default::default(),
    };
    let observed = orbit_proto::state::NodeState {
        apt_auto_upgrades_disabled: None,
        fleet_root_ca_sha256: None,
        reboot_required: false,
        kernel: None,
        time: None,
        dns: None,
        wireguard_peer: None,
        wireguard: None,
        broker: None,
        dns_resolution: None,
        instance_power: Default::default(),
        remote_control: None,
        device_platforms: None,
        vm_observations: Default::default(),
        vm_templates: Vec::new(),
        lan_addresses: Vec::new(),
        agent: None,
        boot_id: None,
        seq: 0,
        extra_capabilities: Vec::new(),
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: Default::default(),
        node: "dev-linux".into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        roles: std::collections::BTreeMap::from([(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "a".into(),
                applied: Some("a".into()),
                drift: vec![],
            },
        )]),
        tools: std::collections::BTreeMap::new(),
        settings: "s".into(),
        reserved: std::collections::BTreeMap::new(),
        role_settings: Some(orbit_proto::RoleSettings::default().digest()),
        pki: None,
        runtimes: None,
        station: None,
        station_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
    };
    let plan = crate::converge::plan(&desired, Some(&observed), None, false);
    assert!(
        plan.roles.is_empty(),
        "expected no converge drift: {plan:?}"
    );

    // Clearing one field with null leaves the other intact.
    let (st, reply) = patch_settings("dev-linux", json!({"task_slots": null})).await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], true);
    assert_eq!(reply["data"]["settings"].get("task_slots"), None);

    for value in [json!(-1001), json!(1001), json!(0.5), json!("1")] {
        assert_eq!(
            patch_settings("nick-mac", json!({"task_priority":value}))
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for value in [json!(true), json!(false), Value::Null] {
        let (st, reply) = patch_settings(
            "nick-mac",
            json!({"task_instances":value,"task_priority":-1000}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["settings"]["task_instances"], value);
        assert_eq!(reply["data"]["settings"]["task_priority"], -1000);
    }
    for platform_node in ["nick-mac", "nick-ipad"] {
        for body in [
            json!({"task_instances": true}),
            json!({"task_instances": false}),
            json!({"task_slots": 4}),
        ] {
            if platform_node == "nick-mac" && body.get("task_instances").is_some() {
                continue;
            }
            let (st, reply) = patch_settings(platform_node, body.clone()).await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} settings {body}: {reply}"
            );
            assert_eq!(reply["error"]["code"], "validation.failed");

            let (st, reply) = patch(&s, platform_node, json!({"settings": body})).await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} update {body}: {reply}"
            );
            assert_eq!(reply["error"]["code"], "validation.failed");

            let (st, reply) = call(
                &s,
                Method::POST,
                &format!("/api/v1/nodes/{platform_node}/roles"),
                Some(json!({"role": "app-dev", "settings": body})),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{platform_node} role:add {body}: {reply}"
            );
        }
        let unchanged = db::get_node(platform_node).await.unwrap().unwrap();
        assert_eq!(unchanged.settings.task_instances, None);
        assert_eq!(unchanged.settings.task_slots, None);
    }

    // Switching an unmanaged Linux node to macOS in the same PATCH refuses non-null Linux task settings.
    node("unmanaged", &[]).await;
    let (st, reply) = patch(
        &s,
        "unmanaged",
        json!({"platform": "macos", "settings": {"task_slots": 2}}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["error"]["code"], "validation.failed");
    assert_eq!(
        db::get_node("unmanaged").await.unwrap().unwrap().platform,
        "linux"
    );

    // Null clears are ALWAYS allowed on non-Linux nodes (even clearing pre-existing stored values).
    for platform_node in ["nick-mac", "nick-ipad"] {
        let seeded = orbit_proto::RoleSettings {
            task_instances: Some(true),
            task_slots: Some(4),
            ..Default::default()
        };
        db::node_settings::set_settings(platform_node, &seeded)
            .await
            .unwrap();
        let (st, reply) = patch_settings(
            platform_node,
            json!({"task_instances": null, "task_slots": null}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{platform_node}: {reply}");
        assert_eq!(reply["data"]["settings"].get("task_instances"), None);
        assert_eq!(reply["data"]["settings"].get("task_slots"), None);
    }

    // Role patches follow the same platform rules as settings updates.
    let mac = db::get_node("nick-mac").await.unwrap().unwrap();
    let err =
        super::apply_settings_patch(&mac, &mac.platform, &json!({"task_slots":2})).unwrap_err();
    assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    for enabled in [true, false] {
        let next =
            super::apply_settings_patch(&mac, &mac.platform, &json!({"task_instances":enabled}))
                .unwrap();
        assert_eq!(next.task_instances, Some(enabled));
    }
    let cleared = super::apply_settings_patch(
        &mac,
        &mac.platform,
        &json!({"task_instances": null, "task_slots": null}),
    )
    .unwrap();
    assert_eq!(cleared.task_instances, None);
    assert_eq!(cleared.task_slots, None);

    // node:role:add on Linux validates task_slots and max_concurrent_vms without mutating settings on failure.
    node("fresh-linux", &[]).await;
    for bad in [json!({"task_slots": 0}), json!({"max_concurrent_vms": 1})] {
        let (st, reply) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/fresh-linux/roles",
            Some(json!({"role": "app-dev", "settings": bad})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed");
    }
    let untouched = db::get_node("fresh-linux").await.unwrap().unwrap();
    assert_eq!(untouched.settings, orbit_proto::RoleSettings::default());
}

#[laravel::test(app = crate::app::testing)]
async fn lowering_task_slots_or_disabling_task_instances_preserves_existing_instances(
    app: Application,
) {
    let s = state(&app).await;
    node("dev-linux", &["app-dev"]).await;
    let now = Utc::now();
    let project = db::projects::insert_project(
        &db::projects::ProjectFields {
            name: "Demo".into(),
            slug: "demo".into(),
            code: "DEMO".into(),
            kind: "laravel".into(),
            repository_url: None,
            repository_identity: None,
            source_access: "none".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::Mailpit,
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .unwrap();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project.id,
            node: "dev-linux".into(),
            worker_node: None,
            name: "feat-keep".into(),
            branch: Some("feat-keep".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_status(instance.id, db::instances::status::ACTIVE, now)
        .await
        .unwrap();
    db::instances::set_power(instance.id, db::instances::power::AWAKE, now)
        .await
        .unwrap();

    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev-linux/settings",
        Some(json!({"task_instances": true, "task_slots": 4})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");

    // Lowering task_slots below the running count and disabling task_instances leaves existing instances untouched.
    let (st, reply) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/dev-linux/settings",
        Some(json!({"task_instances": false, "task_slots": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["settings"]["task_instances"], false);
    assert_eq!(reply["data"]["settings"]["task_slots"], 1);

    let kept = db::instances::get(instance.id).await.unwrap().unwrap();
    assert_eq!(kept.status, db::instances::status::ACTIVE);
    assert_eq!(kept.power, db::instances::power::AWAKE);
    assert!(
        db::list_operations(
            &db::OperationFilter {
                node: Some("dev-linux"),
                ..Default::default()
            },
            20,
        )
        .await
        .unwrap()
        .is_empty(),
        "changing task_instances/task_slots must not start any Operation"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn node_list_and_show_expose_live_task_slots_used(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    for (name, ip, slots) in [("beast", "10.44.0.5", 3_u16), ("sabre", "10.44.0.6", 2_u16)] {
        db::insert_node(name, ip, &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role(name, "app-dev", "active", now).await.unwrap();
        let settings = orbit_proto::RoleSettings {
            task_instances: Some(true),
            task_slots: Some(slots),
            ..orbit_proto::RoleSettings::default()
        };
        db::node_settings::set_settings(name, &settings)
            .await
            .unwrap();
    }
    let project = db::projects::insert_project(
        &db::projects::ProjectFields {
            name: "Shop".into(),
            slug: "shop".into(),
            code: "SHP".into(),
            kind: "laravel-app".into(),
            repository_url: Some("https://github.com/a/shop".into()),
            repository_identity: Some("github.com/a/shop".into()),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: Some("public".into()),
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::Mailpit,
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .unwrap();

    let add_instance = |node: &str, name: &str, source: Option<i64>, restricted: bool| {
        let project_id = project.id;
        let node = node.to_owned();
        let name = name.to_owned();
        async move {
            let i = db::instances::insert(
                &db::instances::NewInstance {
                    project_id,
                    node,
                    worker_node: None,
                    name: name.clone(),
                    branch: Some(name),
                    root: None,
                    domain: None,
                    source_instance_id: source,
                    environment: Default::default(),
                },
                now,
            )
            .await
            .unwrap();
            if restricted {
                db::instances::restrict_guest(i.id).await.unwrap();
            }
            db::instances::set_status(i.id, db::instances::status::ACTIVE, now)
                .await
                .unwrap();
            i.id
        }
    };

    let def = add_instance("beast", "default", None, false).await;
    // Feature Instance on beast must never count.
    let _feat = add_instance("beast", "feat-1", Some(def), false).await;
    // 2 awake task copies + 1 asleep task copy on beast -> task_slots_used == 2.
    let t1 = add_instance("beast", "task-1", Some(def), true).await;
    let _t2 = add_instance("beast", "task-2", Some(def), true).await;
    let t_asleep = add_instance("beast", "task-3", Some(def), true).await;
    db::instances::set_power(t_asleep, db::instances::power::ASLEEP, now)
        .await
        .unwrap();
    // 1 awake task copy on sabre -> task_slots_used == 1.
    let _s1 = add_instance("sabre", "task-4", Some(def), true).await;

    let (st, show_beast) = call(&s, Method::GET, "/api/v1/nodes/beast", None).await;
    assert_eq!(st, StatusCode::OK, "{show_beast}");
    assert_eq!(show_beast["data"]["settings"]["task_slots"], 3);
    assert_eq!(show_beast["data"]["task_slots_used"], 2);

    let (st, list_body) = call(&s, Method::GET, "/api/v1/nodes", None).await;
    assert_eq!(st, StatusCode::OK, "{list_body}");
    let nodes = list_body["data"].as_array().unwrap();
    let beast = nodes.iter().find(|n| n["name"] == "beast").unwrap();
    let sabre = nodes.iter().find(|n| n["name"] == "sabre").unwrap();
    assert_eq!(beast["task_slots_used"], 2);
    assert_eq!(sabre["task_slots_used"], 1);

    // Sleeping a task copy on beast decrements task_slots_used immediately.
    db::instances::set_power(t1, db::instances::power::ASLEEP, now)
        .await
        .unwrap();
    let (st, show_beast) = call(&s, Method::GET, "/api/v1/nodes/beast", None).await;
    assert_eq!(st, StatusCode::OK, "{show_beast}");
    assert_eq!(show_beast["data"]["task_slots_used"], 1);
}

#[laravel::test(app = crate::app::testing)]
async fn remote_control_is_mac_only_and_requires_gateway_authority(app: Application) {
    use orbit_gateway_test_support::GatewayRequests;
    let state = state(&app).await;
    node("linux", &[]).await;
    let now = Utc::now();
    for (name, ip) in [("mini", "10.44.0.9"), ("viewer", "10.44.0.10")] {
        db::access::insert_operator_node(name, ip, "macos", now)
            .await
            .unwrap();
    }
    db::access::add_grant("viewer", "mini", now).await.unwrap();
    let setting = json!({"remote_control":true});
    for (path, body) in [
        ("/api/v1/nodes/mini/settings", setting.clone()),
        ("/api/v1/nodes/mini", json!({"settings":setting})),
    ] {
        let reply = app
            .request(Method::PATCH, path)
            .with_ip([10, 44, 0, 10])
            .json(body)
            .await;
        assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    }
    let (status, _) = patch(&state, "linux", json!({"settings":setting})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let initial = db::get_node("mini").await.unwrap().unwrap().settings;
    assert_eq!(initial.remote_control, None);
    for enabled in [true, false] {
        let (status, reply) = call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/mini/settings",
            Some(json!({"remote_control":enabled})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"]["settings"]["remote_control"], enabled);
        let saved = db::get_node("mini").await.unwrap().unwrap().settings;
        assert_eq!(saved.remote_control, Some(enabled));
        let mut toggled = saved.clone();
        toggled.remote_control = Some(!enabled);
        assert_ne!(saved.digest(), toggled.digest());
    }
    for (value, enabled) in [
        (json!(true), true),
        (json!(null), false),
        (json!(true), true),
    ] {
        let (status, reply) =
            patch(&state, "mini", json!({"settings":{"remote_control":value}})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["data"]["settings"]["remote_control"], enabled);
    }
    let (status, reply) = patch(&state, "mini", json!({"platform":"ipados"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reply["data"]["settings"].get("remote_control").is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn remote_control_node_list_shows_the_last_host_report(app: Application) {
    let state = state(&app).await;
    let now = Utc::now();
    db::access::insert_operator_node("mini", "10.44.0.9", "macos", now)
        .await
        .unwrap();
    for status in [
        None,
        Some("ready"),
        Some("needs_permissions"),
        Some("not_running"),
    ] {
        if let Some(value) = status {
            let report = serde_json::from_value(json!({
                "node":"mini", "observed_at":now, "roles":{}, "tools":{}, "settings":"",
                "reboot_required":false, "remote_control":value
            }))
            .unwrap();
            assert!(state.node_states.record(report, now));
        }
        let (code, reply) = call(&state, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(code, StatusCode::OK);
        let mac = reply["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "mini")
            .unwrap();
        assert_eq!(mac["settings"]["remote_control"], false);
        assert_eq!(mac.get("remote_control"), status.map(|v| json!(v)).as_ref());
    }
}

#[laravel::test(app = crate::app::testing)]
async fn devices_settings_require_gateway_and_preserve_independent_switches(app: Application) {
    use orbit_gateway_test_support::GatewayRequests;
    let state = state(&app).await;
    node("linux", &[]).await;
    node("mini", &[]).await;
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    let now = Utc::now();
    db::access::insert_operator_node("viewer", "10.44.0.10", "macos", now)
        .await
        .unwrap();
    db::access::add_grant("viewer", "mini", now).await.unwrap();
    let path = "/api/v1/nodes/mini/settings";
    for key in ["devices", "devices_allow_agents"] {
        let body = json!({key:true});
        for (route, data) in [
            (path, body.clone()),
            ("/api/v1/nodes/mini", json!({"settings":body})),
        ] {
            let reply = app
                .request(Method::PATCH, route)
                .with_ip([10, 44, 0, 10])
                .json(data)
                .await;
            assert_eq!(reply.status(), StatusCode::FORBIDDEN);
        }
        let (status, _) = patch(&state, "linux", json!({"settings":body})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let old = db::get_node("mini").await.unwrap().unwrap().settings;
    assert!(!old.has_mac_sharing_settings());
    let mut digest = old.digest();
    for (body, screen, devices, agents) in [
        (json!({"devices":true}), false, true, false),
        (json!({"devices_allow_agents":true}), false, true, true),
        (json!({"devices_allow_agents":false}), false, true, false),
        (
            json!({"devices":null,"remote_control":true}),
            true,
            false,
            false,
        ),
    ] {
        let (status, reply) = call(&state, Method::PATCH, path, Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let switches = &reply["data"]["settings"];
        assert_eq!(switches["remote_control"], screen);
        assert_eq!(switches["devices"], devices);
        assert_eq!(switches["devices_allow_agents"], agents);
        let saved = db::get_node("mini").await.unwrap().unwrap().settings;
        assert_ne!(saved.digest(), digest);
        digest = saved.digest();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn devices_node_list_uses_presence_over_saved_readiness(app: Application) {
    let state = state(&app).await;
    node("mini", &[]).await;
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    let now = Utc::now();
    let (_, reply) = call(&state, Method::GET, "/api/v1/nodes/mini", None).await;
    assert_eq!(reply["data"]["settings"]["devices"], false);
    assert_eq!(reply["data"]["settings"]["devices_allow_agents"], false);
    patch(&state, "mini", json!({"settings":{"devices":true}})).await;
    state.presence.test_heartbeat("mini", now).await.unwrap();
    let report = serde_json::from_value(json!({
        "node":"mini","observed_at":now,"roles":{},"tools":{},"settings":"","reboot_required":false,
        "device_platforms":{"ios":"ready","android":"android_sdk_missing"}
    }))
    .unwrap();
    assert!(state.node_states.record(report, now));
    for (ios, android) in [("ready", "android_sdk_missing"), ("offline", "offline")] {
        let (code, reply) = call(&state, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(code, StatusCode::OK);
        let mac = reply["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "mini")
            .unwrap();
        assert_eq!(
            mac["device_platforms"],
            json!({"ios":ios,"android":android})
        );
        crate::presence::test_go_offline(&state, "mini", now).await;
    }
}

fn with_mac_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = with_mac_agent)]
async fn devices_patch_automatically_sends_setup_and_explicit_disable(app: Application) {
    let state = state(&app).await;
    node("mini", &[]).await;
    db::node_settings::set_platform("mini", "macos")
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("mini", &agent.seal_key("mini"))
        .await
        .unwrap();
    state
        .presence
        .test_put(crate::presence::test_beat("mini"), Utc::now());
    for enabled in [true, false] {
        agent.hold_kind(orbit_proto::action::NODE_CONVERGE);
        let (status, _) = call(
            &state,
            Method::PATCH,
            "/api/v1/nodes/mini/settings",
            Some(json!({"devices": enabled})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        agent.wait_for_held_receipt().await;
        state.bus.release_held();
        let runs = agent.runs();
        let order = runs
            .iter()
            .rev()
            .find(|r| r.kind == orbit_proto::action::NODE_CONVERGE)
            .unwrap();
        assert_eq!(order.params["settings"]["devices"], enabled);
        assert_eq!(order.params["settings"]["remote_control"], false);
        assert!(order.params.get("host_identity").is_none());
        let saved = db::get_node("mini").await.unwrap().unwrap().settings;
        assert_eq!(order.params["settings"], json!(saved));
        assert_eq!(order.params.get("device_setup").is_some(), enabled);
    }
}
