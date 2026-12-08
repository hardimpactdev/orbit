//! `node:update` and `node:role:relocate` handler tests. NATS is not running, so a relocate's role actions fail as for
//! an offline node; the agent paths are proven end to end.

use axum::http::{Method, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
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
    db::test_heartbeat("n1", Utc::now()).await.unwrap();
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
        json!({"lan_ip": "10.0.0.1"}),
        json!({"name": "bad name"}),
        json!({"name": 5}),
        json!({"name": "n2"}),
        json!({"platform": "windows"}),
        json!({"platform": "macos", "wireguard_public_key": "abc"}),
        json!({"platform": "macos", "wireguard_public_key": STANDARD.encode([1u8; 31])}),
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
    db::test_heartbeat("n1", Utc::now()).await.unwrap();
    let (status, res) = patch(&state, "n1", json!({"name": "n9"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.rename_managed");
    let (status, res) = patch(&state, "n1", json!({"wireguard_public_key": key(2)})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "node.wireguard_key_managed");
    assert!(db::get_node("n1").await.unwrap().is_some());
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

async fn relocate(state: &TestState, node: &str, role: &str, body: Value) -> (StatusCode, Value) {
    call(
        state,
        Method::POST,
        &format!("/api/v1/nodes/{node}/roles/{role}/relocate"),
        Some(body),
    )
    .await
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_follows_orbits_rules(app: Application) {
    let state = state(&app).await;
    node("a", &["websocket", "database"]).await;
    node("b", &[]).await;
    node("c", &["websocket"]).await;
    for (node, role, body, code) in [
        ("b", "websocket", json!({}), "validation.failed"),
        (
            "b",
            "websocket",
            json!({"force": "yes"}),
            "validation.failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "extra": 1}),
            "validation.failed",
        ),
        ("b", "database", json!({"force": true}), "validation.failed"),
        ("b", "metrics", json!({"force": true}), "validation.failed"),
        ("b", "gateway", json!({"force": true}), "validation.failed"),
        // Two nodes hold websocket: name the source.
        (
            "b",
            "websocket",
            json!({"force": true}),
            "validation.failed",
        ),
        (
            "b",
            "websocket",
            json!({"force": true, "from": "b"}),
            "validation.failed",
        ),
        (
            "a",
            "websocket",
            json!({"force": true, "from": "a"}),
            "validation.failed",
        ),
        (
            "c",
            "websocket",
            json!({"force": true, "from": "a"}),
            "role.exists",
        ),
    ] {
        let (status, res) = relocate(&state, node, role, body.clone()).await;
        assert_eq!(res["error"]["code"], code, "{node} {role} {body}: {res}");
        assert_ne!(status, StatusCode::ACCEPTED);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_keeps_the_role_on_the_source_until_the_target_has_it(app: Application) {
    let state = state(&app).await;
    node("a", &["gateway"]).await;
    node("b", &[]).await;
    let (status, res) = relocate(&state, "b", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "node.role_relocate");
    assert_eq!(
        res["data"]["input"],
        json!({"role": "gateway", "from": "a"})
    );
    let op = finished(&state, res["data"]["id"].as_str().unwrap()).await;
    // b is offline, so it never took the role: a still holds it, active.
    assert_eq!(op["status"], "failed");
    assert_eq!(
        db::get_role("a", "gateway").await.unwrap().unwrap().status,
        "active"
    );
    assert_eq!(
        db::get_role("b", "gateway").await.unwrap().unwrap().status,
        "failed"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_conflicting_target_roles_with_node_role_conflict(app: Application) {
    let state = state(&app).await;
    node("gw-src", &["gateway"]).await;
    node("ing-src", &["ingress"]).await;
    for (idx, (role, from, held, held_status)) in [
        ("gateway", "gw-src", "app-dev", "active"),
        ("gateway", "gw-src", "app-prod", "active"),
        ("gateway", "gw-src", "database", "active"),
        ("gateway", "gw-src", "ingress", "pending"),
        ("ingress", "ing-src", "gateway", "active"),
        ("ingress", "ing-src", "app-dev", "active"),
        ("ingress", "ing-src", "database", "pending"),
    ]
    .into_iter()
    .enumerate()
    {
        let target = format!("relocate-target-{idx}");
        db::insert_node(&target, "10.0.0.30", &[], Utc::now())
            .await
            .unwrap();
        db::set_role(&target, held, held_status, Utc::now())
            .await
            .unwrap();

        let (status, res) =
            relocate(&state, &target, role, json!({"force": true, "from": from})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{role} onto {held} ({held_status}): {res}"
        );
        assert_eq!(
            res["error"]["code"], "node.role_conflict",
            "{role} onto {held}: {res}"
        );
        assert_eq!(
            res["error"]["message"],
            format!("Role [{role}] conflicts with assigned role [{held}]."),
            "{role} onto {held}: {res}"
        );
        let ops = db::list_operations(
            &db::OperationFilter {
                node: Some(&target),
                kind: None,
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap();
        assert!(ops.is_empty(), "{role} onto {held}: unexpected Operation");
        let roles = db::list_roles(&target).await.unwrap();
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[0].role, held);
        assert_eq!(roles[0].status, held_status);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_immutable_vpn_role(app: Application) {
    let state = state(&app).await;
    node("vpn-src", &["vpn"]).await;
    node("vpn-dst", &[]).await;

    let (status, res) = relocate(&state, "vpn-dst", "vpn", json!({"force": true})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(res["error"]["code"], "validation.failed");
    assert!(
        db::list_operations(&db::OperationFilter::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(db::list_roles("vpn-dst").await.unwrap().is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_enforces_convergence_claim_and_source_active_status(app: Application) {
    let state = state(&app).await;
    node("src", &["gateway"]).await;
    node("dst", &[]).await;

    // Non-active source role refuses with Orbit's 422 validation.failed.
    for bad_status in ["pending", "removing", "failed"] {
        db::set_role("src", "gateway", bad_status, Utc::now())
            .await
            .unwrap();
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad_status}: {res}"
        );
        assert_eq!(res["error"]["code"], "validation.failed");
        assert_eq!(
            res["error"]["details"]["role"],
            json!([format!(
                "Role [gateway] cannot relocate from status [{bad_status}]."
            )])
        );
    }
    db::set_role("src", "gateway", "active", Utc::now())
        .await
        .unwrap();

    // In-memory node lock on either source or target refuses with 409 operation.target_busy.
    for held_node in ["src", "dst"] {
        let claim = state.node_locks.claim(&[held_node.to_owned()]).unwrap();
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{held_node}: {res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert_eq!(
            res["error"]["message"],
            "Another Operation owns this target."
        );
        drop(claim);
        assert!(db::list_roles("dst").await.unwrap().is_empty());
    }

    // Durable running role Operation in SQLite on either source or target refuses with 409
    // operation.target_busy even when in-memory node_locks is empty.
    for busy_node in ["src", "dst"] {
        let running = crate::operations::record(
            busy_node,
            crate::operations::kind::ROLE_ADD,
            json!({"role": "websocket"}),
        )
        .await
        .unwrap();
        let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "db {busy_node}: {res}");
        assert_eq!(res["error"]["code"], "operation.target_busy");
        assert!(db::list_roles("dst").await.unwrap().is_empty());
        let mut ended = running;
        ended.status = db::Status::Succeeded;
        ended.finished_at = Some(Utc::now());
        db::finish_operation(&ended).await.unwrap();
    }

    // Once clear, relocation is admitted.
    let (status, res) = relocate(&state, "dst", "gateway", json!({"force": true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&state, res["data"]["id"].as_str().unwrap()).await;
}

#[laravel::test(app = crate::app::testing)]
async fn relocate_refuses_non_linux_source_or_target_with_kind_unavailable(app: Application) {
    let state = state(&app).await;
    node("linux-src", &["gateway"]).await;
    node("linux-dst", &[]).await;

    for platform in ["macos", "ipados"] {
        let target = format!("target-{platform}");
        node(&target, &[]).await;
        db::node_settings::set_platform(&target, platform)
            .await
            .unwrap();

        let (status, res) = relocate(&state, &target, "gateway", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "target {platform}: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        assert!(db::list_roles(&target).await.unwrap().is_empty());
    }

    for platform in ["macos", "ipados"] {
        db::node_settings::set_platform("linux-src", platform)
            .await
            .unwrap();
        let (status, res) = relocate(&state, "linux-dst", "gateway", json!({"force": true})).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "source {platform}: {res}"
        );
        assert_eq!(res["error"]["code"], "operation.kind_unavailable");
        assert!(db::list_roles("linux-dst").await.unwrap().is_empty());
    }
    assert!(
        db::list_operations(&db::OperationFilter::default(), 10)
            .await
            .unwrap()
            .is_empty()
    );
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
                "instance_project": "omega-instances",
                "instance_pool": "omega-instances",
                "zfs_parent_dataset": "fast",
                "zfs_arc_max": 16_466_888_192_u64,
                "mailpit_smtp_port": 1125,
                "mailpit_ui_port": 8125
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8480);
    assert_eq!(res["data"]["settings"]["caddy_https_port"], 8444);
    assert_eq!(
        res["data"]["settings"]["instance_project"],
        "omega-instances"
    );
    assert_eq!(res["data"]["settings"]["zfs_parent_dataset"], "fast");
    assert_eq!(res["data"]["settings"]["zfs_arc_max"], 16_466_888_192_u64);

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

    // Live-tunable settings (Caddy ports, ZFS ARC cap, null to clear) still update while app-dev is active.
    let (status, res) = patch(
        &state,
        "beast",
        json!({"settings": {"caddy_http_port": 8481, "zfs_arc_max": null}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["settings"]["caddy_http_port"], 8481);
    assert!(res["data"]["settings"].get("zfs_arc_max").is_none());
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
    };
    let mut observed = orbit_proto::state::NodeState {
        node: "beast".into(),
        observed_at: Utc::now(),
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
        bridge_address: None,
    };
    // Observed node has not yet applied the new role settings -> converge plans app-dev.
    let p = crate::converge::plan(&desired, Some(&observed), false);
    assert_eq!(p.roles, vec!["app-dev"]);
    // Once observed reports the matching digest -> unchanged.
    observed.role_settings = Some(rs.digest());
    let p = crate::converge::plan(&desired, Some(&observed), false);
    assert!(p.roles.is_empty());
    assert_eq!(p.unchanged, vec!["role:app-dev"]);
}

#[test]
fn clearing_only_override_marks_drifted_and_sends_empty_settings_on_converge_and_role_add() {
    use crate::api::tests::{call, finished, state};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-settings-clear-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"], "installed": true}),
            action::NODE_CONVERGE => {
                let mut roles = serde_json::Map::new();
                for role in params["roles"].as_array().into_iter().flatten() {
                    if let Some(name) = role.as_str() {
                        roles.insert(name.into(), json!({"status": "converged"}));
                    }
                }
                let reported_digest =
                    serde_json::from_value::<orbit_proto::RoleSettings>(params["settings"].clone())
                        .map(|rs| rs.digest())
                        .unwrap_or_else(|_| orbit_proto::RoleSettings::default().digest());
                json!({
                    "roles": roles,
                    "state": {
                        "node": "beast-clear",
                        "observed_at": Utc::now(),
                        "roles": {
                            "app-dev": {"planned": "p2", "applied": "p2", "drift": []}
                        },
                        "tools": {},
                        "settings": "s2",
                        "reserved": {},
                        "role_settings": reported_digest,
                    }
                })
            }
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let initial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            ..Default::default()
        };
        let now = Utc::now();
        db::insert_node_with_settings(
            "beast-clear",
            "10.0.0.10",
            &["app-dev".into()],
            &initial,
            now,
        )
        .await
        .unwrap();
        db::set_role("beast-clear", "app-dev", "active", now)
            .await
            .unwrap();
        db::record_seal_key("beast-clear", &agent.seal_key("beast-clear"))
            .await
            .unwrap();
        db::record_heartbeat("beast-clear", "0.1.0", now)
            .await
            .unwrap();

        // Clear the only override with null.
        let (status, res) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"caddy_http_port": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["settings"], json!({}));

        // Even if the node's last state report still claims the old 8480 digest and in-sync role,
        // drift detection and converge planning must see a mismatch against the empty digest.
        let old_state = orbit_proto::state::NodeState {
            node: "beast-clear".into(),
            observed_at: Utc::now(),
            roles: std::collections::BTreeMap::from([(
                "app-dev".into(),
                orbit_proto::state::RoleState {
                    planned: "p1".into(),
                    applied: Some("p1".into()),
                    drift: vec![],
                },
            )]),
            tools: std::collections::BTreeMap::new(),
            settings: "s1".into(),
            reserved: std::collections::BTreeMap::new(),
            role_settings: Some(initial.digest()),
            bridge_address: None,
        };
        state.node_states.record(old_state.clone(), Utc::now());

        let loaded = db::get_node("beast-clear").await.unwrap().unwrap();
        let desired = crate::converge::desired(&loaded, &[]);
        let items = crate::converge::items(&desired, Some(&old_state));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].observed.as_deref(), Some("changed"));
        assert!(!items[0].matches);
        let plan = crate::converge::plan(&desired, Some(&old_state), false);
        assert_eq!(plan.roles, vec!["app-dev"]);

        // Running node:converge must send `"settings": {}` explicitly to the agent.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converge_run = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::NODE_CONVERGE)
            .expect("node.converge order must be sent");
        assert_eq!(converge_run.params["settings"], json!({}));

        // After the agent reports the empty digest, a second converge sees the node unchanged.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["nodes"]["beast-clear"]["status"],
            "unchanged"
        );

        // Adding another role on a node with empty settings also sends `"settings": {}`.
        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let role_add_run = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::ROLE_ADD)
            .expect("role.add order must be sent");
        assert_eq!(role_add_run.params["settings"], json!({}));

        // Scenario (b): clearing one of several overrides detects drift and sends only the
        // remaining overrides.
        let (status, _) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"caddy_http_port": 8480, "mailpit_smtp_port": 1125}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let both = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            mailpit_smtp_port: Some(1125),
            ..Default::default()
        };
        let (status, res) = patch(
            &state,
            "beast-clear",
            json!({"settings": {"mailpit_smtp_port": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["settings"], json!({"caddy_http_port": 8480}));

        let prev_both_state = orbit_proto::state::NodeState {
            node: "beast-clear".into(),
            observed_at: Utc::now(),
            roles: std::collections::BTreeMap::from([
                (
                    "app-dev".into(),
                    orbit_proto::state::RoleState {
                        planned: "p2".into(),
                        applied: Some("p2".into()),
                        drift: vec![],
                    },
                ),
                (
                    "database".into(),
                    orbit_proto::state::RoleState {
                        planned: "p2".into(),
                        applied: Some("p2".into()),
                        drift: vec![],
                    },
                ),
            ]),
            tools: std::collections::BTreeMap::new(),
            settings: "s2".into(),
            reserved: std::collections::BTreeMap::new(),
            role_settings: Some(both.digest()),
            bridge_address: None,
        };
        state
            .node_states
            .record(prev_both_state.clone(), Utc::now());

        let (status, body) = call(
            &state,
            axum::http::Method::POST,
            "/api/v1/nodes/beast-clear/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let last_converge = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::NODE_CONVERGE)
            .expect("second node.converge order must be sent");
        assert_eq!(
            last_converge.params["settings"],
            json!({"caddy_http_port": 8480})
        );
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pre_role_settings_node_keeps_custom_ports_through_migration_firewall_and_converge() {
    use crate::api::tests::{call, finished, state};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use std::sync::Arc;

    let dir =
        std::env::temp_dir().join(format!("orbit-settings-backfill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        Ok(match kind {
            action::NODE_CONVERGE => {
                let mut roles = serde_json::Map::new();
                for role in params["roles"].as_array().into_iter().flatten() {
                    if let Some(name) = role.as_str() {
                        roles.insert(name.into(), json!({"status": "converged"}));
                    }
                }
                let reported_digest =
                    serde_json::from_value::<orbit_proto::RoleSettings>(params["settings"].clone())
                        .map(|rs| rs.digest())
                        .unwrap_or_else(|_| orbit_proto::RoleSettings::default().digest());
                json!({
                    "roles": roles,
                    "state": {
                        "node": "sabre",
                        "observed_at": Utc::now(),
                        "roles": {
                            "app-dev": {"planned": "p1", "applied": "p1", "drift": []}
                        },
                        "tools": {},
                        "settings": "s1",
                        "reserved": {},
                        "role_settings": reported_digest,
                    }
                })
            }
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let now = Utc::now();

        // Roll the DB back to pre-2026_12_08_000000_backfill_node_role_settings (state right after
        // 2026_12_07_980000_node_role_settings), then insert two nodes enrolled the old way:
        // - `sabre`: custom http_port 8480, https_port 8443, settings '{}'
        // - `plain`: default http_port 80, https_port 443, settings '{}'
        db::sql("ALTER TABLE nodes DROP COLUMN settings_backfilled")
            .unwrap()
            .statement()
            .await
            .unwrap();
        db::sql("DELETE FROM migrations WHERE migration = '2026_12_08_000000_backfill_node_role_settings'")
            .unwrap()
            .delete()
            .await
            .unwrap();
        for (name, host, http, https) in [
            ("sabre", "10.44.0.10", 8480_u16, 8443_u16),
            ("plain", "10.44.0.12", 80_u16, 443_u16),
        ] {
            db::sql("INSERT INTO nodes (name, host, settings, created_at) VALUES (?1, ?2, '{}', ?3)")
                .unwrap()
                .bind(name)
                .bind(host)
                .bind(now.format("%F %T%.f%:z").to_string())
                .statement()
                .await
                .unwrap();
            db::set_role(name, "app-dev", "active", now).await.unwrap();
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            db::record_heartbeat(name, "0.1.0", now).await.unwrap();
            let mut add_op = crate::operations::record(
                name,
                crate::operations::kind::NODE_ADD,
                json!({
                    "name": name,
                    "host": host,
                    "ssh_port": 22,
                    "ssh_user": "nckrtl",
                    "ssh_key": "gateway",
                    "ssh_host_fingerprint": "SHA256:test",
                    "login_user": "nckrtl",
                    "http_port": http,
                    "https_port": https,
                    "harden_ssh": false,
                    "roles": ["app-dev"]
                }),
            )
            .await
            .unwrap();
            add_op.status = db::Status::Succeeded;
            add_op.finished_at = Some(now);
            db::finish_operation(&add_op).await.unwrap();
        }

        // Upgrade migration backfills sabre to 8480/8443 and leaves plain's default ports omitted.
        crate::app::migrate().await.unwrap();

        let sabre = db::get_node("sabre").await.unwrap().unwrap();
        assert_eq!(sabre.settings.caddy_http_port, Some(8480));
        assert_eq!(sabre.settings.caddy_https_port, Some(8443));
        let plain = db::get_node("plain").await.unwrap().unwrap();
        assert_eq!(plain.settings, orbit_proto::RoleSettings::default());

        // Startup backfill also catches any node missed by the migration (settings_backfilled = 0)
        // and fills all non-default owned fields from node.add while omitting defaults.
        db::sql("INSERT INTO nodes (name, host, settings, settings_backfilled, created_at) VALUES ('shark', '10.44.0.11', '{}', 0, ?1)")
            .unwrap()
            .bind(now.format("%F %T%.f%:z").to_string())
            .statement()
            .await
            .unwrap();
        let mut shark_op = crate::operations::record(
            "shark",
            crate::operations::kind::NODE_ADD,
            json!({
                "name": "shark",
                "host": "10.44.0.11",
                "ssh_port": 22,
                "http_port": 8480,
                "https_port": 8443,
                "settings": {
                    "instance_project": "omega-instances",
                    "zfs_parent_dataset": "data",
                    "mailpit_smtp_port": 1125,
                    "mailpit_ui_port": 8025
                }
            }),
        )
        .await
        .unwrap();
        shark_op.status = db::Status::Succeeded;
        shark_op.finished_at = Some(now);
        db::finish_operation(&shark_op).await.unwrap();
        assert_eq!(db::node_settings::backfill_role_settings().await.unwrap(), 1);
        assert_eq!(db::node_settings::backfill_role_settings().await.unwrap(), 0);
        let shark = db::get_node("shark").await.unwrap().unwrap();
        assert_eq!(shark.settings.caddy_http_port, Some(8480));
        assert_eq!(shark.settings.caddy_https_port, Some(8443));
        assert_eq!(
            shark.settings.instance_project.as_deref(),
            Some("omega-instances")
        );
        assert_eq!(shark.settings.zfs_parent_dataset.as_deref(), Some("data"));
        assert_eq!(shark.settings.mailpit_smtp_port, Some(1125));
        assert_eq!(
            shark.settings.mailpit_ui_port, None,
            "default mailpit_ui_port (8025) must be omitted"
        );

        // Firewall protects 8480/8443 on sabre, NOT 80/443.
        for port in ["8480", "8443"] {
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/sabre/firewall-rules",
                Some(json!({"action": "deny", "port": port})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{port}: {res}");
            assert_eq!(res["error"]["code"], "firewall_rule.protected_port");
        }
        for port in ["80", "443"] {
            let (status, res) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/sabre/firewall-rules",
                Some(json!({"action": "deny", "port": port})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{port}: {res}");
            finished(&state, res["data"]["id"].as_str().unwrap()).await;
        }

        // Converge sends 8480/8443, never '{}'.
        let (status, body) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/sabre/converge",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converge_run = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::NODE_CONVERGE)
            .expect("node.converge order must be sent");
        assert_eq!(
            converge_run.params["settings"],
            json!({"caddy_http_port": 8480, "caddy_https_port": 8443})
        );

        // Explicitly clearing settings via PATCH must NOT be undone by a later startup backfill.
        let (status, res) = patch(
            &state,
            "sabre",
            json!({"settings": {"caddy_http_port": null, "caddy_https_port": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(db::node_settings::backfill_role_settings().await.unwrap(), 0);
        let sabre = db::get_node("sabre").await.unwrap().unwrap();
        assert_eq!(sabre.settings, orbit_proto::RoleSettings::default());
    }));
    let _ = std::fs::remove_dir_all(&dir);
}
